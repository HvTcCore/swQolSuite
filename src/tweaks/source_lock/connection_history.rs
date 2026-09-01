//! Shared vehicle-Logic history. The overlay requests actions; only the native
//! editor update thread reads/writes connection snapshots or calls components.
use super::super::{Tweak, TweakBuilder, TweakConfig};
use super::{auto_anchor, connection_memory as memory};
use dispatch::{Origin, Pending, Request};
use hudhook::windows::Win32::System::Threading::GetCurrentThreadId;
use memory::{LiveMemory, Record, Snapshot};
use retour::GenericDetour;
use stack::{Context, Error, Stack};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

mod dispatch;
mod stack;
mod toolbar;
static READY: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(true);
static HALTED: AtomicBool = AtomicBool::new(false);
static CAPTURE_KEYBOARD: AtomicBool = AtomicBool::new(false);
static KEY_LATCH: AtomicU8 = AtomicU8::new(0);
static STACK: Mutex<Stack> = Mutex::new(Stack::new());
static REQUEST: Mutex<Pending> = Mutex::new(Pending::new());
static STATUS: Mutex<String> = Mutex::new(String::new());
static HISTORY_EDITOR: AtomicUsize = AtomicUsize::new(0);
static INPUT_OWNER: Mutex<(usize, u32)> = Mutex::new((0, 0));
static WAS_LOGIC: AtomicBool = AtomicBool::new(false);
static REVISION: AtomicU64 = AtomicU64::new(0);

pub(super) fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static TOOLBAR_SUPPORTED: AtomicU8 = AtomicU8::new(0);

thread_local! {
    // Valid only during the native refresh on this very thread. Never retain
    // button pointers between frames or modify other native buttons.
    static TOOLBAR_OVERRIDE: Cell<Option<toolbar::Override>> = const { Cell::new(None) };
}

type KeyFn = extern "fastcall" fn(*mut u8, usize, usize, usize, usize, i32, i32) -> bool;
type NativeHistoryFn = extern "fastcall" fn(*mut u8, usize, usize);
type RefreshFn = extern "fastcall" fn(*mut u8);
type SetEnabledFn = extern "fastcall" fn(*mut u8, *mut u8, bool);
static KEY_ORIGINAL: OnceLock<KeyFn> = OnceLock::new();
static UNDO_ORIGINAL: OnceLock<NativeHistoryFn> = OnceLock::new();
static REDO_ORIGINAL: OnceLock<NativeHistoryFn> = OnceLock::new();
static REFRESH_ORIGINAL: OnceLock<RefreshFn> = OnceLock::new();
static SET_ENABLED_ORIGINAL: OnceLock<SetEnabledFn> = OnceLock::new();
pub(super) struct Capture {
    context: Context,
    before: Snapshot,
}

