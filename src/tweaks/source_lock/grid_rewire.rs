//! Explicit, previewed star rewiring of one connected electrical grid.
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use super::connection_memory as memory;
use super::editor_actions::{Context, Pending};
use super::{auto_anchor, grid_distances, PinnedSource, SmartSourceStatus, VoxelPosition};
use auto_anchor::VerifiedPort;
use memory::{LiveMemory, Record, Snapshot};

const MAX_GRID_PORTS: usize = 512;
static SUPPORTED: AtomicBool = AtomicBool::new(false);
// bool = this request bypassed confirmation and therefore REQUIRES history.
static REQUEST: Mutex<Pending<bool>> = Mutex::new(Pending::new());
static PREVIEW: Mutex<Option<Preview>> = Mutex::new(None);

#[derive(Clone, Copy)]
pub(super) enum Status {
    Select,
    Queued,
    Preview {
        ports: usize,
        added: usize,
        removed: usize,
    },
    Applied {
        added: usize,
        removed: usize,
    },
    Refused(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Memory(memory::Error),
    Unsupported,
    UnknownPorts,
    Ambiguous,
    NoAnchor,
    InvalidGraph,
    TooLarge,
    AlreadyStar,
    Changed,
    Busy,
    HistoryUnavailable,
}
impl From<memory::Error> for Failure {
    fn from(error: memory::Error) -> Self {
        Self::Memory(error)
    }
}
impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::Memory(memory::Error::RollbackFailed) => "write recovery failed; do NOT save over your original vehicle. Reload the saved test vehicle",
            Self::Memory(memory::Error::WriteRestored) => "write failed; the previous wiring bytes were restored",
            Self::Memory(memory::Error::Changed) | Self::Changed => "the vehicle, wiring, ports, or anchor changed; select the grid again",
            Self::Memory(memory::Error::Capacity) => "insufficient existing buffer capacity; no changes made",
            Self::Memory(_) => "connection data could not be verified; no changes made",
            Self::Unsupported => "bulk rewiring is unavailable for this game layout",
            Self::UnknownPorts => "not every port has a verified static definition; no changes made",
            Self::Ambiguous => "the grid has multiple possible anchors; no changes made",
            Self::NoAnchor => "connect the cluster to a unique anchor first",
            Self::InvalidGraph => "duplicate, self-linked, or unsupported connection records; no changes made",
            Self::TooLarge => "grid exceeds the 512-port safety limit; no changes made",
            Self::AlreadyStar => "this grid is already connected only to its anchor",
            Self::Busy => "finish the current wire drag first",
            Self::HistoryUnavailable => "connection history could not safely record this edit; no changes made",
        }
    }
}

pub(super) fn status_text(status: Status) -> (String, [f32; 4]) {
    let (text, warning) = match status {
        Status::Select => ("Rewire Grid: click any electrical node in the intended grid".to_owned(), false),
        Status::Queued => ("Grid rewire queued for the next editor refresh.".to_owned(), false),
        Status::Preview { ports, added, removed } => (format!("Rewire preview: {ports} ports, add {added}, remove {removed}. Confirm in Smart Wiring."), false),
        Status::Applied { added, removed } => (format!("Grid rewired to its anchor: added {added}, removed {removed}"), false),
        Status::Refused(error) => (format!("Rewire Grid: {}", error.message()), true),
    };
    (
        text,
        if warning {
            [1., 0.8, 0.25, 1.]
        } else {
            [0.35, 1., 0.55, 1.]
        },
    )
}
fn status(value: Status) {
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!("rewire.status {}", status_text(value).0));
    super::set_smart_source_status(Some(SmartSourceStatus::GridRewire(value)));
}

#[derive(Clone)]
struct Plan {
    positions: Vec<VoxelPosition>,
    records: Vec<Record>,
    added: Vec<(VoxelPosition, VoxelPosition)>,
    removed: Vec<(VoxelPosition, VoxelPosition)>,
}
#[derive(Clone)]
struct Preview {
    context: Context,
    before: Snapshot,
    anchor: PinnedSource,
    ports: Vec<VerifiedPort>,
    plan: Plan,
}

