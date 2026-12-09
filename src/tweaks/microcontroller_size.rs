use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use anyhow::Context;
use memory_rs::generate_aob_pattern;
use retour::GenericDetour;
use winapi::um::sysinfoapi::GetTickCount64;

use super::{Defaults, MemoryRegionExt, Tweak, TweakConfig};

// On/off for the unlock. Off by default (opt-in).
const ENABLED_DEFAULTS: Defaults<bool> = Defaults::new(false, false);
// Configurable slider bounds (integers). `vanilla` is the stock game value (1 / 6).
const MIN_DEFAULTS: Defaults<i32> = Defaults::new(1, 1);
const MAX_DEFAULTS: Defaults<i32> = Defaults::new(6, 6);
// Stock grid slider range, restored when the unlock is off / on eject.
const VANILLA_MIN: f32 = 1.0;
const VANILLA_MAX: f32 = 6.0;
const GRID_SPAN: f32 = 1.12;
const VANILLA_CELLS: u32 = 6;
const EDITOR_TIMEOUT_MS: u64 = 500;
const MAX_RING_CAPACITY: u32 = 1 << 22;

// Live state the detour reads each frame.
static UNLOCKED: AtomicBool = AtomicBool::new(false);
static MIN_SIZE: AtomicI32 = AtomicI32::new(1);
static MAX_SIZE: AtomicI32 = AtomicI32::new(6);
// Last-seen slider objects (singletons, stable address) so we can restore the
// vanilla range when the tweak is ejected/unloaded.
static WIDTH_SLIDER: AtomicUsize = AtomicUsize::new(0);
static LENGTH_SLIDER: AtomicUsize = AtomicUsize::new(0);
static LAST_MC_WIDTH: AtomicI32 = AtomicI32::new(6);
static LAST_MC_LENGTH: AtomicI32 = AtomicI32::new(6);
static CELL_BITS: AtomicU32 = AtomicU32::new(0x3e0f_5c29); // 0.14
static VIEW_W: AtomicI32 = AtomicI32::new(6);
static VIEW_L: AtomicI32 = AtomicI32::new(6);
static LAST_DESIGNER: AtomicUsize = AtomicUsize::new(0);
static DESIGNER_VTABLE: AtomicUsize = AtomicUsize::new(0);
static LAST_UPDATE_MS: AtomicU64 = AtomicU64::new(0);

type EditorUpdateFn = extern "fastcall" fn(*mut u8, usize, usize, usize);
type DesignerUpdateFn = extern "fastcall" fn(*mut u8, usize, *mut u8);
type NodeDragFn = extern "fastcall" fn(*mut u8, usize, usize, f32, f32);

// The per-frame microcontroller-editor update function: `void update(this)`
// (fastcall, `this` in RCX). `this + 0xB8` is the microprocessor object (null when not
// editing an MC); `this + 0x98` is the editor sub-object `O`:
//   width_slider  = *(*(O + 0x98) + 0x90)
//   length_slider = *(*(O + 0xA0) + 0x90)
// A slider stores min @+0x68 and max @+0x6c (f32). Vanilla grid sliders are 1..6.
static mut EDITOR_UPDATE_FN: Option<EditorUpdateFn> = None;
static mut DESIGNER_UPDATE_FN: Option<DesignerUpdateFn> = None;
static mut NODE_DRAG_FN: Option<NodeDragFn> = None;

unsafe fn slider_ptr(view: usize, widget_offset: usize) -> usize {
    let widget = *((view + widget_offset) as *const usize);
    if widget == 0 { 0 } else { *((widget + 0x90) as *const usize) }
}

unsafe fn set_bounds(slider: usize, min: f32, max: f32) {
    if slider != 0 {
        *((slider + 0x68) as *mut f32) = min;
        *((slider + 0x6c) as *mut f32) = max;
    }
}

unsafe fn set_xy(address: usize, x: f32, y: f32) {
    *(address as *mut f32) = x;
    *((address + 4) as *mut f32) = y;
}