fn read<const N: usize>(editor: usize, offset: usize) -> Option<[u8; N]> {
    auto_anchor::read_bytes(editor.checked_add(offset)?).ok()
}
fn logic_active(editor: usize) -> bool {
    READY.load(Ordering::Acquire)
        && ENABLED.load(Ordering::Acquire)
        && read::<4>(editor, super::EDITOR_MODE_OFFSET).map(i32::from_le_bytes) == Some(4)
}
fn context(editor: usize) -> Option<Context> {
    Context::read(editor)
}
fn status(message: impl Into<String>) {
    let message = message.into();
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!("history.status {message}"));
    if let Ok(mut value) = STATUS.lock() {
        *value = message;
    }
}
// Routine feedback belongs in hover help. Unknown messages (especially safety
// refusals) stay visible rather than being accidentally hidden by a prefix match.
fn routine_status(message: &str) -> bool {
    matches!(
        message,
        "" | "Ready for new Logic edits."
            | "Ready. New Logic connections will be recorded; older edits are not available."
            | "Connection edit recorded (all Logic types, including ropes)."
            | "Connection edit undone."
            | "Connection edit redone."
            | "Connection history cleared. Current wires are unchanged."
            | "Undo requested; waiting for editor refresh."
            | "Redo requested; waiting for editor refresh."
            | "History cleared on leaving Logic mode."
            | "History OFF. Native Undo / Redo restored."
    )
}
pub(super) fn reset() {
    if let Ok(mut stack) = STACK.lock() {
        stack.clear();
    }
    if let Ok(mut request) = REQUEST.lock() {
        request.clear();
    }
    REVISION.fetch_add(1, Ordering::AcqRel);
}
pub(super) fn halted() -> bool {
    HALTED.load(Ordering::Acquire)
}
pub(super) fn available() -> bool {
    READY.load(Ordering::Acquire) && ENABLED.load(Ordering::Acquire) && !halted()
}
pub(super) fn report_memory_failure(error: memory::Error) {
    if error == memory::Error::RollbackFailed {
        HALTED.store(true, Ordering::Release);
        reset();
        super::deactivate();
        status(error_text(Error::Memory(error)));
    }
}
fn counts() -> (usize, usize) {
    STACK.lock().map_or((0, 0), |stack| stack.counts())
}
fn queue(editor: usize, redo: bool, origin: Origin) {
    let id = NEXT_REQUEST.fetch_add(1, Ordering::AcqRel);
    let before = counts();
    let rejected = if !available() {
        Some("history_disabled")
    } else if (if redo { before.1 } else { before.0 }) == 0 {
        Some("empty_direction")
    } else {
        None
    };
    if let Some(reason) = rejected {
        #[cfg(feature = "electrical-dev-log")]
        super::dev_log_impl(format_args!("history.request id={id} origin={origin:?} redo={redo} counts={before:?} rejected={reason}"));
        status(if reason == "empty_direction" {
            error_text(Error::Empty)
        } else {
            "Connection history is unavailable."
        });
        return;
    }
    let Some(context) = context(editor) else {
        status("Cannot identify the current editor; no action queued.");
        return;
    };
    let request = Request {
        id,
        context,
        revision: REVISION.load(Ordering::Acquire),
        redo,
        origin,
        queued_at: Instant::now(),
    };
    let accepted = REQUEST
        .lock()
        .is_ok_and(|mut pending| pending.queue(request));
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!("history.request id={id} origin={origin:?} redo={redo} counts={before:?} accepted={accepted}"));
    if accepted {
        status(if redo {
            "Redo requested; waiting for editor refresh."
        } else {
            "Undo requested; waiting for editor refresh."
        });
    }
}

pub(super) fn note_logic_input(editor: *mut u8) {
    let thread = unsafe { GetCurrentThreadId() };
    if let Ok(mut owner) = INPUT_OWNER.lock() {
        if *owner != (editor.addr(), thread) {
            *owner = (editor.addr(), thread);
            #[cfg(feature = "electrical-dev-log")]
            super::dev_log_impl(format_args!(
                "history.input_owner editor=0x{:x} thread={thread}",
                editor.addr()
            ));
        }
    }
}

extern "fastcall" fn set_enabled_hook(button: *mut u8, context: *mut u8, enabled: bool) {
    let enabled = if READY.load(Ordering::Acquire) {
        TOOLBAR_OVERRIDE.with(|slot| {
            slot.get().map_or(enabled, |value| {
                value.enabled(button.addr(), context.addr(), enabled)
            })
        })
    } else {
        enabled
    };
    if let Some(original) = SET_ENABLED_ORIGINAL.get() {
        original(button, context, enabled);
    }
}