fn key(position: VoxelPosition) -> (i32, i32, i32) {
    (position.x, position.y, position.z)
}
fn edge_key(first: VoxelPosition, second: VoxelPosition) -> (VoxelPosition, VoxelPosition) {
    if key(first) <= key(second) {
        (first, second)
    } else {
        (second, first)
    }
}

fn plan(
    records: &[Record],
    clicked: VoxelPosition,
    anchors: &[VoxelPosition],
) -> Result<Plan, Failure> {
    let edges: Vec<_> = records
        .iter()
        .filter(|record| record.kind() == 4)
        .map(|record| (record.first(), record.second()))
        .collect();
    let reachable = grid_distances(clicked, &edges);
    if reachable.len() > MAX_GRID_PORTS {
        return Err(Failure::TooLarge);
    }
    let matching: Vec<_> = anchors
        .iter()
        .copied()
        .filter(|position| reachable.contains_key(position))
        .collect();
    let anchor = match matching.as_slice() {
        [] => return Err(Failure::NoAnchor),
        [anchor] => *anchor,
        _ => return Err(Failure::Ambiguous),
    };
    let mut positions: Vec<_> = reachable.keys().copied().collect();
    positions.sort_by_key(|&position| key(position));
    let mut seen = HashSet::new();
    let mut existing_direct = HashSet::new();
    let mut retained = Vec::new();
    let mut removed = Vec::new();
    for record in records {
        let first = record.first();
        let second = record.second();
        if record.kind() != 4 || !reachable.contains_key(&first) {
            retained.push(record.clone());
            continue;
        }
        if first == second
            || !seen.insert(edge_key(first, second))
            || record.0[0x18..0x28].iter().any(|&byte| byte != 0)
        {
            return Err(Failure::InvalidGraph);
        }
        if first == anchor || second == anchor {
            existing_direct.insert(if first == anchor { second } else { first });
            retained.push(record.clone());
        } else {
            removed.push((first, second));
        }
    }
    let mut added = Vec::new();
    for &position in &positions {
        if position != anchor && !existing_direct.contains(&position) {
            added.push((anchor, position));
            retained.push(Record::electrical(anchor, position));
        }
    }
    if added.is_empty() && removed.is_empty() {
        return Err(Failure::AlreadyStar);
    }
    // Any connected N-node graph already has at least N-1 edges. Converting it
    // to a star must never require growing the game's allocation.
    if retained.len() > records.len() {
        return Err(Failure::InvalidGraph);
    }
    Ok(Plan { positions, records: retained, added, removed })
}

pub(super) fn initialize(base: usize) {
    // Verify native construction of electrical records, in addition to the
    // component/node checks shared with automatic discovery.
    let coordinates = auto_anchor::read_bytes::<31>(base + 0x7f8c62).ok();
    let kind = auto_anchor::read_bytes::<13>(base + 0x7f8c81).ok();
    let supported = coordinates
        == Some([
            0xf2, 0x41, 0x0f, 0x10, 0x06, 0xf2, 0x0f, 0x11, 0x00, 0x41, 0x8b, 0x4e, 0x08, 0x89,
            0x48, 0x08, 0xf2, 0x0f, 0x10, 0x07, 0xf2, 0x0f, 0x11, 0x40, 0x0c, 0x8b, 0x4f, 0x08,
            0x89, 0x48, 0x14,
        ])
        && kind
            == Some([
                0x48, 0x8b, 0x8e, 0x40, 0x0b, 0x00, 0x00, 0x8b, 0x51, 0x34, 0x89, 0x50, 0x28,
            ]);
    SUPPORTED.store(supported, Ordering::Release);
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!("rewire.layout supported={supported}"));
    reset();
}
pub(super) fn reset() {
    cancel_preview();
}

// Deactivating Source Lock or cancelling a preview must not erase an otherwise
// valid Undo. Full lifecycle resets above deliberately erase both.
pub(super) fn cancel_preview() {
    if let Ok(mut pending) = REQUEST.lock() {
        pending.clear();
    }
    if let Ok(mut preview) = PREVIEW.lock() {
        *preview = None;
    }
}