// The grid follows the current MC dimensions even when the size unlock is off.
#[allow(clippy::cast_precision_loss)]
unsafe fn layout_designer(designer: usize, width: i32, length: i32, view: u32) {
    let cell = GRID_SPAN / (view.max(VANILLA_CELLS) + 2) as f32;
    CELL_BITS.store(cell.to_bits(), Ordering::Relaxed);
    VIEW_W.store(width, Ordering::Relaxed);
    VIEW_L.store(length, Ordering::Relaxed);

    let grid = *((designer + 0x78) as *const usize);
    if grid != 0 {
        *((grid + 0x60) as *mut u32) = view + 2;
        *((grid + 0x64) as *mut u32) = view + 2;
    }
    let axis = *((designer + 0x80) as *const usize);
    if axis != 0 {
        set_xy(axis + 0x08, cell * 0.5, cell * 0.5);
        set_xy(axis + 0x10, cell, cell);
    }

    let mc = *((designer + 0x70) as *const usize);
    if mc == 0 { return; }
    set_xy(mc + 0x08, cell, cell);

    // Keep the rounded border proportional when the cell becomes smaller.
    let body = *((mc + 0x58) as *const usize);
    if body != 0 {
        let radius = (body + 0xb0) as *mut f32;
        let wanted = cell * 0.5;
        if (*radius - wanted).abs() > 1e-6 {
            *radius = wanted;
            let size = body + 0x10;
            let w = (*(size as *const f32)).max(wanted * 2.0);
            let h = (*((size + 4) as *const f32)).max(wanted * 2.0);
            set_xy(size, f32::from_bits(w.to_bits().wrapping_add(1)), h);
        }
    }
    set_xy(mc + 0x78, width as f32 * cell, length as f32 * cell);

    // Ring<logic_node_button*>: data, capacity, start, count.
    let ring = mc + 0x60;
    let data = *(ring as *const usize);
    let cap = *((ring + 8) as *const u32);
    let start = *((ring + 0x0c) as *const u32);
    let count = *((ring + 0x10) as *const u32);
    if data == 0 || cap == 0 || start >= cap || count > cap || cap > MAX_RING_CAPACITY { return; }

    for i in 0..count {
        let index = start.wrapping_add(i) % cap;
        let button = *((data + index as usize * 8) as *const usize);
        if button == 0 { continue; }
        set_xy(button + 0x10, cell, cell);
        for (offset, scale) in [(0x70, 0.7_f32), (0x68, 0.5_f32)] {
            let child = *((button + offset) as *const usize);
            if child != 0 { set_xy(child + 0x10, cell * scale, cell * scale); }
        }
        let node = *((button + 0x90) as *const usize);
        if node != 0 {
            let x = *((node + 0x20) as *const i32);
            let z = *((node + 0x28) as *const i32);
            set_xy(button + 0x08, x as f32 * cell, z as f32 * cell);
        }
    }
}

pub struct MicrocontrollerSizeTweak {
    // Kept alive so the detour stays installed; dropping it restores the original bytes.
    _detour: GenericDetour<EditorUpdateFn>,
    _designer_detour: Option<GenericDetour<DesignerUpdateFn>>,
    _drag_detour: Option<GenericDetour<NodeDragFn>>,
}

impl TweakConfig for MicrocontrollerSizeTweak {
    const CONFIG_ID: &'static str = "microcontroller_size_tweak";
}

impl Tweak for MicrocontrollerSizeTweak {
    fn new(builder: &mut super::TweakBuilder) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        builder.set_category(Some("Editor"));