extern "fastcall" fn refresh_hook(editor: *mut u8) {
    let previous = HISTORY_EDITOR.swap(editor.addr(), Ordering::AcqRel);
    if previous != 0 && previous != editor.addr() {
        reset();
    }
    let active = logic_active(editor.addr());
    let was_active = WAS_LOGIC.swap(active, Ordering::AcqRel);
    let mut toolbar_override = None;
    // Bulk commands must also run with recording OFF, so their dispatcher is
    // independent of logic_active(). All mutation still stays on the input thread.
    let owner = INPUT_OWNER.lock().map_or((0, 0), |owner| *owner);
    let thread = unsafe { GetCurrentThreadId() };
    let same_thread = dispatch::same_thread(owner, editor.addr(), thread);
    if active {
        if let Some(ctx) = context(editor.addr()) {
            let changed = STACK
                .lock()
                .is_ok_and(|mut stack| stack.invalidate_context(&ctx));
            if changed {
                reset();
                status("History cleared after a vehicle or block change.");
            }
        }
        if same_thread {
            tick(editor);
        } else if let Some(request) = REQUEST.lock().ok().and_then(|mut pending| pending.take()) {
            #[cfg(feature = "electrical-dev-log")]
            super::dev_log_impl(format_args!("history.execute id={} origin={:?} rejected=thread_mismatch input={owner:?} refresh={thread}", request.id, request.origin));
            status(format!("Request #{} ({:?}) refused: editor refresh is on a different thread. No wires changed.", request.id, request.origin));
        }
    } else if was_active {
        reset();
        if !halted() {
            status("History cleared on leaving Logic mode.");
        }
    }
    if READY.load(Ordering::Acquire) && same_thread {
        super::tick_editor_actions(editor);
    } else {
        super::cancel_editor_actions();
    }
    if active {
        let desired = if available() { counts() } else { (0, 0) };
        toolbar_override = toolbar::Override::resolve(
            &mut LiveMemory,
            IMAGE_BASE.load(Ordering::Acquire),
            editor.addr(),
            desired,
        )
        .ok();
        let supported = if toolbar_override.is_some() { 1 } else { 2 };
        if TOOLBAR_SUPPORTED.swap(supported, Ordering::AcqRel) != supported {
            #[cfg(feature = "electrical-dev-log")]
            super::dev_log_impl(format_args!("history.toolbar supported={} editor=0x{:x} refresh_thread={thread} input_owner={owner:?}", supported == 1, editor.addr()));
        }
    }
    TOOLBAR_OVERRIDE.with(|slot| {
        let previous = slot.replace(toolbar_override);
        if let Some(original) = REFRESH_ORIGINAL.get() {
            original(editor);
        }
        slot.set(previous);
    });
}

fn shortcut(key: i32, state: i32, ctrl: bool, shift: bool, captured: bool) -> Option<bool> {
    if state != 1 || !ctrl || captured {
        return None;
    }
    match key {
        0x2f => Some(shift),
        0x2e => Some(true),
        _ => None,
    }
}

extern "fastcall" fn key_hook(
    editor: *mut u8,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    key: i32,
    state: i32,
) -> bool {
    let bit = match key {
        0x2f => 1,
        0x2e => 2,
        _ => 0,
    };
    if state == 0 {
        KEY_LATCH.fetch_and(!bit, Ordering::AcqRel);
    }
    if logic_active(editor.addr()) {
        let captured = CAPTURE_KEYBOARD.load(Ordering::Acquire)
            || read::<1>(editor.addr(), 0x26f0) != Some([0]);
        let ctrl = read::<1>(editor.addr(), 0xe18) == Some([1]);
        let shift = read::<1>(editor.addr(), 0xe1a) == Some([1]);
        if let Some(redo) = shortcut(key, state, ctrl, shift, captured) {
            if KEY_LATCH.fetch_or(bit, Ordering::AcqRel) & bit == 0 {
                queue(editor.addr(), redo, Origin::Shortcut);
            }
            return true; // Do not also run the game's block-Undo dispatcher.
        }
    }
    KEY_ORIGINAL
        .get()
        .is_some_and(|original| original(editor, a, b, c, d, key, state))
}
extern "fastcall" fn undo_hook(editor: *mut u8, a: usize, b: usize) {
    if logic_active(editor.addr()) {
        queue(editor.addr(), false, Origin::NativeToolbar);
    } else if let Some(original) = UNDO_ORIGINAL.get() {
        original(editor, a, b);
    }
}
extern "fastcall" fn redo_hook(editor: *mut u8, a: usize, b: usize) {
    if logic_active(editor.addr()) {
        queue(editor.addr(), true, Origin::NativeToolbar);
    } else if let Some(original) = REDO_ORIGINAL.get() {
        original(editor, a, b);
    }
}