unsafe fn inspect_ports(
    vehicle: usize,
    positions: &[VoxelPosition],
) -> Result<Vec<VerifiedPort>, Failure> {
    let layout = super::AUTO_ANCHOR_LAYOUT
        .lock()
        .ok()
        .and_then(|layout| *layout)
        .ok_or(Failure::Unsupported)?;
    let lookup = super::COMPONENT_LOOKUP
        .get()
        .copied()
        .ok_or(Failure::Unsupported)?;
    auto_anchor::inspect_network_ports(layout, vehicle, positions, |position| {
        lookup(vehicle as *mut u8, &position).addr()
    })
    .map_err(|_| Failure::UnknownPorts)
}

unsafe fn prepare(context: Context, clicked: VoxelPosition) -> Result<Preview, Failure> {
    if !SUPPORTED.load(Ordering::Acquire) {
        return Err(Failure::Unsupported);
    }
    let vehicle = context.vehicle;
    let before = Snapshot::capture(vehicle, &mut LiveMemory)?;
    let edges: Vec<_> = before
        .records
        .iter()
        .filter(|record| record.kind() == 4)
        .map(|record| (record.first(), record.second()))
        .collect();
    let resolved = super::resolve_network_anchors(vehicle, &grid_distances(clicked, &edges))
        .map_err(|_| Failure::UnknownPorts)?;
    let anchor_positions: Vec<_> = resolved
        .iter()
        .map(|anchor| anchor.source.data.voxel_position)
        .collect();
    let plan = plan(&before.records, clicked, &anchor_positions)?;
    let anchor = resolved[0].source;
    let ports = inspect_ports(vehicle, &plan.positions)?;
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!(
        "rewire.preview vehicle=0x{vehicle:x} anchor={:?} before={:?} add={:?} remove={:?}",
        anchor.data.voxel_position, edges, plan.added, plan.removed
    ));
    Ok(Preview { context, before, anchor, ports, plan })
}

pub(super) unsafe fn select(editor: *mut u8) {
    cancel_preview();
    let result = super::current_drag_endpoint(editor)
        .ok_or(Failure::UnknownPorts)
        .and_then(|endpoint| {
            let context = Context::read(editor.addr()).ok_or(Failure::Changed)?;
            if context.vehicle != endpoint.vehicle {
                return Err(Failure::Changed);
            }
            prepare(context, endpoint.data.voxel_position)
        });
    match result {
        Ok(preview) => {
            status(Status::Preview {
                ports: preview.ports.len(),
                added: preview.plan.added.len(),
                removed: preview.plan.removed.len(),
            });
            if let Ok(mut pending) = PREVIEW.lock() {
                *pending = Some(preview);
            }
            if super::connection_history::available() {
                request_apply(true);
            }
        },
        Err(error) => status(Status::Refused(error)),
    }
}

unsafe fn notify(
    ports: &[VerifiedPort],
    edges: &[(VoxelPosition, VoxelPosition)],
    connected: bool,
) {
    for &(first, second) in edges {
        for position in [first, second] {
            // Full preflight has verified every endpoint and callback. The
            // game's normal connection action calls this same virtual slot.
            let port = ports
                .iter()
                .find(|port| port.source.data.voxel_position == position)
                .expect("prevalidated edge endpoint");
            let callback =
                std::mem::transmute::<usize, super::ComponentConnectionChangedFn>(port.callback);
            callback(
                port.source.component as *mut u8,
                &port.local_position,
                4,
                connected,
            );
        }
    }
}

unsafe fn apply(editor: *mut u8, preview: &Preview) -> Result<(), Failure> {
    let vehicle = super::read_pointer(editor, super::VEHICLE_OFFSET);
    if vehicle != preview.before.vehicle
        || Context::read(editor.addr()).as_ref() != Some(&preview.context)
    {
        return Err(Failure::Changed);
    }
    if super::MODE.load(Ordering::Acquire) != super::MODE_OFF
        || super::read_pointer(editor, super::DRAG_SOURCE_NODE_OFFSET) != 0
    {
        return Err(Failure::Busy);
    }
    let current = prepare(preview.context.clone(), preview.anchor.data.voxel_position)?;
    if current.before != preview.before
        || current.anchor != preview.anchor
        || current.ports != preview.ports
        || current.plan.records != preview.plan.records
    {
        return Err(Failure::Changed);
    }
    memory::commit(&preview.before, &preview.plan.records, &mut LiveMemory)
        .map_err(Failure::from)?;
    notify(&preview.ports, &preview.plan.removed, false);
    notify(&preview.ports, &preview.plan.added, true);
    #[cfg(feature = "electrical-dev-log")]
    super::dev_log_impl(format_args!(
        "rewire.applied vehicle=0x{vehicle:x} records={:?}",
        current.plan.records
    ));
    Ok(())
}

