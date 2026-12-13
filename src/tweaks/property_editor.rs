//! Illegal Property Editor (ported from SWRIPE).
//!
//! Lets you edit component properties (float sliders) beyond the editor's normal
//! limits. It watches the game's property-write instruction with a hardware
//! breakpoint + vectored exception handler: when a component is selected the game
//! writes its properties through that instruction, and we capture the addresses
//! (in RAX) so they can be read/written directly.
//!
//! Differences from the original SWRIPE (for stability / clean ejection):
//! - The target instruction is found with an AOB, not a hard-coded RVA.
//! - The exception handler is lock-free (atomics only) — no mutex/alloc inside it.
//! - The breakpoint is installed only on the editor/render thread, not every process
//!   thread, and an unused debug-register slot is selected without clobbering others.
//! - Context changes run on a worker thread; the render callback never waits for it.
//! - Applied values are pinned against unchanged game-slider writes, released on slider movement.
//! - The VEH and breakpoint are removed during `uninit()`, before the DLL unloads.

use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    mpsc::{self, Receiver, Sender},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::Context as _;
use hudhook::imgui::{Key, Ui};
use memory_rs::generate_aob_pattern;

use winapi::ctypes::c_void;
use winapi::shared::minwindef::DWORD;
use winapi::um::errhandlingapi::{AddVectoredExceptionHandler, RemoveVectoredExceptionHandler};
use winapi::um::handleapi::CloseHandle;
use winapi::um::processthreadsapi::{
    GetCurrentThreadId, GetExitCodeThread, GetThreadContext, OpenThread, ResumeThread,
    SetThreadContext, SuspendThread,
};
use winapi::um::sysinfoapi::GetTickCount64;
use winapi::um::winnt::{CONTEXT, CONTEXT_DEBUG_REGISTERS, EXCEPTION_POINTERS};

use super::{Defaults, MemoryRegionExt, Tweak, TweakConfig};

const MAX_PROPS: usize = 5;
/// Properties of one component arrive in a quick burst; a gap larger than this (ms)
/// means a new component was selected, so the captured set is reset.
const BURST_MS: u64 = 25;
const EXCEPTION_SINGLE_STEP: DWORD = 0x8000_0004;
const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const STILL_ACTIVE: DWORD = 259;
const NO_BP_SLOT: u32 = 4;

// THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_SET_CONTEXT | THREAD_QUERY_INFORMATION.
const THREAD_ACCESS: DWORD = 0x0002 | 0x0008 | 0x0010 | 0x0040;

const DEFAULTS: Defaults<bool> = Defaults::new(false, false);

// ---- shared state (all lock-free so the exception handler is safe) ----
static TARGET: AtomicUsize = AtomicUsize::new(0); // address of the watched movss
static ENABLED: AtomicBool = AtomicBool::new(false); // feature enabled
static CAPTURE: AtomicBool = AtomicBool::new(false); // capture property addresses
static BLOCK_WRITES: AtomicBool = AtomicBool::new(false);
static BP_SET: AtomicBool = AtomicBool::new(false);
static BP_ERROR: AtomicBool = AtomicBool::new(false);
static BP_SLOT: AtomicU32 = AtomicU32::new(NO_BP_SLOT);
static BP_THREAD_HANDLE: AtomicUsize = AtomicUsize::new(0);
static BP_ORIGINAL_ADDR: AtomicU64 = AtomicU64::new(0);
static BP_ORIGINAL_DR7: AtomicU64 = AtomicU64::new(0);
static VEH_HANDLE: AtomicUsize = AtomicUsize::new(0);
static VEH_ACTIVE: AtomicU32 = AtomicU32::new(0);
static SERIAL: AtomicU32 = AtomicU32::new(0); // bumped on any capture change
static LAST_MS: AtomicU64 = AtomicU64::new(0);
#[allow(clippy::declare_interior_mutable_const)]
static PROP_ADDRS: [AtomicUsize; MAX_PROPS] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