fn inspect(vehicle: usize, records: &[Record]) -> Result<Vec<auto_anchor::LogicPort>, Error> {
    let mut endpoints = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for record in records {
        if record.first() == record.second() {
            return Err(Error::Ports);
        }
        for position in [record.first(), record.second()] {
            if seen.insert((position, record.kind())) {
                endpoints.push((position, record.kind()));
            }
        }
    }
    let layout = super::AUTO_ANCHOR_LAYOUT
        .lock()
        .ok()
        .and_then(|value| *value)
        .ok_or(Error::Ports)?;
    let lookup = super::COMPONENT_LOOKUP.get().copied().ok_or(Error::Ports)?;
    auto_anchor::inspect_logic_ports(layout, vehicle, &endpoints, |position| {
        lookup(vehicle as *mut u8, &position).addr()
    })
    .map_err(|_| Error::Ports)
}
fn verify(vehicle: usize, ports: &[auto_anchor::LogicPort]) -> bool {
    let layout = super::AUTO_ANCHOR_LAYOUT
        .lock()
        .ok()
        .and_then(|value| *value);
    let Some(layout) = layout else {
        return false;
    };
    let Some(lookup) = super::COMPONENT_LOOKUP.get().copied() else {
        return false;
    };
    let endpoints: Vec<_> = ports
        .iter()
        .map(|port| (port.port.source.data.voxel_position, port.kind))
        .collect();
    auto_anchor::inspect_logic_ports(layout, vehicle, &endpoints, |position| {
        lookup(vehicle as *mut u8, &position).addr()
    })
    .is_ok_and(|current| current == ports)
}
fn notify(ports: &[auto_anchor::LogicPort], records: &[Record], connected: bool) {
    for record in records {
        for position in [record.first(), record.second()] {
            let port = ports
                .iter()
                .find(|port| {
                    port.kind == record.kind() && port.port.source.data.voxel_position == position
                })
                .expect("complete affected-port preflight");
            // Native add/remove paths use slot 0x200 with LOCAL position,
            // actual Logic kind and connection flag for both endpoints.
            let callback = unsafe {
                std::mem::transmute::<usize, super::ComponentConnectionChangedFn>(
                    port.port.callback,
                )
            };
            callback(
                port.port.source.component as *mut u8,
                &port.port.local_position,
                port.kind,
                connected,
            );
        }
    }
}
fn error_text(error: Error) -> &'static str {
    match error {
        Error::Empty => "No connection history in this direction.",
        Error::Changed => "Vehicle or unrecorded edits changed. Connection history cleared; current wiring was not overwritten.",
        Error::Ports => "A port moved, changed, or has an unsupported layout. History cleared; current wiring was not overwritten.",
        Error::TooLarge => "History memory limit reached. Current wiring is kept; history was cleared.",
        Error::Memory(memory::Error::WriteRestored) => "Write failed, but the original bytes were restored. You may retry.",
        Error::Memory(memory::Error::RollbackFailed) => "RECOVERY FAILED: do not save over your original vehicle. Reload your saved test vehicle.",
        Error::Memory(memory::Error::Capacity) => "Not enough existing connection-buffer capacity. No wires changed.",
        Error::Memory(_) => "Connection memory could not be verified. No restoration attempted.",
    }
}