pub(super) unsafe fn tick(editor: *mut u8, electrical: bool) {
    if !electrical || editor.is_null() || super::connection_history::halted() {
        reset();
        return;
    }
    let context = Context::read(editor.addr());
    let request = REQUEST
        .lock()
        .ok()
        .map(|mut pending| pending.take(context.as_ref(), Instant::now()));
    if let Some(Ok(Some(require_history))) = request {
        let preview = PREVIEW.lock().ok().and_then(|mut preview| preview.take());
        if let Some(preview) = preview {
            // A toggle between selection and execution must not silently turn
            // the no-confirmation path into an irreversible edit.
            if needs_confirmation(require_history, super::connection_history::available()) {
                status(Status::Preview {
                    ports: preview.ports.len(),
                    added: preview.plan.added.len(),
                    removed: preview.plan.removed.len(),
                });
                if let Ok(mut pending) = PREVIEW.lock() {
                    *pending = Some(preview);
                }
                return;
            }
            let counts = Status::Applied {
                added: preview.plan.added.len(),
                removed: preview.plan.removed.len(),
            };
            let mut result = None;
            if super::connection_history::available() {
                let recorded = super::connection_history::run_recorded_bulk(
                    editor,
                    &preview.before,
                    &preview.plan.records,
                    || {
                        let value = apply(editor, &preview);
                        let success = value.is_ok();
                        result = Some(value);
                        success
                    },
                );
                if !recorded && result.is_none() {
                    result = Some(Err(Failure::HistoryUnavailable));
                }
            } else {
                result = Some(apply(editor, &preview));
            }
            let result = result.unwrap_or(Err(Failure::HistoryUnavailable));
            if let Err(Failure::Memory(error)) = result {
                // Report after the recorded-edit lock has been released; a
                // recovery failure intentionally clears/halts history.
                super::connection_history::report_memory_failure(error);
            }
            match result {
                Ok(()) => status(counts),
                Err(error) => status(Status::Refused(error)),
            }
        }
    } else if matches!(request, Some(Err(()))) {
        cancel_preview();
        status(Status::Refused(Failure::Changed));
    }
}

fn needs_confirmation(require_history: bool, history_available: bool) -> bool {
    require_history && !history_available
}

fn request_apply(require_history: bool) {
    let context = PREVIEW
        .lock()
        .ok()
        .and_then(|preview| preview.as_ref().map(|p| p.context.clone()));
    if let Some(context) = context {
        if REQUEST
            .lock()
            .is_ok_and(|mut pending| pending.queue(context, require_history))
        {
            status(Status::Queued);
        }
    }
}