        let detour = unsafe {
            #[no_mangle]
            extern "fastcall" fn editor_update_hook(this: *mut u8, a: usize, b: usize, c: usize) {
                unsafe {
                    if !this.is_null() {
                        let mc = *((this.add(0xb8)) as *const usize);
                        let view = *((this.add(0x98)) as *const usize);
                        if mc != 0 && view != 0 {
                            let width_slider = slider_ptr(view, 0x98);
                            let length_slider = slider_ptr(view, 0xa0);
                            WIDTH_SLIDER.store(width_slider, Ordering::Relaxed);
                            LENGTH_SLIDER.store(length_slider, Ordering::Relaxed);
                            LAST_UPDATE_MS.store(GetTickCount64(), Ordering::Relaxed);

                            // When unlocked use our configured range; otherwise the
                            // stock 1..6.
                            let (min, max) = if UNLOCKED.load(Ordering::Relaxed) {
                                let min = MIN_SIZE.load(Ordering::Relaxed);
                                (min, MAX_SIZE.load(Ordering::Relaxed).max(min))
                            } else { (1, 6) };
                            let width = (*((mc + 0x40) as *const i32)).clamp(1, 4096);
                            let length = (*((mc + 0x44) as *const i32)).clamp(1, 4096);
                            // Never set the max below the microcontroller's current
                            // width/length (mc +0x40 / +0x44), otherwise the slider would
                            // clamp and shrink an already-larger microcontroller.
                            LAST_MC_WIDTH.store(width, Ordering::Relaxed);
                            LAST_MC_LENGTH.store(length, Ordering::Relaxed);
                            set_bounds(width_slider, min as f32, max.max(width) as f32);
                            set_bounds(length_slider, min as f32, max.max(length) as f32);
                        }
                    }
                    EDITOR_UPDATE_FN.unwrap_unchecked()(this, a, b, c);
                }
            }

            // Start of the microcontroller-editor per-frame update function.
            // The leading saves + pushes anchor the match to the function entry (needed
            // for the detour). Version-floating bytes are wildcarded: the stack frame
            // size, the local-variable displacement, and the upper bytes of the
            // microprocessor-object offset (its low byte 0xB8 is kept as a partial anchor).
            #[rustfmt::skip]
            let pattern = generate_aob_pattern![
                0x48, 0x89, 0x5c, 0x24, 0x08,       // MOV  [RSP+8],RBX
                0x48, 0x89, 0x74, 0x24, 0x10,       // MOV  [RSP+10],RSI
                0x48, 0x89, 0x7c, 0x24, 0x18,       // MOV  [RSP+18],RDI
                0x55, 0x41, 0x54, 0x41, 0x55,       // PUSH RBP,R12,R13
                0x41, 0x56, 0x41, 0x57,             // PUSH R14,R15
                0x48, 0x8b, 0xec,                   // MOV  RBP,RSP
                0x48, 0x83, 0xec, _,                // SUB  RSP,<frame size>
                0x4c, 0x8b, 0xf1,                   // MOV  R14,RCX        (this)
                0x33, 0xff,                         // XOR  EDI,EDI
                0x89, 0x7d, _,                      // MOV  [RBP-?],EDI
                0x48, 0x39, 0xb9, 0xb8, _, _, _     // CMP  [RCX+..B8],RDI (microprocessor obj)
            ];
            let address = builder.region.scan_aob_single(&pattern)
                .context("Error finding microcontroller editor update function")?;
            let detour = GenericDetour::new(std::mem::transmute::<usize, EditorUpdateFn>(address), editor_update_hook)?;
            EDITOR_UPDATE_FN = Some(std::mem::transmute::<&(), EditorUpdateFn>(detour.trampoline()));
            detour.enable()?;
            detour
        };

        #[no_mangle]
        extern "fastcall" fn designer_update_hook(designer: *mut u8, context: usize, mc: *mut u8) {
            unsafe {
                DESIGNER_UPDATE_FN.unwrap_unchecked()(designer, context, mc);
                if designer.is_null() || mc.is_null() { return; }
                let designer = designer as usize;
                let mc = mc as usize;
                let width = (*((mc + 0x40) as *const i32)).clamp(1, 255);
                let length = (*((mc + 0x44) as *const i32)).clamp(1, 255);
                LAST_UPDATE_MS.store(GetTickCount64(), Ordering::Relaxed);
                LAST_DESIGNER.store(designer, Ordering::Relaxed);
                DESIGNER_VTABLE.store(*(designer as *const usize), Ordering::Relaxed);
                LAST_MC_WIDTH.store(width, Ordering::Relaxed);
                LAST_MC_LENGTH.store(length, Ordering::Relaxed);
                layout_designer(designer, width, length, (width.max(length) as u32).max(VANILLA_CELLS));
            }
        }