/// Called by the native editor refresh even when the overlay captures all input.
fn tick(editor: *mut u8) {
    let request = REQUEST.lock().ok().and_then(|mut value| value.take());
    if halted() {
        return;
    }
    if !logic_active(editor.addr()) {
        reset();
        return;
    }
    let Some(request) = request else {
        return;
    };
    let Some(ctx) = context(editor.addr()) else {
        reset();
        status(error_text(Error::Changed));
        return;
    };
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!(
        "history.execute id={} origin={:?} redo={} latency_ms={} counts={:?}",
        request.id,
        request.origin,
        request.redo,
        request.queued_at.elapsed().as_millis(),
        counts()
    ));
    if request.expired(Instant::now()) {
        status("Queued action expired while the editor was not updating. No wires changed; press again.");
        return;
    }
    if !request.current(&ctx, REVISION.load(Ordering::Acquire)) {
        status("Queued action cancelled because the vehicle or connection history changed. Current wires were kept.");
        return;
    }
    if !unsafe { super::prepare_history_action(editor) } {
        status(
            "Finish the current wire drag before Undo / Redo. Idle Source Lock can remain enabled.",
        );
        return;
    }
    let result = (|| {
        let current = Snapshot::capture(ctx.vehicle, &mut LiveMemory)?;
        STACK.lock().map_err(|_| Error::Changed)?.restore(
            request.redo,
            &ctx,
            &current,
            &mut LiveMemory,
            |ports| verify(ctx.vehicle, ports),
            notify,
        )
    })();
    super::grid_rewire::cancel_preview();
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!(
        "history.result id={} origin={:?} redo={} result={result:?} counts={:?}",
        request.id,
        request.origin,
        request.redo,
        counts()
    ));
    match result {
        Ok(()) => {
            REVISION.fetch_add(1, Ordering::AcqRel);
            status(if request.redo {
                "Connection edit redone."
            } else {
                "Connection edit undone."
            });
        },
        Err(error) => {
            if let Error::Memory(value) = error {
                report_memory_failure(value);
            }
            status(error_text(error));
        },
    }
}
pub(super) fn begin(editor: *mut u8) -> Option<Capture> {
    if halted() || !logic_active(editor.addr()) {
        return None;
    }
    let captured = (|| {
        let context = context(editor.addr())?;
        let before = Snapshot::capture(context.vehicle, &mut LiveMemory).ok()?;
        if STACK.lock().ok()?.synchronize(&context, &before) {
            REVISION.fetch_add(1, Ordering::AcqRel);
            status("History cleared after a vehicle, block, or unrecorded connection change.");
        }
        Some(Capture { context, before })
    })();
    if captured.is_none() {
        reset();
    }
    captured
}

// Bulk actions that bypass confirmation must know the affected ports and entry
// size can be recorded BEFORE changing any wires.
pub(super) fn run_recorded_bulk(
    editor: *mut u8,
    before: &Snapshot,
    after: &[Record],
    edit: impl FnOnce() -> bool,
) -> bool {
    let Some(context) = context(editor.addr()) else {
        return false;
    };
    if context.vehicle != before.vehicle || !available() {
        return false;
    }
    let (mut changed, added) = stack::difference(&before.records, after);
    changed.extend(added);
    let Ok(ports) = inspect(before.vehicle, &changed) else {
        return false;
    };
    if !stack::entry_fits(&before.records, after, ports.len()) {
        return false;
    }
    // The settings callback also takes STACK before disabling history. Holding
    // it prevents a mid-commit toggle from creating an unrecorded edit.
    let Ok(mut stack) = STACK.lock() else {
        return false;
    };
    if !available() {
        return false;
    }
    stack.synchronize(&context, before);
    if !edit() {
        return false;
    }
    let after = before.with_records(after.to_vec());
    if stack.record(&context, before, &after, ports).is_err() {
        return false;
    }
    REVISION.fetch_add(1, Ordering::AcqRel);
    status("Connection edit recorded (all Logic types, including ropes).");
    true
}
pub(super) fn finish(captured: Option<Capture>) {
    if halted() || !ENABLED.load(Ordering::Acquire) {
        return;
    }
    let Some(captured) = captured else {
        return;
    };
    let result = (|| {
        if context(captured.context.editor).as_ref() != Some(&captured.context) {
            return Err(Error::Changed);
        }
        let after = Snapshot::capture(captured.context.vehicle, &mut LiveMemory)?;
        if after.records == captured.before.records {
            return Ok(());
        }
        let (mut changed, added) = stack::difference(&captured.before.records, &after.records);
        changed.extend(added);
        let ports = inspect(captured.context.vehicle, &changed)?;
        STACK.lock().map_err(|_| Error::Changed)?.record(
            &captured.context,
            &captured.before,
            &after,
            ports,
        )?;
        REVISION.fetch_add(1, Ordering::AcqRel);
        #[cfg(feature = "electrical-dev-log")]
        super::dev_log_impl(format_args!(
            "history.record vehicle=0x{:x} before={:?} after={:?}",
            captured.context.vehicle, captured.before.records, after.records
        ));
        status("Connection edit recorded (all Logic types, including ropes).");
        Ok(())
    })();
    if let Err(error) = result {
        reset();
        status(error_text(error));
    }
}