pub(super) fn render(ui: &hudhook::imgui::Ui) {
    let armed = super::MODE.load(Ordering::Acquire) == super::MODE_REWIRE_ARMED;
    if super::help_button(ui,if armed {
        "Cancel Grid Selection"
    } else {
        "Rewire Grid to Anchor..."
    },"Click this button, then one electrical node in the intended grid. With Connection History enabled, apply immediately as one Undo step. Otherwise review and Confirm once; no second grid click is needed. Nodes connect directly to the unique anchor; old node-to-node links are removed. Other grids stay unchanged. Ambiguous grids and unsupported ports are refused.") {
        super::deactivate();
        super::SOURCE_INVALID.store(false, Ordering::Release);
        super::set_smart_source_status(None);
        if !armed {
            super::MODE.store(super::MODE_REWIRE_ARMED, Ordering::Release);
            status(Status::Select);
        }
    }
    let preview = PREVIEW.lock().ok().and_then(|preview| preview.clone());
    if REQUEST.lock().is_ok_and(|pending| pending.is_pending()) {
        return;
    }
    if let Some(preview) = preview {
        let position = preview.anchor.data.voxel_position;
        ui.separator();
        ui.text(format!(
            "Anchor ({},{},{}): {} ports; add {}, remove {}",
            position.x,
            position.y,
            position.z,
            preview.ports.len(),
            preview.plan.added.len(),
            preview.plan.removed.len()
        ));
        ui.text_wrapped("Save a test copy first. This replaces the selected grid's wiring.");
        ui.text_colored(
            [1.0, 0.8, 0.25, 1.0],
            "This preview requires confirmation because Connection History was unavailable.",
        );
        if super::help_button(ui,"Confirm Grid Rewire","Apply on the next editor refresh after rechecking the vehicle, grid and ports. No further grid click needed. Without Connection History this cannot be undone here; save a backup first.") {
            request_apply(false);
        }
        ui.same_line();
        if super::help_button(ui,"Cancel Rewire","Discard this preview without changing any wires. Existing connection history is preserved.") {
            cancel_preview();
            super::set_smart_source_status(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn automatic_rewire_requires_history_but_explicit_confirmation_does_not() {
        assert!(!needs_confirmation(true, true));
        assert!(needs_confirmation(true, false));
        assert!(!needs_confirmation(false, false));
        assert!(!needs_confirmation(false, true));
    }
    fn p(x: i32) -> VoxelPosition {
        VoxelPosition { x, y: 0, z: 0 }
    }
    fn r(a: i32, b: i32) -> Record {
        Record::electrical(p(a), p(b))
    }
    #[test]
    fn anchor_joining_middle_of_cluster_becomes_a_star() {
        let before = vec![r(1, 2), r(2, 3), r(0, 2)];
        let result = plan(&before, p(2), &[p(0)]).unwrap();
        assert_eq!(result.added, vec![(p(0), p(1)), (p(0), p(3))]);
        assert_eq!(result.removed.len(), 2);
        assert_eq!(result.records.len(), 3);
        assert!(result
            .records
            .iter()
            .all(|record| record.first() == p(0) || record.second() == p(0)));
    }
    #[test]
    fn unrelated_grids_and_logic_records_are_byte_exact() {
        let mut logic = r(1, 3);
        logic.0[0x28..0x2c].copy_from_slice(&1_i32.to_le_bytes());
        logic.0[0x18] = 123;
        let other = r(10, 11);
        let before = vec![r(0, 1), r(1, 2), other.clone(), logic.clone()];
        let result = plan(&before, p(1), &[p(0), p(10)]).unwrap();
        assert!(result.records.contains(&other));
        assert!(result.records.contains(&logic));
        assert_eq!(result.positions.len(), 3);
    }
    #[test]
    fn mixed_missing_duplicate_and_self_linked_grids_are_refused() {
        let before = vec![r(0, 1), r(1, 2)];
        assert_eq!(
            plan(&before, p(1), &[p(0), p(2)]).err(),
            Some(Failure::Ambiguous)
        );
        assert_eq!(plan(&before, p(1), &[]).err(), Some(Failure::NoAnchor));
        assert_eq!(
            plan(&[r(0, 1), r(1, 0)], p(0), &[p(0)]).err(),
            Some(Failure::InvalidGraph)
        );
        assert_eq!(
            plan(&[r(0, 0)], p(0), &[p(0)]).err(),
            Some(Failure::InvalidGraph)
        );
    }
    #[test]
    fn star_is_idempotent_and_cycles_only_lose_redundant_edges() {
        let before = vec![r(0, 1), r(1, 2), r(2, 3), r(3, 1)];
        let result = plan(&before, p(3), &[p(0)]).unwrap();
        assert_eq!(result.records.len(), 3);
        assert_eq!(
            plan(&result.records, p(3), &[p(0)]).err(),
            Some(Failure::AlreadyStar)
        );
        let (snapshot, mut memory) = memory::tests::fixture(&before, 15);
        let after = memory::commit(&snapshot, &result.records, &mut memory).unwrap();
        assert_eq!(
            memory::commit(&after, &before, &mut memory).unwrap(),
            snapshot
        );
    }
    #[test]
    fn excessive_grid_is_refused_before_mutation() {
        let records: Vec<_> = (0..512).map(|x| r(x, x + 1)).collect();
        assert_eq!(plan(&records, p(0), &[p(0)]).err(), Some(Failure::TooLarge));
    }
}