// Pin info stores its state in the upper 32 bits and the slider's last value below.
// 0 = unused, 1 = waiting for the slider's value, 2 = pinned.
const PIN_PENDING: u64 = 1u64 << 32;
const PIN_ACTIVE: u64 = 2u64 << 32;
#[allow(clippy::declare_interior_mutable_const)]
static PIN_INFO: [AtomicU64; MAX_PROPS] = [
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0),
];
#[allow(clippy::declare_interior_mutable_const)]
static PIN_VALUE: [AtomicU32; MAX_PROPS] = [
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0),
];

const PROP_NAMES: [&str; MAX_PROPS] = [
    "Stiffness / Rotor Size / Burn Rate / Grip",
    "Damping / Fuel Amount / Radius",
    "Grip / Pressure",
    "Radius",
    "Pressure",
];

// ---- exception handler (runs on a game thread; must stay lock-free) ----
struct ActiveHandlerGuard;

impl Drop for ActiveHandlerGuard {
    fn drop(&mut self) {
        VEH_ACTIVE.fetch_sub(1, Ordering::Release);
    }
}

unsafe extern "system" fn exception_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    if info.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    VEH_ACTIVE.fetch_add(1, Ordering::AcqRel);
    let _active = ActiveHandlerGuard;

    let info = &*info;
    if info.ExceptionRecord.is_null()
        || info.ContextRecord.is_null()
        || (*info.ExceptionRecord).ExceptionCode != EXCEPTION_SINGLE_STEP
    {
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let ctx = &mut *info.ContextRecord;
    if !BP_SET.load(Ordering::Acquire) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let slot = BP_SLOT.load(Ordering::Relaxed);
    if slot >= NO_BP_SLOT
        || TARGET.load(Ordering::Relaxed) as u64 != ctx.Rip
        || ctx.Dr6 & (1u64 << slot) == 0
    {
        // Do not swallow single-step exceptions owned by a debugger or another tool.
        return EXCEPTION_CONTINUE_SEARCH;
    }

    let prop = ctx.Rax as usize;

    if CAPTURE.load(Ordering::Relaxed) && prop != 0 {
        let known = PROP_ADDRS.iter().any(|a| a.load(Ordering::Relaxed) == prop);
        if !known {
            let now = GetTickCount64();
            let last = LAST_MS.swap(now, Ordering::Relaxed);
            if last != 0 && now.saturating_sub(last) > BURST_MS {
                for a in &PROP_ADDRS {
                    a.store(0, Ordering::Relaxed);
                }
                for pin in &PIN_INFO {
                    pin.store(0, Ordering::Relaxed);
                }
                SERIAL.fetch_add(1, Ordering::Relaxed);
            }
            for a in &PROP_ADDRS {
                if a.compare_exchange(0, prop, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    SERIAL.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
    }

    // Keep an applied value while the game keeps submitting the same slider value.
    // The first write after Apply records the slider's current value; a later change
    // releases this property's pin so the slider remains usable.
    if prop != 0 {
        for i in 0..MAX_PROPS {
            if PROP_ADDRS[i].load(Ordering::Relaxed) != prop {
                continue;
            }

            let xmm2 = &mut ctx.u.FltSave_mut().XmmRegisters[2].Low;
            let pin = PIN_INFO[i].load(Ordering::Acquire);
            match pin >> 32 {
                1 => {
                    PIN_INFO[i].store(PIN_ACTIVE | u64::from(*xmm2 as u32), Ordering::Release);
                    let value = PIN_VALUE[i].load(Ordering::Relaxed);
                    *xmm2 = (*xmm2 & !u64::from(u32::MAX)) | u64::from(value);
                }
                2 if pin as u32 == *xmm2 as u32 => {
                    let value = PIN_VALUE[i].load(Ordering::Relaxed);
                    *xmm2 = (*xmm2 & !u64::from(u32::MAX)) | u64::from(value);
                }
                2 => PIN_INFO[i].store(0, Ordering::Release),
                _ => {}
            }
            break;
        }
    }

    // Clear only our DR6 status bit. RF prevents this instruction from immediately
    // retriggering our execution breakpoint when the exception handler returns.
    ctx.Dr6 &= !(1u64 << slot);
    if BLOCK_WRITES.load(Ordering::Relaxed) {
        ctx.Rip += 4; // skip the 4-byte `movss [rax],xmm2`
    }
    ctx.EFlags |= 0x1_0000;
    EXCEPTION_CONTINUE_EXECUTION
}

// ---- hardware breakpoint management ----
#[derive(Debug)]
enum BreakpointCommand {
    Arm(u32),
    Disarm,
    Stop,
}

/// x64 `GetThreadContext`/`SetThreadContext` require a 16-byte aligned `CONTEXT`, but
/// winapi's `CONTEXT` does not declare that alignment. On the stack it was only aligned
/// by chance, so depending on the build the calls failed and no breakpoint was set.
#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

unsafe fn with_suspended_context(
    thread: *mut c_void,
    update: impl FnOnce(&mut CONTEXT) -> bool,
) -> bool {
    if SuspendThread(thread) == u32::MAX {
        return false;
    }
    let mut aligned = AlignedContext(std::mem::zeroed());
    let ctx = &mut aligned.0;
    ctx.ContextFlags = CONTEXT_DEBUG_REGISTERS;
    let ok = GetThreadContext(thread, ctx) != 0 && update(ctx);
    ResumeThread(thread);
    ok
}

fn dr_address(ctx: &CONTEXT, slot: u32) -> u64 {
    match slot {
        0 => ctx.Dr0,
        1 => ctx.Dr1,
        2 => ctx.Dr2,
        _ => ctx.Dr3,
    }
}

fn set_dr_address(ctx: &mut CONTEXT, slot: u32, address: u64) {
    match slot {
        0 => ctx.Dr0 = address,
        1 => ctx.Dr1 = address,
        2 => ctx.Dr2 = address,
        _ => ctx.Dr3 = address,
    }
}

fn slot_mask(slot: u32) -> u64 {
    (0x3u64 << (slot * 2)) | (0xFu64 << (16 + slot * 4))
}

unsafe fn install_breakpoint(thread_id: u32) -> bool {
    let target = TARGET.load(Ordering::Relaxed);
    if target == 0 || thread_id == 0 || BP_SET.load(Ordering::Acquire) {
        return false;
    }
    let thread = OpenThread(THREAD_ACCESS, 0, thread_id);
    if thread.is_null() {
        return false;
    }

    let ok = with_suspended_context(thread, |ctx| {
        let Some(slot) = (0u32..4).find(|&slot| ctx.Dr7 & (0x3u64 << (slot * 2)) == 0) else {
            return false;
        };
        let original_addr = dr_address(ctx, slot);
        let mask = slot_mask(slot);
        let original_dr7 = ctx.Dr7 & mask;
        set_dr_address(ctx, slot, target as u64);
        ctx.Dr7 = (ctx.Dr7 & !mask) | (1u64 << (slot * 2));
        ctx.Dr6 &= !(1u64 << slot);
        if SetThreadContext(thread, ctx) == 0 {
            return false;
        }

        // Publish the handler metadata before the game thread is resumed.
        BP_ORIGINAL_ADDR.store(original_addr, Ordering::Relaxed);
        BP_ORIGINAL_DR7.store(original_dr7, Ordering::Relaxed);
        BP_SLOT.store(slot, Ordering::Relaxed);
        BP_THREAD_HANDLE.store(thread as usize, Ordering::Relaxed);
        BP_SET.store(true, Ordering::Release);
        true
    });
    if !ok {
        CloseHandle(thread);
    }
    ok
}

unsafe fn clear_breakpoint() -> bool {
    if !BP_SET.load(Ordering::Acquire) {
        return true;
    }
    let thread = BP_THREAD_HANDLE.load(Ordering::Relaxed) as *mut c_void;
    if thread.is_null() {
        BP_SET.store(false, Ordering::Release);
        BP_SLOT.store(NO_BP_SLOT, Ordering::Relaxed);
        return true;
    }

    let ok = with_suspended_context(thread, |ctx| {
        let slot = BP_SLOT.load(Ordering::Relaxed);
        if slot < NO_BP_SLOT {
            let ours = dr_address(ctx, slot) == TARGET.load(Ordering::Relaxed) as u64
                && ctx.Dr7 & (1u64 << (slot * 2)) != 0;
            if ours {
                set_dr_address(ctx, slot, BP_ORIGINAL_ADDR.load(Ordering::Relaxed));
                let mask = slot_mask(slot);
                ctx.Dr7 = (ctx.Dr7 & !mask) | BP_ORIGINAL_DR7.load(Ordering::Relaxed);
                ctx.Dr6 &= !(1u64 << slot);
                if SetThreadContext(thread, ctx) == 0 {
                    return false;
                }
            }
        }
        BP_SET.store(false, Ordering::Release);
        BP_SLOT.store(NO_BP_SLOT, Ordering::Relaxed);
        BP_THREAD_HANDLE.store(0, Ordering::Relaxed);
        true
    });

    if ok {
        CloseHandle(thread);
        return true;
    }

    let mut exit_code: DWORD = 0;
    if GetExitCodeThread(thread, &mut exit_code) != 0 && exit_code != STILL_ACTIVE {
        BP_SET.store(false, Ordering::Release);
        BP_SLOT.store(NO_BP_SLOT, Ordering::Relaxed);
        BP_THREAD_HANDLE.store(0, Ordering::Relaxed);
        CloseHandle(thread);
        return true;
    }
    false
}

unsafe fn remove_veh() -> bool {
    let handle = VEH_HANDLE.load(Ordering::Relaxed);
    if handle == 0 {
        return true;
    }
    if RemoveVectoredExceptionHandler(handle as *mut c_void) == 0 {
        return false;
    }
    VEH_HANDLE.store(0, Ordering::Relaxed);
    true
}

fn breakpoint_worker(rx: Receiver<BreakpointCommand>) {
    while let Ok(command) = rx.recv() {
        match command {
            BreakpointCommand::Arm(thread_id) => {
                if ENABLED.load(Ordering::Acquire)
                    && VEH_HANDLE.load(Ordering::Relaxed) != 0
                    && !BP_SET.load(Ordering::Acquire)
                {
                    BP_ERROR.store(false, Ordering::Relaxed);
                    if !unsafe { install_breakpoint(thread_id) } {
                        BP_ERROR.store(true, Ordering::Relaxed);
                    }
                }
            }
            BreakpointCommand::Disarm => {
                if !ENABLED.load(Ordering::Acquire)
                    && BP_SET.load(Ordering::Acquire)
                    && !unsafe { clear_breakpoint() }
                {
                    // Keep the VEH registered while the breakpoint might still exist.
                    // Ejection performs a retrying cleanup before unloading the DLL.
                    BP_ERROR.store(true, Ordering::Relaxed);
                }
            }
            BreakpointCommand::Stop => {
                ENABLED.store(false, Ordering::Release);
                CAPTURE.store(false, Ordering::Relaxed);
                BLOCK_WRITES.store(false, Ordering::Relaxed);

                while BP_SET.load(Ordering::Acquire) && !unsafe { clear_breakpoint() } {
                    thread::sleep(Duration::from_millis(5));
                }
                // Let an exception already in flight finish before removing the handler.
                thread::sleep(Duration::from_millis(2));
                while VEH_ACTIVE.load(Ordering::Acquire) != 0 {
                    thread::sleep(Duration::from_millis(1));
                }
                while VEH_HANDLE.load(Ordering::Relaxed) != 0 && !unsafe { remove_veh() } {
                    thread::sleep(Duration::from_millis(5));
                }
                break;
            }
        }
    }
}

unsafe fn enable_feature() {
    if VEH_HANDLE.load(Ordering::Relaxed) == 0 {
        let handle = AddVectoredExceptionHandler(1, Some(exception_handler));
        if handle.is_null() {
            BP_ERROR.store(true, Ordering::Relaxed);
            return;
        }
        VEH_HANDLE.store(handle as usize, Ordering::Relaxed);
    }
    BP_ERROR.store(false, Ordering::Relaxed);
    CAPTURE.store(false, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Release);
}

fn clear_captured_properties_inner() {
    for addr in &PROP_ADDRS {
        addr.store(0, Ordering::Release);
    }
    for pin in &PIN_INFO {
        pin.store(0, Ordering::Release);
    }
    LAST_MS.store(0, Ordering::Release);
    SERIAL.fetch_add(1, Ordering::AcqRel);
}

unsafe fn disable_feature() {
    ENABLED.store(false, Ordering::Release);
    CAPTURE.store(false, Ordering::Relaxed);
    BLOCK_WRITES.store(false, Ordering::Relaxed);
    clear_captured_properties_inner();
}

pub struct PropertyEditorTweak {
    values: [f32; MAX_PROPS],
    last_serial: u32,
    read_on_select: bool,
    instant_update: bool,
    show_debug: bool,
    worker_tx: Sender<BreakpointCommand>,
    worker: Option<JoinHandle<()>>,
    worker_requested: bool,
}

impl PropertyEditorTweak {
    fn apply(&self) {
        for i in 0..MAX_PROPS {
            let a = PROP_ADDRS[i].load(Ordering::Relaxed);
            if a != 0 {
                let value = self.values[i].to_bits();
                PIN_VALUE[i].store(value, Ordering::Relaxed);
                PIN_INFO[i].store(PIN_PENDING, Ordering::Release);
                unsafe {
                    *(a as *mut f32) = f32::from_bits(value);
                }
            }
        }
    }
}

impl TweakConfig for PropertyEditorTweak {
    const CONFIG_ID: &'static str = "property_editor_tweak";
}

impl Tweak for PropertyEditorTweak {
    fn new(builder: &mut super::TweakBuilder) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        builder.set_category(Some("Experimental"));

        // The component property write: `movss [rax],xmm2` (RAX = property address),
        // followed by `add rsp,0x30`. Unique in the binary.
        #[rustfmt::skip]
        let pattern = generate_aob_pattern![
            0xf3, 0x0f, 0x11, 0x10, // MOVSS [RAX],XMM2
            0x48, 0x83, 0xc4, 0x30  // ADD   RSP,0x30
        ];
        let target = builder
            .region
            .scan_aob_single(&pattern)
            .context("Error finding property-write instruction")?;
        TARGET.store(target, Ordering::Relaxed);

        builder
            .toggle("SWRIPE - Illegal Property Editor", DEFAULTS)
            .tooltip(
                "Edit component properties past the editor's normal limits (ported from\n\
                 SWRIPE). When enabled, turn on Capture Mode and select a component with\n\
                 the normal select tool to capture its properties, then edit the values.\n\
                 Uses a hardware breakpoint + exception handler - more invasive than the\n\
                 other tweaks, so save often.",
            )
            .config_key("illegal_property_editor")
            .on_value_changed(|on| unsafe {
                if on {
                    enable_feature();
                } else {
                    disable_feature();
                }
            })
            .build()?;

        let (worker_tx, worker_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("swqol-swripe-breakpoint".to_owned())
            .spawn(move || breakpoint_worker(worker_rx))
            .context("Error starting SWRIPE breakpoint worker")?;

        Ok(Self {
            values: [1.0; MAX_PROPS],
            last_serial: 0,
            read_on_select: true,
            instant_update: false,
            show_debug: false,
            worker_tx,
            worker: Some(worker),
            worker_requested: false,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn render(&mut self, ui: &Ui) -> anyhow::Result<()> {
        if !ENABLED.load(Ordering::Acquire) {
            if self.worker_requested {
                if self.worker_tx.send(BreakpointCommand::Disarm).is_err() {
                    BP_ERROR.store(true, Ordering::Relaxed);
                }
                self.worker_requested = false;
            }
            if BP_ERROR.load(Ordering::Relaxed) {
                ui.text_disabled("SWRIPE could not initialize its breakpoint. Toggle it off and on to retry.");
            }
            return Ok(());
        }

        // Arm once per SWRIPE activation. The worker suspends this thread only for
        // the short Get/SetThreadContext operation; the render callback never waits.
        if !self.worker_requested {
            let thread_id = unsafe { GetCurrentThreadId() };
            if self.worker_tx.send(BreakpointCommand::Arm(thread_id)).is_ok() {
                self.worker_requested = true;
            } else {
                BP_ERROR.store(true, Ordering::Relaxed);
            }
        }

        // F3 only changes an atomic flag.
        if ui.is_key_pressed_no_repeat(Key::F3) {
            CAPTURE.store(!CAPTURE.load(Ordering::Relaxed), Ordering::Relaxed);
        }

        let mut capture = CAPTURE.load(Ordering::Relaxed);
        if ui.checkbox("Capture Mode (F3)", &mut capture) {
            CAPTURE.store(capture, Ordering::Relaxed);
        }
        if ui.is_item_hovered() {
            ui.tooltip_text("Select a component to capture its property addresses.");
        }

        if !BP_SET.load(Ordering::Acquire) {
            if BP_ERROR.load(Ordering::Relaxed) {
                ui.text_disabled("Breakpoint setup failed (no free debug slot or thread context unavailable).");
            } else {
                ui.text_disabled("Preparing SWRIPE on the editor thread...");
            }
        }

        let mut block = BLOCK_WRITES.load(Ordering::Relaxed);
        if ui.checkbox("Prevent property writes", &mut block) {
            BLOCK_WRITES.store(block, Ordering::Relaxed);
        }
        if ui.is_item_hovered() {
            ui.tooltip_text(
                "Stops the game from writing/clamping the selected component's\n\
                 properties so illegal values stick (disables the normal sliders).",
            );
        }

        ui.checkbox("Instant update", &mut self.instant_update);

        let has_selection = PROP_ADDRS[0].load(Ordering::Relaxed) != 0;

        // Refresh shown values when a new component is captured.
        let serial = SERIAL.load(Ordering::Relaxed);
        if self.read_on_select && has_selection && serial != self.last_serial {
            for i in 0..MAX_PROPS {
                let a = PROP_ADDRS[i].load(Ordering::Relaxed);
                if a != 0 {
                    self.values[i] = unsafe { *(a as *const f32) };
                }
            }
            self.last_serial = serial;
        }

        ui.separator();

        if !has_selection {
            ui.text_disabled("No component captured.");
            ui.text_disabled("Enable Capture Mode and select a component.");
            return Ok(());
        }

        for i in 0..MAX_PROPS {
            let addr = PROP_ADDRS[i].load(Ordering::Relaxed);
            if addr == 0 {
                continue;
            }
            ui.text(PROP_NAMES[i]);
            ui.set_next_item_width(160.0);
            let mut val = self.values[i];
            if ui
                .input_float(format!("##prop{i}"), &mut val)
                .step(0.1)
                .build()
            {
                self.values[i] = val;
                if self.instant_update {
                    self.apply();
                }
            }
        }

        ui.separator();

        ui.text_disabled(
            "Apply keeps the property value while\n\
             the game slider is unchanged.\n\
             Reopen selector to see changes",
        );

        if ui.button("Apply") {
            self.apply();
        }
        ui.same_line();
        if ui.button("Clear") {
            clear_captured_properties_inner();
            self.last_serial = 0;
        }

        ui.checkbox("Show captured addresses", &mut self.show_debug);
        if self.show_debug {
            for i in 0..MAX_PROPS {
                let a = PROP_ADDRS[i].load(Ordering::Relaxed);
                if a != 0 {
                    ui.text_disabled(format!("Property {} @ 0x{a:X}", i + 1));
                }
            }
        }

        Ok(())
    }

    fn uninit(&mut self) -> anyhow::Result<()> {
        // The worker removes the thread-local breakpoint first and the VEH second.
        // Join before returning so no code from this DLL can run after it is unloaded.
        unsafe { disable_feature() };
        self.worker_tx
            .send(BreakpointCommand::Stop)
            .context("SWRIPE breakpoint worker stopped unexpectedly")?;
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("SWRIPE breakpoint worker panicked"))?;
        }
        Ok(())
    }
}