        #[no_mangle]
        extern "fastcall" fn node_drag_hook(button: *mut u8, a: usize, b: usize, dx: f32, dy: f32) {
            unsafe {
                if button.is_null() { return; }
                let button = button as usize;
                let width = VIEW_W.load(Ordering::Relaxed).max(1);
                let length = VIEW_L.load(Ordering::Relaxed).max(1);
                if width <= 6 && length <= 6 {
                    NODE_DRAG_FN.unwrap_unchecked()(button as *mut u8, a, b, dx, dy);
                    return;
                }
                if *((button + 0x1e) as *const u8) == 0 { return; }
                let node = *((button + 0x90) as *const usize);
                if node == 0 { return; }
                let drag = (button + 0x80) as *mut f32;
                *drag += dx;
                *drag.add(1) += dy;
                *drag.add(2) += dx;
                *drag.add(3) += dy;
                let cell = f32::from_bits(CELL_BITS.load(Ordering::Relaxed));
                if !cell.is_finite() || cell <= 0.0 { return; }
                let to_cell = |v: f32, max: i32| ((v / cell + 0.5).floor() as i32).clamp(-1, max);
                *((node + 0x20) as *mut i32) = to_cell(*drag, width);
                *((node + 0x28) as *mut i32) = to_cell(*drag.add(1), length);
            }
        }

        // AOBs for designer::update and logic_node_button::on_drag.
        // Layout offsets/AOB anchors based on CircuitButKerbin/sw-qol-suite (MIT, Copyright (c) 2024 David Mahany).
        #[rustfmt::skip]
        let designer_pattern = generate_aob_pattern![
            0x48, 0x89, 0x5c, 0x24, 0x18,                   // MOV [RSP+18],RBX
            0x48, 0x89, 0x54, 0x24, 0x10,                   // MOV [RSP+10],RDX
            0x55, 0x56, 0x57,                               // PUSH RBP,RSI,RDI
            0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, // PUSH R12-R15
            0x48, 0x8b, 0xec,                               // MOV RBP,RSP
            0x48, 0x83, 0xec, _,                            // SUB RSP,<frame size>
            0x49, 0x8b, 0xf8,                               // MOV RDI,R8
            0x4c, 0x8b, 0xea,                               // MOV R13,RDX
            0x4c, 0x8b, 0xf1,                               // MOV R14,RCX
            0x4c, 0x8b, 0x49, 0x70,                         // MOV R9,[RCX+70]
            0x4d, 0x85, 0xc0,                               // TEST R8,R8
            0x74, _,                                        // JE
            0x41, 0x8b, 0x40, 0x40                          // MOV EAX,[R8+40]
        ];
        #[rustfmt::skip]
        let drag_pattern = generate_aob_pattern![
            0x40, 0x53,                                     // PUSH RBX
            0x48, 0x83, 0xec, 0x20,                         // SUB RSP,20
            0x80, 0x79, 0x1e, 0x00,                         // CMP byte ptr [RCX+1E],0
            0x48, 0x8b, 0xd9,                               // MOV RBX,RCX
            0x0f, 0x84, _, _, _, _,                         // JE
            0x48, 0x89, 0x7c, 0x24, 0x30,                   // MOV [RSP+30],RDI
            0x48, 0x8b, 0xb9, 0x90, 0x00, 0x00, 0x00,       // MOV RDI,[RCX+90]
            0x48, 0x85, 0xff,                               // TEST RDI,RDI
            0x0f, 0x84, _, _, _, _,                         // JE
            0xf3, 0x0f, 0x10, 0x4c, 0x24, 0x50,             // MOVSS XMM1,[RSP+50]
            0x0f, 0x28, 0xd3,                               // MOVAPS XMM2,XMM3
            0xf3, 0x0f, 0x58, 0x91, 0x80, 0x00, 0x00, 0x00  // ADDSS XMM2,[RCX+80]
        ];

        // Keep the original size unlock available if a version changes either grid AOB.
        let mut designer_detour = None;
        let mut drag_detour = None;
        if let (Ok(designer_address), Ok(drag_address)) = (
            builder.region.scan_aob_single(&designer_pattern),
            builder.region.scan_aob_single(&drag_pattern),
        ) {
            unsafe {
                if let (Ok(mut designer), Ok(mut drag)) = (
                    GenericDetour::new(std::mem::transmute::<usize, DesignerUpdateFn>(designer_address), designer_update_hook),
                    GenericDetour::new(std::mem::transmute::<usize, NodeDragFn>(drag_address), node_drag_hook),
                ) {
                    DESIGNER_UPDATE_FN = Some(std::mem::transmute::<&(), DesignerUpdateFn>(designer.trampoline()));
                    NODE_DRAG_FN = Some(std::mem::transmute::<&(), NodeDragFn>(drag.trampoline()));
                    if designer.enable().is_ok() {
                        if drag.enable().is_ok() {
                            designer_detour = Some(designer);
                            drag_detour = Some(drag);
                        } else {
                            let _ = designer.disable();
                            DESIGNER_UPDATE_FN = None;
                            NODE_DRAG_FN = None;
                        }
                    } else {
                        DESIGNER_UPDATE_FN = None;
                        NODE_DRAG_FN = None;
                    }
                }
            }
        }