pub struct ConnectionHistoryTweak {
    key: GenericDetour<KeyFn>,
    undo: GenericDetour<NativeHistoryFn>,
    redo: GenericDetour<NativeHistoryFn>,
    refresh: GenericDetour<RefreshFn>,
    set_enabled: GenericDetour<SetEnabledFn>,
}
impl TweakConfig for ConnectionHistoryTweak {
    const CONFIG_ID: &'static str = "connection_history";
}
fn verify_layout(base: usize) -> anyhow::Result<()> {
    // Verified Stormworks 1.15.20. Independently gate keyboard dispatch,
    // native Undo/Redo, and dynamic microcontroller port selection.
    for (rva, bytes) in [
        (
            0x7d45a0,
            &[
                0x48, 0x89, 0x5c, 0x24, 0x08, 0x57, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8d,
            ][..],
        ),
        (
            toolbar::SET_ENABLED_RVA,
            &[
                0x48, 0x89, 0x5c, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x57, 0x48,
            ][..],
        ),
        (
            0x7f2420,
            &[
                0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x56, 0x57, 0x41, 0x54,
            ][..],
        ),
        (
            0x809dd0,
            &[
                0x48, 0x89, 0x5c, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x57, 0x48,
            ][..],
        ),
        (
            0x809e70,
            &[
                0x48, 0x89, 0x5c, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x57, 0x48,
            ][..],
        ),
        (
            0x7f13b0,
            &[
                0x49, 0x8b, 0x07, 0x49, 0x8b, 0xcf, 0xff, 0x90, 0x20, 0x01, 0x00, 0x00,
            ][..],
        ),
    ] {
        anyhow::ensure!(
            auto_anchor::read_bytes::<12>(base + rva)
                .is_ok_and(|actual| actual.as_slice() == bytes),
            "Connection history layout is unsupported at {rva:x}"
        );
    }
    let mut memory = LiveMemory;
    for (call, target) in [
        (0x809e16, 0x71af20),
        (0x809eb6, 0x71af90),
        (0x7d47f6, 0x7d45a0),
    ] {
        let bytes = memory::Memory::read(&mut memory, base + call, 5)
            .map_err(|_| anyhow::anyhow!("unreadable history dispatcher"))?;
        let offset = i32::from_le_bytes(bytes[1..5].try_into()?);
        anyhow::ensure!(
            bytes[0] == 0xe8
                && (base + call + 5).checked_add_signed(offset as isize) == Some(base + target),
            "Native history dispatcher changed"
        );
    }
    anyhow::ensure!(
        auto_anchor::read_bytes::<8>(base + 0xb484a0 + 6 * 8)
            .map(usize::from_le_bytes)
            .ok()
            == Some(base + 0x7d4790)
            && auto_anchor::read_bytes::<8>(base + 0xae68a0 + 0x128)
                .map(usize::from_le_bytes)
                .ok()
                == Some(base + toolbar::SET_ENABLED_RVA),
        "Native editor refresh or history button vtable changed"
    );
    Ok(())
}
impl Tweak for ConnectionHistoryTweak {
    fn new(builder: &mut TweakBuilder) -> anyhow::Result<Self> {
        builder.set_category(Some("Experimental"));
        anyhow::ensure!(
            super::COMPONENT_LOOKUP.get().is_some()
                && super::EDITOR_LOGIC_UPDATE_ORIGINAL.get().is_some()
                && super::AUTO_ANCHOR_LAYOUT
                    .lock()
                    .is_ok_and(|layout| layout.is_some()),
            "Logic editor hook is unavailable"
        );
        let base = builder.region.start_address;
        verify_layout(base)?;
        let this = unsafe {
            Self {
                refresh: GenericDetour::new(
                    std::mem::transmute::<usize, RefreshFn>(base + 0x7d45a0),
                    refresh_hook,
                )?,
                set_enabled: GenericDetour::new(
                    std::mem::transmute::<usize, SetEnabledFn>(base + toolbar::SET_ENABLED_RVA),
                    set_enabled_hook,
                )?,
                key: GenericDetour::new(
                    std::mem::transmute::<usize, KeyFn>(base + 0x7f2420),
                    key_hook,
                )?,
                undo: GenericDetour::new(
                    std::mem::transmute::<usize, NativeHistoryFn>(base + 0x809dd0),
                    undo_hook,
                )?,
                redo: GenericDetour::new(
                    std::mem::transmute::<usize, NativeHistoryFn>(base + 0x809e70),
                    redo_hook,
                )?,
            }
        };
        KEY_ORIGINAL
            .set(unsafe { std::mem::transmute::<&(), KeyFn>(this.key.trampoline()) })
            .map_err(|_| anyhow::anyhow!("history key hook already initialized"))?;
        UNDO_ORIGINAL
            .set(unsafe { std::mem::transmute::<&(), NativeHistoryFn>(this.undo.trampoline()) })
            .map_err(|_| anyhow::anyhow!("history undo hook already initialized"))?;
        REDO_ORIGINAL
            .set(unsafe { std::mem::transmute::<&(), NativeHistoryFn>(this.redo.trampoline()) })
            .map_err(|_| anyhow::anyhow!("history redo hook already initialized"))?;
        REFRESH_ORIGINAL
            .set(unsafe { std::mem::transmute::<&(), RefreshFn>(this.refresh.trampoline()) })
            .map_err(|_| anyhow::anyhow!("history refresh hook already initialized"))?;
        SET_ENABLED_ORIGINAL
            .set(unsafe { std::mem::transmute::<&(), SetEnabledFn>(this.set_enabled.trampoline()) })
            .map_err(|_| anyhow::anyhow!("history button hook already initialized"))?;
        IMAGE_BASE.store(base, Ordering::Release);
        unsafe {
            this.set_enabled.enable()?;
            this.refresh.enable()?;
            this.key.enable()?;
            this.undo.enable()?;
            this.redo.enable()?;
        }
        reset();
        HALTED.store(false, Ordering::Release);
        READY.store(true, Ordering::Release);
        builder.toggle("Connection History", super::Defaults::new(true,false))
            .config_key("enabled")
            .tooltip("Enable Undo / Redo for vehicle Logic connections, including ropes.\nChecked: show the controls below. Unchecked: hide them, clear connection history and restore native Undo / Redo.\nCtrl+Z: Undo. Ctrl+Y or Ctrl+Shift+Z: Redo.\nReset to Vanilla disables this feature; Save Config keeps the preference, not history.")
            .on_value_changed(|enabled| {
                if let Ok(mut stack) = STACK.lock() {
                    ENABLED.store(enabled,Ordering::Release);
                    stack.clear();
                } else {
                    ENABLED.store(false,Ordering::Release);
                }
                if let Ok(mut request) = REQUEST.lock() { request.clear(); }
                REVISION.fetch_add(1, Ordering::AcqRel);
                if !halted() {status(if enabled {"Ready for new Logic edits."} else {"History OFF. Native Undo / Redo restored."});}
            }).build()?;
        status("Ready. New Logic connections will be recorded; older edits are not available.");
        Ok(this)
    }
    fn uninit(&mut self) -> anyhow::Result<()> {
        READY.store(false, Ordering::Release);
        unsafe {
            // The next unhooked native refresh restores block-history button states.
            self.refresh.disable()?;
            self.set_enabled.disable()?;
            self.key.disable()?;
            self.undo.disable()?;
            self.redo.disable()?;
        }
        reset();
        Ok(())
    }
    fn constant_render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        if !ui.io().key_ctrl {
            KEY_LATCH.store(0, Ordering::Release);
        }
        CAPTURE_KEYBOARD.store(
            ui.io().want_capture_keyboard || ui.io().want_text_input,
            Ordering::Release,
        );
        Ok(())
    }
    fn is_visible(&self) -> bool {
        read::<4>(
            HISTORY_EDITOR.load(Ordering::Acquire),
            super::EDITOR_MODE_OFFSET,
        )
        .map(i32::from_le_bytes)
            == Some(4)
    }
    fn render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        let message = STATUS
            .lock()
            .map_or_else(|_| String::new(), |value| value.clone());
        if !ENABLED.load(Ordering::Acquire) {
            // Disabling the feature must not conceal an outstanding recovery warning.
            if halted() {
                let _wrap = ui.push_text_wrap_pos_with_pos(ui.cursor_pos()[0] + 280.0);
                ui.text(&message);
            }
            return Ok(());
        }
        let _id = ui.push_id("connection_history_controls");
        ui.indent_by(8.0);
        let (undo, redo) = STACK.lock().map_or((0, 0), |stack| stack.counts());
        let editor = HISTORY_EDITOR.load(Ordering::Acquire);
        ui.disabled(!available() || undo == 0, || {
            if super::help_button(ui,"Undo","Ctrl+Z: undo the latest recorded vehicle Logic edit, including ordinary wires, ropes, Smart Source, cleanup or grid rewiring. Finish dragging first; an idle Source Lock stays enabled. A moved or changed port is refused rather than guessed.") {
                queue(editor, false, Origin::Overlay);
            }
        });
        ui.same_line();
        ui.disabled(!available() || redo == 0, || {
            if super::help_button(ui,"Redo","Ctrl+Y or Ctrl+Shift+Z: reapply the last connection edit that was undone. A new wiring edit after Undo discards the old Redo branch.") {
                queue(editor, true, Origin::Overlay);
            }
        });
        ui.same_line();
        if super::help_button(ui,"Clear History","Forget all connection Undo and Redo steps. This does not change any current wires or the game's separate block history.") {
            reset();
            if !halted() {
                status("Connection history cleared. Current wires are unchanged.");
            }
        }
        ui.text(format!("Undo: {undo}   Redo: {redo}"));
        super::help_tip(ui, &format!("{message}\n\nSession only, up to 64 edits / 64 MiB. The oldest edit is dropped when full. Switching Logic subtabs keeps history. Leaving Logic, block edits, changing vehicles or Eject clears it. Older edits from before injection are unavailable. Outside Logic, normal block Undo / Redo is unchanged. This does not record a microcontroller's internal editor."));
        if !routine_status(&message) {
            let _wrap = ui.push_text_wrap_pos_with_pos(ui.cursor_pos()[0] + 280.0);
            ui.text(&message);
        }
        ui.unindent_by(8.0);
        Ok(())
    }
}
impl Drop for ConnectionHistoryTweak {
    fn drop(&mut self) {
        READY.store(false, Ordering::Release);
        reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routine_feedback_is_compact_but_safety_and_unknown_messages_stay_visible() {
        for message in [
            "Connection edit undone.",
            "Connection edit redone.",
            "Connection edit recorded (all Logic types, including ropes).",
            "Ready for new Logic edits.",
            "Undo requested; waiting for editor refresh.",
        ] {
            assert!(routine_status(message));
        }
        for message in [
            error_text(Error::Memory(memory::Error::RollbackFailed)),
            error_text(Error::Ports),
            error_text(Error::Changed),
            error_text(Error::Empty),
            "Finish the current wire drag before Undo / Redo. Idle Source Lock can remain enabled.",
            "Connection edit failed for a future reason.",
        ] {
            assert!(!routine_status(message));
        }
    }
    #[test]
    fn shortcuts_cover_undo_redo_and_shift_z_but_not_text_or_key_release() {
        assert_eq!(shortcut(0x2f, 1, true, false, false), Some(false));
        assert_eq!(shortcut(0x2f, 1, true, true, false), Some(true));
        assert_eq!(shortcut(0x2e, 1, true, false, false), Some(true));
        for (state, ctrl, captured) in [(0, true, false), (1, false, false), (1, true, true)] {
            assert_eq!(shortcut(0x2f, state, ctrl, false, captured), None);
        }
    }
}