        builder
            .toggle("Unlock Microcontroller Size", ENABLED_DEFAULTS)
            .tooltip(
                "Raises the width/length limits. Existing large microcontrollers keep their size,\n\
                 and the node grid follows the current microcontroller size even when this is off.",
            )
            .config_key("unlock_microcontroller_size")
            .on_value_changed(|enabled| UNLOCKED.store(enabled, Ordering::Relaxed))
            .build()?;

        builder
            .slider("MC Min Size", MIN_DEFAULTS, 1, 16)
            .tooltip("Minimum value for the microcontroller width/length sliders.")
            .config_key("min_size")
            .on_value_changed(|value| MIN_SIZE.store(value, Ordering::Relaxed))
            .disabled_when(|| !UNLOCKED.load(Ordering::Relaxed))
            .build()?;

        builder
            .slider("MC Max Size", MAX_DEFAULTS, 1, 64)
            .tooltip("Maximum value for the microcontroller width/length sliders.")
            .config_key("max_size")
            .on_value_changed(|value| MAX_SIZE.store(value, Ordering::Relaxed))
            .disabled_when(|| !UNLOCKED.load(Ordering::Relaxed))
            .build()?;

        Ok(Self { _detour: detour, _designer_detour: designer_detour, _drag_detour: drag_detour })
    }

    fn uninit(&mut self) -> anyhow::Result<()> {
        // Restore the stock 1..6 slider range when ejecting the mod.
        // Clear UNLOCKED before disabling the detours.
        UNLOCKED.store(false, Ordering::Relaxed);
        let mut error = None;
        unsafe {
            if let Some(detour) = self._drag_detour.as_mut() {
                if let Err(e) = detour.disable() { error = Some(anyhow::Error::from(e)); }
            }
            if let Some(detour) = self._designer_detour.as_mut() {
                if let Err(e) = detour.disable() { error.get_or_insert_with(|| anyhow::Error::from(e)); }
            }
            if let Err(e) = self._detour.disable() { error.get_or_insert_with(|| anyhow::Error::from(e)); }
        }
        if let Some(error) = error {
            return Err(error.context("Error disabling microcontroller hooks during eject"));
        }

        // Restore only while the editor objects are likely still alive.
        let now = unsafe { GetTickCount64() };
        let last = LAST_UPDATE_MS.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) <= EDITOR_TIMEOUT_MS {
            unsafe {
                let designer = LAST_DESIGNER.load(Ordering::Relaxed);
                let vtable = DESIGNER_VTABLE.load(Ordering::Relaxed);
                if designer != 0 && vtable != 0 && *(designer as *const usize) == vtable {
                    layout_designer(designer, VIEW_W.load(Ordering::Relaxed), VIEW_L.load(Ordering::Relaxed), VANILLA_CELLS);
                }
                set_bounds(WIDTH_SLIDER.load(Ordering::Relaxed), VANILLA_MIN, VANILLA_MAX.max(LAST_MC_WIDTH.load(Ordering::Relaxed) as f32));
                set_bounds(LENGTH_SLIDER.load(Ordering::Relaxed), VANILLA_MIN, VANILLA_MAX.max(LAST_MC_LENGTH.load(Ordering::Relaxed) as f32));
            }
        }

        unsafe {
            EDITOR_UPDATE_FN = None;
            DESIGNER_UPDATE_FN = None;
            NODE_DRAG_FN = None;
        }
        WIDTH_SLIDER.store(0, Ordering::Relaxed);
        LENGTH_SLIDER.store(0, Ordering::Relaxed);
        LAST_DESIGNER.store(0, Ordering::Relaxed);
        DESIGNER_VTABLE.store(0, Ordering::Relaxed);
        LAST_UPDATE_MS.store(0, Ordering::Relaxed);
        LAST_MC_WIDTH.store(6, Ordering::Relaxed);
        LAST_MC_LENGTH.store(6, Ordering::Relaxed);
        Ok(())
    }
}
