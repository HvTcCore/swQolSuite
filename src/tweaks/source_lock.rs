use std::cmp::Ordering as Comparison;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::Context;
use hudhook::imgui::{Condition, Key, StyleColor};
use memory_rs::generate_aob_pattern;
use retour::GenericDetour;

use super::{Defaults, MemoryRegionExt, Tweak, TweakConfig};

mod auto_anchor;
mod connection_history;
mod connection_memory;
mod editor_actions;
mod grid_rewire;
mod logic_node_filter;

pub use connection_history::ConnectionHistoryTweak;
pub use logic_node_filter::LogicNodeFilterTweak;
pub(crate) use logic_node_filter::window_open_and_logic_active as logic_filter_window_open;

const ENABLED_DEFAULTS: Defaults<bool> = Defaults::new(true, false);
const SMART_SOURCE_DEFAULTS: Defaults<bool> = Defaults::new(true, false);
const PREVENT_CROSS_GRID_DEFAULTS: Defaults<bool> = Defaults::new(true, false);
const MODE_OFF: u8 = 0;
const MODE_ARMED: u8 = 1;
const MODE_LOCKED: u8 = 2;
const MODE_ANCHOR_ARMED: u8 = 3;
const MODE_REWIRE_ARMED: u8 = 4;
const NO_SOURCE_PRESET: u8 = u8::MAX;
const DEFAULT_SOURCE_PRESET_COUNT: usize = 3;
const MAX_SOURCE_PRESETS: usize = 16;
const LOGIC_EDITOR_MODE: i32 = 4;
const ELECTRIC_LOGIC_TYPE: i32 = 4;

const EDITOR_MODE_OFFSET: usize = 0xe7c;
const LOGIC_BUTTON_CANDIDATE_OFFSETS: [usize; 2] = [0x5d0, 0x5d8];
const LOGIC_BUTTON_PANEL_OFFSET: usize = 0x20;
const LOGIC_TAB_PANEL_ELECTRIC_BUTTON_OFFSET: usize = 0xc0;
const LOGIC_TAB_BUTTON_SELECTED_OFFSET: usize = 0x128;
const LOGIC_TAB_PANEL_VTABLE_RVA: usize = 0xb683d8;
const HOVER_TARGET_NODE_OFFSET: usize = 0xb40;
const HOVER_TARGET_DATA_OFFSET: usize = 0xb48;
const DRAG_SOURCE_NODE_OFFSET: usize = 0xb60;
const DRAG_SOURCE_DATA_OFFSET: usize = 0xb68;
const VEHICLE_OFFSET: usize = 0x13c8;
const NODE_LOGIC_TYPE_OFFSET: usize = 0x34;

const VEHICLE_CONNECTIONS_OFFSET: usize = 0x50;
const RING_DATA_OFFSET: usize = 0x00;
const RING_CAPACITY_OFFSET: usize = 0x08;
const RING_START_OFFSET: usize = 0x0c;
const RING_LENGTH_OFFSET: usize = 0x10;
const LOGIC_CONNECTION_SIZE: usize = 0x30;
const LOGIC_CONNECTION_TARGET_OFFSET: usize = 0x0c;
const LOGIC_CONNECTION_TYPE_OFFSET: usize = 0x28;
const MAX_RING_ITEMS: u32 = 1_000_000;
const MAX_GRID_ANCHORS: usize = 64;

#[repr(C)]
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct VoxelPosition {
    x: i32,
    y: i32,
    z: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NodeSelectionData {
    voxel_position: VoxelPosition,
    component_group: i32,
    component: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PinnedSource {
    node: usize,
    vehicle: usize,
    component: usize,
    data: NodeSelectionData,
}

#[derive(Clone, Copy)]
struct ResolvedAnchor {
    source: PinnedSource,
    automatic: Option<auto_anchor::Kind>,
}

#[derive(Clone)]
struct SourcePreset {
    name: String,
    source: Option<PinnedSource>,
}

#[derive(Clone, Copy)]
struct DragEndpoint {
    node: usize,
    vehicle: usize,
    data: NodeSelectionData,
}

#[derive(Clone, Copy)]
struct ElectricalConnectionRecord {
    ring_index: u32,
    source: VoxelPosition,
    target: VoxelPosition,
}

#[derive(Clone, Copy)]
struct DisconnectNotification {
    component: usize,
    node_position: VoxelPosition,
    logic_type: i32,
    callback: ComponentConnectionChangedFn,
}

enum CleanupAttempt {
    Removed,
    UnknownEndpoint,
    NoLongerRedundant,
}

#[derive(Clone, Copy)]
enum SmartSourceStatus {
    GridRewire(grid_rewire::Status),
    Redirected {
        clicked: VoxelPosition,
        inherited: VoxelPosition,
        automatic: Option<auto_anchor::Kind>,
    },
    ReverseRedirected {
        outside: VoxelPosition,
        inherited: VoxelPosition,
        automatic: Option<auto_anchor::Kind>,
    },
    DirectRemoval {
        first: VoxelPosition,
        second: VoxelPosition,
    },
    AlreadyDirectlyAnchored {
        target: VoxelPosition,
        anchor: VoxelPosition,
    },
    CleanupComplete {
        removed: u32,
        skipped_unknown: u32,
        skipped_ambiguous: u32,
    },
    CrossGridBlocked {
        source_anchor: VoxelPosition,
        target_anchor: VoxelPosition,
    },
    MixedGridBlocked {
        position: VoxelPosition,
        anchor_count: u32,
    },
    NoAnchor {
        clicked: VoxelPosition,
    },
    MultipleAnchors {
        clicked: VoxelPosition,
        count: u32,
    },
    DiscoveryFailed {
        error: auto_anchor::ScanError,
        blocked: bool,
    },
    AnchorAdded {
        position: VoxelPosition,
    },
    AnchorLimitReached,
    InvalidConnectionData,
}

type EditorLogicUpdateFn =
    extern "fastcall" fn(*mut u8, usize, usize, usize, usize, usize, i32, i32);
type ComponentLookupFn = extern "fastcall" fn(*mut u8, *const VoxelPosition) -> *mut u8;
type RingRemoveFn = extern "fastcall" fn(*mut u8, u32);
type ComponentConnectionChangedFn = extern "fastcall" fn(*mut u8, *const VoxelPosition, i32, bool);

static EDITOR_LOGIC_UPDATE_ORIGINAL: OnceLock<EditorLogicUpdateFn> = OnceLock::new();
static COMPONENT_LOOKUP: OnceLock<ComponentLookupFn> = OnceLock::new();
static RING_REMOVE: OnceLock<RingRemoveFn> = OnceLock::new();
static PINNED_SOURCE: Mutex<Option<PinnedSource>> = Mutex::new(None);
static SOURCE_PRESETS: Mutex<Vec<SourcePreset>> = Mutex::new(Vec::new());
static GRID_ANCHORS: Mutex<Vec<PinnedSource>> = Mutex::new(Vec::new());
static AUTO_ANCHOR_OPTIONS: Mutex<auto_anchor::Options> = Mutex::new(auto_anchor::Options::DEFAULT);
static AUTO_ANCHOR_LAYOUT: Mutex<Option<auto_anchor::Layout>> = Mutex::new(None);
static AUTO_OPTIONS_CHANGED: AtomicBool = AtomicBool::new(false);
static SMART_ORIGINAL_SOURCE: Mutex<Option<DragEndpoint>> = Mutex::new(None);
static SMART_SOURCE_STATUS: Mutex<Option<SmartSourceStatus>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(true);
static SMART_SOURCE_ENABLED: AtomicBool = AtomicBool::new(true);
static PREVENT_CROSS_GRID: AtomicBool = AtomicBool::new(false);
static SMART_DRAG_REDIRECTED: AtomicBool = AtomicBool::new(false);
static ELECTRICAL_TAB_ACTIVE: AtomicBool = AtomicBool::new(false);
static EDITOR_POINTER: AtomicUsize = AtomicUsize::new(0);
static LOGIC_TAB_PANEL_POINTER: AtomicUsize = AtomicUsize::new(0);
static LOGIC_TAB_PANEL_VTABLE: AtomicUsize = AtomicUsize::new(0);
static CLEANUP_REQUESTED: Mutex<editor_actions::Pending<()>> =
    Mutex::new(editor_actions::Pending::new());
static DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static SOURCE_INVALID: AtomicBool = AtomicBool::new(false);
static MODE: AtomicU8 = AtomicU8::new(MODE_OFF);
static PENDING_SOURCE_PRESET: AtomicU8 = AtomicU8::new(NO_SOURCE_PRESET);
static ACTIVE_SOURCE_PRESET: AtomicU8 = AtomicU8::new(NO_SOURCE_PRESET);

#[cfg(feature = "electrical-dev-log")]
static DEV_LOG_FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
#[cfg(feature = "electrical-dev-log")]
static DEV_LOG_ACTIVE: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "electrical-dev-log")]
fn dev_log_impl(arguments: std::fmt::Arguments<'_>) {
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    if !DEV_LOG_ACTIVE.load(Ordering::Acquire) {
        return;
    }

    let Ok(mut file_slot) = DEV_LOG_FILE.lock() else {
        return;
    };
    if file_slot.is_none() {
        let path = std::env::current_exe()
            .ok()
            .and_then(|executable| executable.parent().map(std::path::Path::to_path_buf))
            .map(|parent| parent.join("swQolSuite-dev.log"));
        *file_slot = path.and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        });
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    if let Some(file) = file_slot.as_mut() {
        let _ = writeln!(file, "[{timestamp}] {arguments}");
        let _ = file.flush();
    }
}

#[cfg(feature = "electrical-dev-log")]
fn start_dev_log() {
    DEV_LOG_ACTIVE.store(true, Ordering::Release);
}

#[cfg(not(feature = "electrical-dev-log"))]
fn start_dev_log() {}

#[cfg(feature = "electrical-dev-log")]
fn stop_dev_log() {
    dev_log_impl(format_args!("session.end"));
    DEV_LOG_ACTIVE.store(false, Ordering::Release);
    if let Ok(mut file_slot) = DEV_LOG_FILE.lock() {
        *file_slot = None;
    }
}

#[cfg(not(feature = "electrical-dev-log"))]
fn stop_dev_log() {}

#[cfg(feature = "electrical-dev-log")]
macro_rules! dev_log {
    ($($argument:tt)*) => {
        dev_log_impl(format_args!($($argument)*))
    };
}

#[cfg(not(feature = "electrical-dev-log"))]
macro_rules! dev_log {
    ($($argument:tt)*) => {};
}

unsafe fn read_pointer(base: *const u8, offset: usize) -> usize {
    std::ptr::read_unaligned(base.add(offset).cast::<usize>())
}

unsafe fn write_pointer(base: *mut u8, offset: usize, value: usize) {
    std::ptr::write_unaligned(base.add(offset).cast::<usize>(), value);
}

unsafe fn read_i32(base: *const u8, offset: usize) -> i32 {
    std::ptr::read_unaligned(base.add(offset).cast::<i32>())
}

unsafe fn read_u32(base: *const u8, offset: usize) -> u32 {
    std::ptr::read_unaligned(base.add(offset).cast::<u32>())
}

unsafe fn read_u8(base: *const u8, offset: usize) -> u8 {
    std::ptr::read_unaligned(base.add(offset))
}

unsafe fn read_voxel_position(base: *const u8, offset: usize) -> VoxelPosition {
    std::ptr::read_unaligned(base.add(offset).cast::<VoxelPosition>())
}

unsafe fn read_selection_data(base: *const u8, offset: usize) -> NodeSelectionData {
    std::ptr::read_unaligned(base.add(offset).cast::<NodeSelectionData>())
}

unsafe fn write_selection_data(base: *mut u8, offset: usize, data: NodeSelectionData) {
    std::ptr::write_unaligned(base.add(offset).cast::<NodeSelectionData>(), data);
}

fn clear_pinned_source() {
    if let Ok(mut pinned) = PINNED_SOURCE.lock() {
        *pinned = None;
    }
}

fn clear_source_presets() {
    if let Ok(mut presets) = SOURCE_PRESETS.lock() {
        presets.clear();
    }
    PENDING_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    ACTIVE_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
}

fn reset_source_presets() {
    if let Ok(mut presets) = SOURCE_PRESETS.lock() {
        *presets = (1..=DEFAULT_SOURCE_PRESET_COUNT)
            .map(|number| SourcePreset { name: format!("Slot {number}"), source: None })
            .collect();
    }
    PENDING_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    ACTIVE_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
}

fn clear_grid_anchors() {
    if let Ok(mut anchors) = GRID_ANCHORS.lock() {
        dev_log!("anchors.clear count={}", anchors.len());
        anchors.clear();
    }
    clear_smart_drag_source();
}

fn clear_smart_drag_source() {
    if let Ok(mut source) = SMART_ORIGINAL_SOURCE.lock() {
        *source = None;
    }
    SMART_DRAG_REDIRECTED.store(false, Ordering::Release);
}

fn set_smart_drag_source(source: Option<DragEndpoint>) {
    #[cfg(feature = "electrical-dev-log")]
    if let Some(source) = source {
        dev_log!(
            "drag.start position=({},{},{}) node=0x{:x} vehicle=0x{:x}",
            source.data.voxel_position.x,
            source.data.voxel_position.y,
            source.data.voxel_position.z,
            source.node,
            source.vehicle
        );
    } else {
        dev_log!("drag.start no valid electrical source");
    }
    if let Ok(mut current) = SMART_ORIGINAL_SOURCE.lock() {
        *current = source;
    }
}

fn grid_anchor_count() -> usize {
    GRID_ANCHORS.lock().map_or(0, |anchors| anchors.len())
}

fn same_electrical_location(
    first_vehicle: usize,
    first_position: VoxelPosition,
    second_vehicle: usize,
    second_position: VoxelPosition,
) -> bool {
    first_vehicle == second_vehicle && first_position == second_position
}

#[cfg(feature = "electrical-dev-log")]
fn anchor_positions(anchors: &[PinnedSource]) -> String {
    anchors
        .iter()
        .map(|anchor| {
            let position = anchor.data.voxel_position;
            format!("({},{},{})", position.x, position.y, position.z)
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(feature = "electrical-dev-log")]
fn connection_edges(connections: &[(VoxelPosition, VoxelPosition)]) -> String {
    connections
        .iter()
        .map(|(source, target)| {
            format!(
                "({},{},{})>({},{},{})",
                source.x, source.y, source.z, target.x, target.y, target.z
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn set_smart_source_status(status: Option<SmartSourceStatus>) {
    if let Ok(mut current) = SMART_SOURCE_STATUS.lock() {
        *current = status;
    }
}

fn set_auto_anchor_options(options: auto_anchor::Options) {
    if let Ok(mut current) = AUTO_ANCHOR_OPTIONS.lock() {
        if *current != options {
            *current = options;
            AUTO_OPTIONS_CHANGED.store(true, Ordering::Release);
            dev_log!("setting.auto_anchors options={options:?}");
        }
    }
}

fn help_tip(ui: &hudhook::imgui::Ui, help: &str) {
    use hudhook::imgui::ItemHoveredFlags;
    if ui.is_item_hovered_with_flags(
        ItemHoveredFlags::DELAY_NORMAL | ItemHoveredFlags::ALLOW_WHEN_DISABLED,
    ) {
        ui.tooltip(|| {
            let _wrap = ui.push_text_wrap_pos_with_pos(420.0);
            ui.text(help);
        });
    }
}
fn help_button(ui: &hudhook::imgui::Ui, label: impl AsRef<str>, help: &str) -> bool {
    let clicked = ui.button(label);
    help_tip(ui, help);
    clicked
}
fn help_checkbox(ui: &hudhook::imgui::Ui, label: &str, value: &mut bool, help: &str) {
    ui.checkbox(label, value);
    help_tip(ui, help);
}

fn render_auto_anchor_settings(ui: &hudhook::imgui::Ui) {
    let Ok(mut options) = AUTO_ANCHOR_OPTIONS.lock().map(|options| *options) else {
        ui.text("Automatic anchor settings are temporarily unavailable.");
        return;
    };
    ui.text("Automatic Anchor Types");
    help_checkbox(ui,"Automatically find Grid Anchors", &mut options.enabled,
        "Manual anchors always take priority. Otherwise follow existing wires and choose one unique candidate in the first enabled priority tier. Ties are not guessed: select a manual anchor with F7. Changing settings cancels the current Smart Source drag, but does not rewrite wires.");
    if !AUTO_ANCHOR_LAYOUT
        .lock()
        .is_ok_and(|layout| layout.is_some())
    {
        ui.text_wrapped("Automatic discovery is unavailable for this game build. Disable it to use manual Grid Anchors only.");
    }
    ui.text("Priority (manual anchors first)");
    help_checkbox(ui,"1. Circuit Breakers", &mut options.circuit_breakers,
        "First priority with relays. The two terminals remain separate, even when the breaker is ON. Two equally ranked candidates are ambiguous.");
    help_checkbox(ui,"1. Relays / Solenoids", &mut options.relays,
        "First priority with breakers. Only actual wires are followed; an internal switch never joins the two terminals for anchor discovery.");
    help_checkbox(ui,"2. Electrical Connectors", &mut options.connectors,
        "Second priority: connectors with electrical ports. Mechanical or fluid-only connectors are not electrical anchors.");
    help_checkbox(
        ui,
        "3. Generators",
        &mut options.generators,
        "Third priority, used only when no enabled higher-priority candidate is present.",
    );
    help_checkbox(ui,"4. Batteries (fallback)", &mut options.batteries,
        "Optional last-priority fallback, OFF by default. Avoids unintentionally treating the supply side of a switch as your intended anchor.");
    if help_button(ui,"Reset Automatic Anchor Settings",
        "Restore default filters: breakers, relays, electrical connectors and generators ON; batteries OFF. Use the main Save Config button to keep preferences. Anchor ports and source slots are session-only.") {
        options = auto_anchor::Options::DEFAULT;
    }
    set_auto_anchor_options(options);
}

#[allow(clippy::too_many_lines)] // One exhaustive mapping of small status messages.
fn smart_source_status_text(status: SmartSourceStatus) -> (String, [f32; 4]) {
    match status {
        SmartSourceStatus::GridRewire(status) => grid_rewire::status_text(status),
        SmartSourceStatus::Redirected { clicked, inherited, automatic } => (
            format!(
                "Smart Source: ({},{},{}) -> {} ({},{},{})",
                clicked.x, clicked.y, clicked.z,
                automatic.map_or("Manual Grid Anchor", auto_anchor::Kind::label),
                inherited.x, inherited.y, inherited.z
            ),
            [0.35, 1.0, 0.55, 1.0],
        ),
        SmartSourceStatus::ReverseRedirected { outside, inherited, automatic } => (
            format!(
                "Smart Source: outside ({},{},{}) joined {} ({},{},{})",
                outside.x, outside.y, outside.z,
                automatic.map_or("Manual Grid Anchor", auto_anchor::Kind::label),
                inherited.x, inherited.y, inherited.z
            ),
            [0.35, 1.0, 0.55, 1.0],
        ),
        SmartSourceStatus::DirectRemoval { first, second } => (
            format!(
                "Existing direct connection preserved for removal: ({},{},{}) - ({},{},{})",
                first.x, first.y, first.z, second.x, second.y, second.z
            ),
            [0.35, 1.0, 0.55, 1.0],
        ),
        SmartSourceStatus::AlreadyDirectlyAnchored { target, anchor } => (
            format!(
                "Smart Source: ({},{},{}) is already directly connected to Anchor ({},{},{})",
                target.x, target.y, target.z, anchor.x, anchor.y, anchor.z
            ),
            [0.35, 1.0, 0.55, 1.0],
        ),
        SmartSourceStatus::CleanupComplete {
            removed,
            skipped_unknown,
            skipped_ambiguous,
        } => (
            format!(
                "Redundant cleanup: removed {removed}, skipped unknown {skipped_unknown}, ambiguous {skipped_ambiguous}"
            ),
            if skipped_unknown == 0 && skipped_ambiguous == 0 {
                [0.35, 1.0, 0.55, 1.0]
            } else {
                [1.0, 0.8, 0.25, 1.0]
            },
        ),
        SmartSourceStatus::CrossGridBlocked { source_anchor, target_anchor } => (
            format!(
                "Cross-grid connection blocked: Anchor ({},{},{}) != ({},{},{})",
                source_anchor.x,
                source_anchor.y,
                source_anchor.z,
                target_anchor.x,
                target_anchor.y,
                target_anchor.z
            ),
            [1.0, 0.8, 0.25, 1.0],
        ),
        SmartSourceStatus::MixedGridBlocked { position, anchor_count } => (
            format!(
                "Connection blocked: network at ({},{},{}) has {} possible anchors; select one manually",
                position.x, position.y, position.z, anchor_count
            ),
            [1.0, 0.35, 0.25, 1.0],
        ),
        SmartSourceStatus::NoAnchor { clicked } => (
            format!(
                "Smart Source skipped ({},{},{}): no eligible anchor in this network",
                clicked.x, clicked.y, clicked.z
            ),
            [1.0, 0.8, 0.25, 1.0],
        ),
        SmartSourceStatus::MultipleAnchors { clicked, count } => (
            format!(
                "Smart Source skipped ({},{},{}): {} matching anchors; select one manually",
                clicked.x, clicked.y, clicked.z, count
            ),
            [1.0, 0.8, 0.25, 1.0],
        ),
        SmartSourceStatus::DiscoveryFailed { error, blocked } => (
            format!("{}: {}", if blocked { "Connection blocked" } else { "Smart Source skipped" }, error.message()),
            [1.0, 0.35, 0.25, 1.0],
        ),
        SmartSourceStatus::AnchorAdded { position } => (
            format!(
                "Grid Anchor added at ({},{},{})",
                position.x, position.y, position.z
            ),
            [0.35, 1.0, 0.55, 1.0],
        ),
        SmartSourceStatus::AnchorLimitReached => (
            format!("Grid Anchor limit reached ({MAX_GRID_ANCHORS})"),
            [1.0, 0.35, 0.25, 1.0],
        ),
        SmartSourceStatus::InvalidConnectionData => (
            "Smart Source diagnostic: invalid connection data".to_owned(),
            [1.0, 0.35, 0.25, 1.0],
        ),
    }
}

fn deactivate() {
    grid_rewire::cancel_preview();
    MODE.store(MODE_OFF, Ordering::Release);
    PENDING_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    ACTIVE_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    DRAG_ACTIVE.store(false, Ordering::Release);
    clear_smart_drag_source();
    clear_pinned_source();
}

fn source_lock_mode_is_active() -> bool {
    matches!(MODE.load(Ordering::Acquire), MODE_ARMED | MODE_LOCKED)
}

fn source_preset_id(index: usize) -> Option<u8> {
    let id = u8::try_from(index).ok()?;
    (index < MAX_SOURCE_PRESETS).then_some(id)
}

fn add_source_preset() {
    if let Ok(mut presets) = SOURCE_PRESETS.lock() {
        if presets.len() >= MAX_SOURCE_PRESETS {
            return;
        }
        let number = presets.len() + 1;
        presets.push(SourcePreset { name: format!("Slot {number}"), source: None });
        dev_log!("source_preset.added index={}", number - 1);
    }
}

fn rename_source_preset(index: usize, name: &str) {
    if let Ok(mut presets) = SOURCE_PRESETS.lock() {
        let Some(preset) = presets.get_mut(index) else {
            return;
        };
        preset.name = name.chars().take(40).collect();
    }
}

fn source_preset_name(index: usize) -> Option<String> {
    SOURCE_PRESETS.lock().ok().and_then(|presets| {
        presets.get(index).map(|preset| {
            let trimmed = preset.name.trim();
            if trimmed.is_empty() {
                format!("Slot {}", index + 1)
            } else {
                trimmed.to_owned()
            }
        })
    })
}

fn arm_source_selection() {
    clear_pinned_source();
    PENDING_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    ACTIVE_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    DRAG_ACTIVE.store(false, Ordering::Release);
    SOURCE_INVALID.store(false, Ordering::Release);
    MODE.store(MODE_ARMED, Ordering::Release);
}

fn arm_source_preset_selection(index: usize) {
    let Some(preset_id) = source_preset_id(index) else {
        return;
    };
    clear_pinned_source();
    PENDING_SOURCE_PRESET.store(preset_id, Ordering::Release);
    ACTIVE_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    DRAG_ACTIVE.store(false, Ordering::Release);
    SOURCE_INVALID.store(false, Ordering::Release);
    MODE.store(MODE_ARMED, Ordering::Release);
    dev_log!("source_preset.arm index={index}");
}

fn arm_anchor_selection() {
    clear_pinned_source();
    DRAG_ACTIVE.store(false, Ordering::Release);
    SOURCE_INVALID.store(false, Ordering::Release);
    MODE.store(MODE_ANCHOR_ARMED, Ordering::Release);
}

fn toggle_source_lock_selection() {
    if MODE.load(Ordering::Acquire) == MODE_OFF {
        arm_source_selection();
    } else {
        deactivate();
        SOURCE_INVALID.store(false, Ordering::Release);
    }
}

fn toggle_anchor_selection() {
    if MODE.load(Ordering::Acquire) == MODE_ANCHOR_ARMED {
        deactivate();
    } else {
        arm_anchor_selection();
    }
}

fn invalidate_source() {
    deactivate();
    SOURCE_INVALID.store(true, Ordering::Release);
}

unsafe fn editor_is_in_logic_mode(editor: *const u8) -> bool {
    read_i32(editor, EDITOR_MODE_OFFSET) == LOGIC_EDITOR_MODE
}

fn looks_like_user_pointer(pointer: usize) -> bool {
    (0x1_0000..=0x0000_7fff_ffff_ffff).contains(&pointer)
}

unsafe fn valid_logic_tab_panel(panel: usize) -> bool {
    looks_like_user_pointer(panel)
        && read_pointer(panel as *const u8, 0) == LOGIC_TAB_PANEL_VTABLE.load(Ordering::Acquire)
}

unsafe fn discover_logic_tab_panel(editor: *const u8) -> Option<usize> {
    let cached = LOGIC_TAB_PANEL_POINTER.load(Ordering::Acquire);
    if valid_logic_tab_panel(cached) {
        return Some(cached);
    }
    LOGIC_TAB_PANEL_POINTER.store(0, Ordering::Release);

    for offset in LOGIC_BUTTON_CANDIDATE_OFFSETS {
        let button = read_pointer(editor, offset);
        if !looks_like_user_pointer(button) {
            continue;
        }
        let panel = read_pointer(button as *const u8, LOGIC_BUTTON_PANEL_OFFSET);
        if valid_logic_tab_panel(panel) {
            LOGIC_TAB_PANEL_POINTER.store(panel, Ordering::Release);
            dev_log!("logic_tab_panel discovered=0x{panel:x} via_editor_offset=0x{offset:x}");
            return Some(panel);
        }
    }
    None
}

unsafe fn editor_is_in_electrical_tab(editor: *const u8) -> bool {
    if !editor_is_in_logic_mode(editor) {
        return false;
    }
    let Some(panel) = discover_logic_tab_panel(editor) else {
        return false;
    };
    let electric_button = read_pointer(panel as *const u8, LOGIC_TAB_PANEL_ELECTRIC_BUTTON_OFFSET);
    looks_like_user_pointer(electric_button)
        && read_u8(
            electric_button as *const u8,
            LOGIC_TAB_BUTTON_SELECTED_OFFSET,
        ) != 0
}

fn update_electrical_tab_state(editor: *const u8) -> bool {
    let active = !editor.is_null() && unsafe { editor_is_in_electrical_tab(editor) };
    let previous = ELECTRICAL_TAB_ACTIVE.swap(active, Ordering::AcqRel);
    if previous != active {
        dev_log!("electrical_tab active={active}");
        if !active {
            grid_rewire::reset();
        }
    }
    active
}

fn refresh_electrical_tab_state() -> bool {
    update_electrical_tab_state(EDITOR_POINTER.load(Ordering::Acquire) as *const u8)
}

unsafe fn ring_item(ring: *const u8, item_size: usize, index: u32) -> Option<*const u8> {
    let data = read_pointer(ring, RING_DATA_OFFSET);
    let capacity = read_u32(ring, RING_CAPACITY_OFFSET);
    let start = read_u32(ring, RING_START_OFFSET);
    let length = read_u32(ring, RING_LENGTH_OFFSET);
    if data == 0
        || capacity == 0
        || capacity > MAX_RING_ITEMS
        || length > capacity
        || index >= length
        || start >= capacity
    {
        return None;
    }

    let physical_index = (u64::from(start) + u64::from(index)) % u64::from(capacity);
    let byte_offset = usize::try_from(physical_index)
        .ok()?
        .checked_mul(item_size)?;
    Some((data as *const u8).add(byte_offset))
}

unsafe fn electrical_connection_records(
    vehicle: *const u8,
) -> Option<Vec<ElectricalConnectionRecord>> {
    let connections = vehicle.add(VEHICLE_CONNECTIONS_OFFSET);
    let length = read_u32(connections, RING_LENGTH_OFFSET);
    if length > MAX_RING_ITEMS {
        return None;
    }

    let mut electrical = Vec::new();
    for index in 0..length {
        let connection = ring_item(connections, LOGIC_CONNECTION_SIZE, index)?;
        if read_i32(connection, LOGIC_CONNECTION_TYPE_OFFSET) == ELECTRIC_LOGIC_TYPE {
            electrical.push(ElectricalConnectionRecord {
                ring_index: index,
                source: read_voxel_position(connection, 0),
                target: read_voxel_position(connection, LOGIC_CONNECTION_TARGET_OFFSET),
            });
        }
    }

    Some(electrical)
}

unsafe fn electrical_connections(
    vehicle: *const u8,
) -> Option<Vec<(VoxelPosition, VoxelPosition)>> {
    Some(
        electrical_connection_records(vehicle)?
            .into_iter()
            .map(|connection| (connection.source, connection.target))
            .collect(),
    )
}

fn grid_distances(
    start: VoxelPosition,
    connections: &[(VoxelPosition, VoxelPosition)],
) -> HashMap<VoxelPosition, u32> {
    let mut neighbors: HashMap<VoxelPosition, Vec<VoxelPosition>> = HashMap::new();
    for &(source, target) in connections {
        neighbors.entry(source).or_default().push(target);
        neighbors.entry(target).or_default().push(source);
    }
    let mut distances = HashMap::from([(start, 0_u32)]);
    let mut queue = VecDeque::from([start]);

    while let Some(current) = queue.pop_front() {
        let next_distance = distances[&current].saturating_add(1);
        if let Some(adjacent) = neighbors.get(&current) {
            for &neighbor in adjacent {
                if let std::collections::hash_map::Entry::Vacant(entry) = distances.entry(neighbor)
                {
                    entry.insert(next_distance);
                    queue.push_back(neighbor);
                }
            }
        }
    }

    distances
}

fn direct_connection_exists(
    connections: &[(VoxelPosition, VoxelPosition)],
    first: VoxelPosition,
    second: VoxelPosition,
) -> bool {
    connections.iter().any(|&(source, target)| {
        (source == first && target == second) || (source == second && target == first)
    })
}

fn unique_direct_anchor_for_edge(
    connections: &[(VoxelPosition, VoxelPosition)],
    anchors: &[VoxelPosition],
    first: VoxelPosition,
    second: VoxelPosition,
) -> Result<Option<VoxelPosition>, u32> {
    let matching: Vec<VoxelPosition> = anchors
        .iter()
        .copied()
        .filter(|&anchor| {
            anchor != first
                && anchor != second
                && direct_connection_exists(connections, anchor, first)
                && direct_connection_exists(connections, anchor, second)
        })
        .collect();
    match matching.as_slice() {
        [] => Ok(None),
        [anchor] => Ok(Some(*anchor)),
        _ => Err(u32::try_from(matching.len()).unwrap_or(u32::MAX)),
    }
}

unsafe fn prepare_disconnect_notification(
    vehicle: usize,
    position: VoxelPosition,
) -> Option<DisconnectNotification> {
    let lookup = COMPONENT_LOOKUP.get().copied()?;
    let layout = AUTO_ANCHOR_LAYOUT.lock().ok().and_then(|layout| *layout)?;
    // Inspect live ports directly: bulk cleanup must not depend on which nodes
    // happened to be hovered/clicked earlier in this session.
    let ports = auto_anchor::inspect_logic_ports(
        layout,
        vehicle,
        &[(position, ELECTRIC_LOGIC_TYPE)],
        |position| lookup(vehicle as *mut u8, &position).addr(),
    )
    .ok()?;
    let port = &ports.first()?.port;
    Some(DisconnectNotification {
        component: port.source.component,
        node_position: port.local_position,
        logic_type: ELECTRIC_LOGIC_TYPE,
        callback: std::mem::transmute::<usize, ComponentConnectionChangedFn>(port.callback),
    })
}

fn cleanup_candidates(
    records: &[ElectricalConnectionRecord],
    connections: &[(VoxelPosition, VoxelPosition)],
    anchors: &[VoxelPosition],
) -> (Vec<(VoxelPosition, VoxelPosition, VoxelPosition)>, u32) {
    let mut candidates = Vec::new();
    let mut skipped_ambiguous = 0_u32;
    for record in records {
        match unique_direct_anchor_for_edge(connections, anchors, record.source, record.target) {
            Ok(Some(anchor)) => candidates.push((record.source, record.target, anchor)),
            Err(count) => {
                // The exact count is only needed by development diagnostics.
                let _ = count;
                skipped_ambiguous = skipped_ambiguous.saturating_add(1);
                dev_log!(
                    "cleanup.skip edge=({},{},{})>({},{},{}) reason=ambiguous shared_anchors={}",
                    record.source.x,
                    record.source.y,
                    record.source.z,
                    record.target.x,
                    record.target.y,
                    record.target.z,
                    count
                );
            },
            Ok(None) => {},
        }
    }
    (candidates, skipped_ambiguous)
}

unsafe fn try_remove_cleanup_candidate(
    vehicle: usize,
    first: VoxelPosition,
    second: VoxelPosition,
    expected_anchor: VoxelPosition,
    remove: RingRemoveFn,
) -> CleanupAttempt {
    let Some(current_records) = electrical_connection_records(vehicle as *const u8) else {
        return CleanupAttempt::NoLongerRedundant;
    };
    let current_connections: Vec<_> = current_records
        .iter()
        .map(|connection| (connection.source, connection.target))
        .collect();
    let Ok(anchors) =
        resolve_network_anchors(vehicle, &grid_distances(first, &current_connections))
    else {
        return CleanupAttempt::UnknownEndpoint;
    };
    if anchors.len() != 1 || anchors[0].source.data.voxel_position != expected_anchor {
        return CleanupAttempt::NoLongerRedundant;
    }
    if unique_direct_anchor_for_edge(&current_connections, &[expected_anchor], first, second)
        != Ok(Some(expected_anchor))
    {
        return CleanupAttempt::NoLongerRedundant;
    }
    let Some(record) = current_records.iter().find(|record| {
        (record.source == first && record.target == second)
            || (record.source == second && record.target == first)
    }) else {
        return CleanupAttempt::NoLongerRedundant;
    };
    let Some(first_notification) = prepare_disconnect_notification(vehicle, first) else {
        dev_log!(
            "cleanup.skip edge=({},{},{})>({},{},{}) reason=unknown_first_node",
            first.x,
            first.y,
            first.z,
            second.x,
            second.y,
            second.z
        );
        return CleanupAttempt::UnknownEndpoint;
    };
    let Some(second_notification) = prepare_disconnect_notification(vehicle, second) else {
        dev_log!(
            "cleanup.skip edge=({},{},{})>({},{},{}) reason=unknown_second_node",
            first.x,
            first.y,
            first.z,
            second.x,
            second.y,
            second.z
        );
        return CleanupAttempt::UnknownEndpoint;
    };

    remove(
        (vehicle as *mut u8).add(VEHICLE_CONNECTIONS_OFFSET),
        record.ring_index,
    );
    (first_notification.callback)(
        first_notification.component as *mut u8,
        &first_notification.node_position,
        first_notification.logic_type,
        false,
    );
    (second_notification.callback)(
        second_notification.component as *mut u8,
        &second_notification.node_position,
        second_notification.logic_type,
        false,
    );
    dev_log!(
        "cleanup.remove edge=({},{},{})>({},{},{}) anchor=({},{},{})",
        first.x,
        first.y,
        first.z,
        second.x,
        second.y,
        second.z,
        expected_anchor.x,
        expected_anchor.y,
        expected_anchor.z
    );
    CleanupAttempt::Removed
}

unsafe fn cleanup_redundant_connections(editor: *mut u8) {
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    let Some(remove) = RING_REMOVE.get().copied() else {
        return;
    };
    if vehicle == 0 {
        return;
    }
    let Some(initial_records) = electrical_connection_records(vehicle as *const u8) else {
        return;
    };
    let initial_connections: Vec<_> = initial_records
        .iter()
        .map(|connection| (connection.source, connection.target))
        .collect();

    let (candidates, mut skipped_unknown, skipped_ambiguous) =
        cleanup_network_candidates(&initial_records, &initial_connections, |distances| {
            resolve_network_anchors(vehicle, distances).map(|anchors| {
                anchors
                    .into_iter()
                    .map(|anchor| anchor.source.data.voxel_position)
                    .collect()
            })
        });

    let mut removed = 0_u32;
    dev_log!(
        "cleanup.start candidates={} skipped_unknown={} skipped_ambiguous={}",
        candidates.len(),
        skipped_unknown,
        skipped_ambiguous
    );
    for (first, second, expected_anchor) in candidates {
        match try_remove_cleanup_candidate(vehicle, first, second, expected_anchor, remove) {
            CleanupAttempt::Removed => removed = removed.saturating_add(1),
            CleanupAttempt::UnknownEndpoint => {
                skipped_unknown = skipped_unknown.saturating_add(1);
            },
            CleanupAttempt::NoLongerRedundant => {},
        }
    }

    dev_log!(
        "cleanup.finish removed={} skipped_unknown={} skipped_ambiguous={}",
        removed,
        skipped_unknown,
        skipped_ambiguous
    );
    set_smart_source_status(Some(SmartSourceStatus::CleanupComplete {
        removed,
        skipped_unknown,
        skipped_ambiguous,
    }));
}

fn cleanup_network_candidates(
    records: &[ElectricalConnectionRecord],
    connections: &[(VoxelPosition, VoxelPosition)],
    mut resolve: impl FnMut(
        &HashMap<VoxelPosition, u32>,
    ) -> Result<Vec<VoxelPosition>, auto_anchor::ScanError>,
) -> (Vec<(VoxelPosition, VoxelPosition, VoxelPosition)>, u32, u32) {
    let mut visited = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    let mut unknown = 0_u32;
    let mut ambiguous = 0_u32;
    for record in records {
        if visited.contains(&record.source) {
            continue;
        }
        let distances = grid_distances(record.source, connections);
        visited.extend(distances.keys().copied());
        let network: Vec<_> = records
            .iter()
            .copied()
            .filter(|record| distances.contains_key(&record.source))
            .collect();
        let count = u32::try_from(network.len()).unwrap_or(u32::MAX);
        match resolve(&distances) {
            Ok(anchors) if anchors.len() == 1 => {
                // Manual and automatic resolution follow exactly the same rule.
                candidates.extend(cleanup_candidates(&network, connections, &anchors).0);
            },
            Ok(anchors) if anchors.len() > 1 => ambiguous = ambiguous.saturating_add(count),
            Err(_) => unknown = unknown.saturating_add(count),
            _ => {},
        }
    }
    (candidates, unknown, ambiguous)
}

fn clear_cleanup_request() {
    if let Ok(mut pending) = CLEANUP_REQUESTED.lock() {
        pending.clear();
    }
}

fn cancel_editor_actions() {
    clear_cleanup_request();
    grid_rewire::cancel_preview();
}

fn request_cleanup() {
    let editor = EDITOR_POINTER.load(Ordering::Acquire);
    if let Some(context) = editor_actions::Context::read(editor) {
        if let Ok(mut pending) = CLEANUP_REQUESTED.lock() {
            pending.queue(context, ());
        }
    }
}

// Invoked only from the verified native frame/input thread, even when History
// is disabled. Each command gets its own history entry, not the next mouse edit.
fn tick_editor_actions(editor: *mut u8) {
    let electrical = update_electrical_tab_state(editor);
    if !electrical || connection_history::halted() {
        cancel_editor_actions();
        return;
    }
    unsafe {
        grid_rewire::tick(editor, electrical);
    }
    let context = editor_actions::Context::read(editor.addr());
    let request = CLEANUP_REQUESTED
        .lock()
        .ok()
        .map(|mut pending| pending.take(context.as_ref(), std::time::Instant::now()));
    match request {
        Some(Ok(Some(()))) => {
            if !unsafe { prepare_history_action(editor) } {
                set_smart_source_status(Some(SmartSourceStatus::GridRewire(
                    grid_rewire::Status::Refused(grid_rewire::Failure::Busy),
                )));
                return;
            }
            let capture = connection_history::begin(editor);
            if connection_history::available() && capture.is_none() {
                set_smart_source_status(Some(SmartSourceStatus::GridRewire(
                    grid_rewire::Status::Refused(grid_rewire::Failure::HistoryUnavailable),
                )));
                return;
            }
            unsafe {
                cleanup_redundant_connections(editor);
            }
            connection_history::finish(capture);
        },
        Some(Err(())) => set_smart_source_status(Some(SmartSourceStatus::GridRewire(
            grid_rewire::Status::Refused(grid_rewire::Failure::Changed),
        ))),
        _ => {},
    }
}

fn wire_drag_blocks_history(
    mode: u8,
    dragging: bool,
    native_source: usize,
    idle_pinned_match: bool,
) -> bool {
    dragging || (native_source != 0 && !(mode == MODE_LOCKED && idle_pinned_match))
}

unsafe fn prepare_history_action(editor: *mut u8) -> bool {
    let native_source = read_pointer(editor, DRAG_SOURCE_NODE_OFFSET);
    let pinned = PINNED_SOURCE.lock().ok().and_then(|pinned| *pinned);
    let idle_pinned_match = pinned.is_some_and(|pinned| {
        native_source == pinned.node
            && pinned_source_matches_editor(editor, pinned)
            && read_selection_data(editor, DRAG_SOURCE_DATA_OFFSET) == pinned.data
    });
    if wire_drag_blocks_history(
        MODE.load(Ordering::Acquire),
        DRAG_ACTIVE.load(Ordering::Acquire),
        native_source,
        idle_pinned_match,
    ) {
        return false;
    }
    // Retain the pinned source and active slot, only drop the native idle
    // selection so Undo/Redo cannot leave a stale half-connection behind.
    if native_source != 0 {
        write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, 0);
    }
    clear_smart_drag_source();
    true
}

fn choose_network_anchor(
    anchors: &[ResolvedAnchor],
    distances: &HashMap<VoxelPosition, u32>,
) -> Result<Option<ResolvedAnchor>, u32> {
    // Automatic candidates are already ranked by type. Never resolve a tie by
    // distance: both ends of a drag must identify the same grid consistently.
    if anchors.iter().any(|anchor| anchor.automatic.is_some()) && anchors.len() > 1 {
        return Err(u32::try_from(anchors.len()).unwrap_or(u32::MAX));
    }
    let mut nearest_distance = u32::MAX;
    let mut nearest = None;
    let mut nearest_count = 0_u32;
    for &anchor in anchors {
        let Some(&distance) = distances.get(&anchor.source.data.voxel_position) else {
            continue;
        };
        match distance.cmp(&nearest_distance) {
            Comparison::Less => {
                nearest_distance = distance;
                nearest = Some(anchor);
                nearest_count = 1;
            },
            Comparison::Equal => {
                nearest_count = nearest_count.saturating_add(1);
            },
            Comparison::Greater => {},
        }
    }

    if nearest_count > 1 {
        Err(nearest_count)
    } else {
        Ok(nearest)
    }
}

fn remove_grid_anchor(anchor: PinnedSource) {
    if let Ok(mut anchors) = GRID_ANCHORS.lock() {
        anchors.retain(|candidate| {
            !same_electrical_location(
                candidate.vehicle,
                candidate.data.voxel_position,
                anchor.vehicle,
                anchor.data.voxel_position,
            )
        });
    }
}

unsafe fn capture_grid_anchor(editor: *mut u8) -> bool {
    let node = read_pointer(editor, DRAG_SOURCE_NODE_OFFSET);
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    if node == 0
        || vehicle == 0
        || read_i32(node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        return false;
    }

    let data = read_selection_data(editor, DRAG_SOURCE_DATA_OFFSET);
    let Some(lookup) = COMPONENT_LOOKUP.get().copied() else {
        return false;
    };
    let component = lookup(vehicle as *mut u8, &data.voxel_position).addr();
    if component == 0 {
        return false;
    }

    let Ok(mut anchors) = GRID_ANCHORS.lock() else {
        return false;
    };
    if let Some(existing) = anchors.iter_mut().find(|anchor| {
        anchor.vehicle == vehicle && anchor.data.voxel_position == data.voxel_position
    }) {
        *existing = PinnedSource { node, vehicle, component, data };
    } else if anchors.len() < MAX_GRID_ANCHORS {
        anchors.push(PinnedSource { node, vehicle, component, data });
    } else {
        drop(anchors);
        dev_log!("anchor.add rejected reason=limit");
        set_smart_source_status(Some(SmartSourceStatus::AnchorLimitReached));
        return false;
    }
    #[cfg(feature = "electrical-dev-log")]
    let anchor_count = anchors.len();
    drop(anchors);

    dev_log!(
        "anchor.add position=({},{},{}) node=0x{:x} component=0x{:x} vehicle=0x{:x} total={}",
        data.voxel_position.x,
        data.voxel_position.y,
        data.voxel_position.z,
        node,
        component,
        vehicle,
        anchor_count
    );

    set_smart_source_status(Some(SmartSourceStatus::AnchorAdded {
        position: data.voxel_position,
    }));
    true
}

unsafe fn grid_anchor_for_selection(
    editor: *mut u8,
    node_offset: usize,
    data_offset: usize,
) -> Option<(NodeSelectionData, ResolvedAnchor)> {
    let clicked_node = read_pointer(editor, node_offset);
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    if clicked_node == 0
        || vehicle == 0
        || read_i32(clicked_node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        dev_log!(
            "anchor.resolve skipped node=0x{:x} vehicle=0x{:x} reason=invalid_selection",
            clicked_node,
            vehicle
        );
        return None;
    }

    let clicked_data = read_selection_data(editor, data_offset);
    let Some(connections) = electrical_connections(vehicle as *const u8) else {
        dev_log!("anchor.resolve reason=invalid_connection_ring");
        set_smart_source_status(Some(SmartSourceStatus::InvalidConnectionData));
        return None;
    };
    let distances = grid_distances(clicked_data.voxel_position, &connections);
    let candidates = match resolve_network_anchors(vehicle, &distances) {
        Ok(candidates) => candidates,
        Err(error) => {
            dev_log!("anchor.resolve failed error={error:?}");
            set_smart_source_status(Some(SmartSourceStatus::DiscoveryFailed {
                error,
                blocked: false,
            }));
            return None;
        },
    };
    let anchor = match choose_network_anchor(&candidates, &distances) {
        Ok(Some(anchor)) => anchor,
        Ok(None) => {
            dev_log!(
                "anchor.resolve position=({},{},{}) result=none connection_count={}",
                clicked_data.voxel_position.x,
                clicked_data.voxel_position.y,
                clicked_data.voxel_position.z,
                connections.len()
            );
            set_smart_source_status(Some(SmartSourceStatus::NoAnchor {
                clicked: clicked_data.voxel_position,
            }));
            return None;
        },
        Err(count) => {
            dev_log!(
                "anchor.resolve position=({},{},{}) result=ambiguous nearest_count={}",
                clicked_data.voxel_position.x,
                clicked_data.voxel_position.y,
                clicked_data.voxel_position.z,
                count
            );
            set_smart_source_status(Some(SmartSourceStatus::MultipleAnchors {
                clicked: clicked_data.voxel_position,
                count,
            }));
            return None;
        },
    };

    dev_log!(
        "anchor.resolve position=({},{},{}) result=({},{},{}) automatic={:?}",
        clicked_data.voxel_position.x,
        clicked_data.voxel_position.y,
        clicked_data.voxel_position.z,
        anchor.source.data.voxel_position.x,
        anchor.source.data.voxel_position.y,
        anchor.source.data.voxel_position.z,
        anchor.automatic
    );

    Some((clicked_data, anchor))
}

unsafe fn resolve_network_anchors(
    vehicle: usize,
    distances: &HashMap<VoxelPosition, u32>,
) -> Result<Vec<ResolvedAnchor>, auto_anchor::ScanError> {
    use auto_anchor::ScanError;
    let candidates: Vec<PinnedSource> = GRID_ANCHORS
        .lock()
        .map_err(|_| ScanError::UnreadableData)?
        .iter()
        .copied()
        .filter(|anchor| {
            anchor.vehicle == vehicle && distances.contains_key(&anchor.data.voxel_position)
        })
        .collect();
    let lookup = COMPONENT_LOOKUP
        .get()
        .copied()
        .ok_or(ScanError::UnsupportedLayout)?;
    let mut valid = Vec::with_capacity(candidates.len());
    for anchor in candidates {
        let current_component = lookup(vehicle as *mut u8, &anchor.data.voxel_position).addr();
        if current_component == 0 || current_component != anchor.component {
            remove_grid_anchor(anchor);
            return Err(ScanError::ChangedComponent);
        }
        valid.push(ResolvedAnchor { source: anchor, automatic: None });
    }
    // An explicit choice always wins. Automatic candidates never turn a
    // manually anchored grid into an ambiguous or mixed grid.
    prefer_manual_anchors(valid, || {
        discover_automatic_anchors(vehicle, distances, lookup)
    })
}

fn prefer_manual_anchors(
    manual: Vec<ResolvedAnchor>,
    automatic: impl FnOnce() -> Result<Vec<ResolvedAnchor>, auto_anchor::ScanError>,
) -> Result<Vec<ResolvedAnchor>, auto_anchor::ScanError> {
    if manual.is_empty() {
        automatic()
    } else {
        Ok(manual)
    }
}

fn discover_automatic_anchors(
    vehicle: usize,
    distances: &HashMap<VoxelPosition, u32>,
    lookup: ComponentLookupFn,
) -> Result<Vec<ResolvedAnchor>, auto_anchor::ScanError> {
    use auto_anchor::ScanError;
    let options = *AUTO_ANCHOR_OPTIONS
        .lock()
        .map_err(|_| ScanError::UnreadableData)?;
    if !options.should_scan() {
        return Ok(Vec::new());
    }
    let layout = AUTO_ANCHOR_LAYOUT
        .lock()
        .map_err(|_| ScanError::UnreadableData)?
        .ok_or(ScanError::UnsupportedLayout)?;
    auto_anchor::scan_network(layout, vehicle, distances, options, |position| {
        lookup(vehicle as *mut u8, &position).addr()
    })
    .map(|candidates| {
        candidates
            .into_iter()
            .map(|candidate| ResolvedAnchor {
                source: candidate.source,
                automatic: Some(candidate.kind),
            })
            .collect()
    })
}

unsafe fn grid_anchors_for_network(
    vehicle: usize,
    position: VoxelPosition,
) -> Result<Vec<PinnedSource>, auto_anchor::ScanError> {
    let connections = electrical_connections(vehicle as *const u8)
        .ok_or(auto_anchor::ScanError::UnreadableData)?;
    resolve_network_anchors(vehicle, &grid_distances(position, &connections))
        .map(|anchors| anchors.into_iter().map(|anchor| anchor.source).collect())
}

unsafe fn current_drag_endpoint(editor: *mut u8) -> Option<DragEndpoint> {
    let node = read_pointer(editor, DRAG_SOURCE_NODE_OFFSET);
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    if node == 0
        || vehicle == 0
        || read_i32(node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        return None;
    }
    Some(DragEndpoint {
        node,
        vehicle,
        data: read_selection_data(editor, DRAG_SOURCE_DATA_OFFSET),
    })
}

unsafe fn restore_direct_connection_for_removal(editor: *mut u8) -> bool {
    let original = SMART_ORIGINAL_SOURCE.lock().ok().and_then(|source| *source);
    let Some(original) = original else {
        return false;
    };

    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    let target_node = read_pointer(editor, HOVER_TARGET_NODE_OFFSET);
    if vehicle == 0
        || vehicle != original.vehicle
        || target_node == 0
        || read_i32(target_node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        return false;
    }
    let target_data = read_selection_data(editor, HOVER_TARGET_DATA_OFFSET);
    if same_electrical_location(
        original.vehicle,
        original.data.voxel_position,
        vehicle,
        target_data.voxel_position,
    ) {
        return false;
    }

    let Some(connections) = electrical_connections(vehicle as *const u8) else {
        return false;
    };
    if !direct_connection_exists(
        &connections,
        original.data.voxel_position,
        target_data.voxel_position,
    ) {
        return false;
    }

    write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, original.node);
    write_selection_data(editor, DRAG_SOURCE_DATA_OFFSET, original.data);
    SMART_DRAG_REDIRECTED.store(false, Ordering::Release);
    set_smart_source_status(Some(SmartSourceStatus::DirectRemoval {
        first: original.data.voxel_position,
        second: target_data.voxel_position,
    }));
    dev_log!(
        "connection.intent=remove_direct first=({},{},{}) second=({},{},{}) action=restore_original_endpoints",
        original.data.voxel_position.x,
        original.data.voxel_position.y,
        original.data.voxel_position.z,
        target_data.voxel_position.x,
        target_data.voxel_position.y,
        target_data.voxel_position.z
    );
    true
}

unsafe fn prevent_existing_anchor_link_toggle(editor: *mut u8) -> bool {
    if !SMART_DRAG_REDIRECTED.load(Ordering::Acquire) {
        return false;
    }
    let Some(anchor) = current_drag_endpoint(editor) else {
        return false;
    };

    let target_node = read_pointer(editor, HOVER_TARGET_NODE_OFFSET);
    if target_node == 0
        || read_i32(target_node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        return false;
    }
    let target_data = read_selection_data(editor, HOVER_TARGET_DATA_OFFSET);
    if same_electrical_location(
        anchor.vehicle,
        anchor.data.voxel_position,
        anchor.vehicle,
        target_data.voxel_position,
    ) {
        return false;
    }

    let Some(connections) = electrical_connections(anchor.vehicle as *const u8) else {
        return false;
    };
    if !direct_connection_exists(
        &connections,
        anchor.data.voxel_position,
        target_data.voxel_position,
    ) {
        return false;
    }

    if !present_blocked_connection_as_self(editor) {
        return false;
    }
    set_smart_source_status(Some(SmartSourceStatus::AlreadyDirectlyAnchored {
        target: target_data.voxel_position,
        anchor: anchor.data.voxel_position,
    }));
    dev_log!(
        "smart.noop reason=target_already_directly_anchored target=({},{},{}) anchor=({},{},{})",
        target_data.voxel_position.x,
        target_data.voxel_position.y,
        target_data.voxel_position.z,
        anchor.data.voxel_position.x,
        anchor.data.voxel_position.y,
        anchor.data.voxel_position.z
    );
    true
}

unsafe fn present_blocked_connection_as_self(editor: *mut u8) -> bool {
    let source_node = read_pointer(editor, DRAG_SOURCE_NODE_OFFSET);
    if source_node == 0 {
        dev_log!("cross.cancel result=failed reason=no_presented_source");
        return false;
    }
    let source_data = read_selection_data(editor, DRAG_SOURCE_DATA_OFFSET);
    write_pointer(editor, HOVER_TARGET_NODE_OFFSET, source_node);
    write_selection_data(editor, HOVER_TARGET_DATA_OFFSET, source_data);
    dev_log!(
        "cross.cancel method=self_connection position=({},{},{})",
        source_data.voxel_position.x,
        source_data.voxel_position.y,
        source_data.voxel_position.z
    );
    true
}

#[cfg(feature = "electrical-dev-log")]
unsafe fn log_cross_graph(vehicle: usize) {
    match electrical_connections(vehicle as *const u8) {
        Some(connections) => dev_log!(
            "cross.graph connection_count={} edges=[{}]",
            connections.len(),
            connection_edges(&connections)
        ),
        None => dev_log!("cross.graph result=invalid_connection_ring"),
    }
}

#[cfg(not(feature = "electrical-dev-log"))]
unsafe fn log_cross_graph(_vehicle: usize) {}

unsafe fn reject_mixed_grid(editor: *mut u8, position: VoxelPosition, anchor_count: usize) -> bool {
    dev_log!(
        "cross.block reason=mixed_grid position=({},{},{}) anchor_count={}",
        position.x,
        position.y,
        position.z,
        anchor_count
    );
    if !present_blocked_connection_as_self(editor) {
        return false;
    }
    set_smart_source_status(Some(SmartSourceStatus::MixedGridBlocked {
        position,
        anchor_count: u32::try_from(anchor_count).unwrap_or(u32::MAX),
    }));
    true
}

unsafe fn block_cross_grid_connection(editor: *mut u8) -> bool {
    let source = SMART_ORIGINAL_SOURCE
        .lock()
        .ok()
        .and_then(|source| *source)
        .or_else(|| current_drag_endpoint(editor));
    let Some(source) = source else {
        return false;
    };

    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    let target_node = read_pointer(editor, HOVER_TARGET_NODE_OFFSET);
    if vehicle == 0
        || vehicle != source.vehicle
        || target_node == 0
        || read_i32(target_node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        return false;
    }
    let target_data = read_selection_data(editor, HOVER_TARGET_DATA_OFFSET);
    if same_electrical_location(
        source.vehicle,
        source.data.voxel_position,
        vehicle,
        target_data.voxel_position,
    ) {
        dev_log!("cross.allow reason=same_electrical_location");
        return false;
    }

    log_cross_graph(vehicle);

    let networks =
        grid_anchors_for_network(vehicle, source.data.voxel_position).and_then(|source| {
            grid_anchors_for_network(vehicle, target_data.voxel_position)
                .map(|target| (source, target))
        });
    let (source_anchors, target_anchors) = match networks {
        Ok(networks) => networks,
        Err(error) => {
            dev_log!("cross.block reason=discovery_failed error={error:?}");
            let blocked = present_blocked_connection_as_self(editor);
            set_smart_source_status(Some(SmartSourceStatus::DiscoveryFailed { error, blocked }));
            return blocked;
        },
    };

    dev_log!(
        "cross.check source=({},{},{}) source_anchors=[{}] target=({},{},{}) target_anchors=[{}]",
        source.data.voxel_position.x,
        source.data.voxel_position.y,
        source.data.voxel_position.z,
        anchor_positions(&source_anchors),
        target_data.voxel_position.x,
        target_data.voxel_position.y,
        target_data.voxel_position.z,
        anchor_positions(&target_anchors)
    );

    let mixed_grid = if source_anchors.len() > 1 {
        Some((source.data.voxel_position, source_anchors.len()))
    } else if target_anchors.len() > 1 {
        Some((target_data.voxel_position, target_anchors.len()))
    } else {
        None
    };
    if let Some((position, anchor_count)) = mixed_grid {
        return reject_mixed_grid(editor, position, anchor_count);
    }

    let (Some(source_anchor), Some(target_anchor)) =
        (source_anchors.first(), target_anchors.first())
    else {
        dev_log!("cross.allow reason=one_or_both_sides_unanchored");
        return false;
    };
    if same_electrical_location(
        source_anchor.vehicle,
        source_anchor.data.voxel_position,
        target_anchor.vehicle,
        target_anchor.data.voxel_position,
    ) {
        dev_log!(
            "cross.allow reason=same_anchor anchor=({},{},{})",
            source_anchor.data.voxel_position.x,
            source_anchor.data.voxel_position.y,
            source_anchor.data.voxel_position.z
        );
        return false;
    }

    // Present source -> itself to Stormworks. Its normal validation rejects
    // this without directly editing existing connection records.
    if !present_blocked_connection_as_self(editor) {
        return false;
    }
    dev_log!(
        "cross.block reason=different_anchors source_anchor=({},{},{}) target_anchor=({},{},{})",
        source_anchor.data.voxel_position.x,
        source_anchor.data.voxel_position.y,
        source_anchor.data.voxel_position.z,
        target_anchor.data.voxel_position.x,
        target_anchor.data.voxel_position.y,
        target_anchor.data.voxel_position.z
    );
    set_smart_source_status(Some(SmartSourceStatus::CrossGridBlocked {
        source_anchor: source_anchor.data.voxel_position,
        target_anchor: target_anchor.data.voxel_position,
    }));
    true
}

unsafe fn apply_smart_source(editor: *mut u8) -> bool {
    set_smart_source_status(None);

    let Some((clicked_data, resolved)) =
        grid_anchor_for_selection(editor, DRAG_SOURCE_NODE_OFFSET, DRAG_SOURCE_DATA_OFFSET)
    else {
        return false;
    };
    let anchor = resolved.source;

    write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, anchor.node);
    write_selection_data(editor, DRAG_SOURCE_DATA_OFFSET, anchor.data);

    dev_log!(
        "smart.redirect direction=start clicked=({},{},{}) anchor=({},{},{})",
        clicked_data.voxel_position.x,
        clicked_data.voxel_position.y,
        clicked_data.voxel_position.z,
        anchor.data.voxel_position.x,
        anchor.data.voxel_position.y,
        anchor.data.voxel_position.z
    );

    set_smart_source_status(Some(SmartSourceStatus::Redirected {
        clicked: clicked_data.voxel_position,
        inherited: anchor.data.voxel_position,
        automatic: resolved.automatic,
    }));
    true
}

unsafe fn apply_reverse_smart_source(editor: *mut u8) -> bool {
    let outside_node = read_pointer(editor, DRAG_SOURCE_NODE_OFFSET);
    if outside_node == 0
        || read_i32(outside_node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        return false;
    }
    let outside_data = read_selection_data(editor, DRAG_SOURCE_DATA_OFFSET);
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    // A failed/ambiguous source is not an unanchored outside node. In
    // particular, turning off cross-grid protection must not make a tie pick
    // the target's anchor merely because the drag went the other direction.
    if vehicle == 0
        || !grid_anchors_for_network(vehicle, outside_data.voxel_position)
            .is_ok_and(|anchors| anchors.is_empty())
    {
        return false;
    }

    let Some((_target_data, resolved)) =
        grid_anchor_for_selection(editor, HOVER_TARGET_NODE_OFFSET, HOVER_TARGET_DATA_OFFSET)
    else {
        return false;
    };
    let anchor = resolved.source;

    // The user began at an unanchored outside node and finished on an anchored
    // network. Present the equivalent Anchor -> outside-node connection to the
    // game's original validation and connection-creation code.
    write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, anchor.node);
    write_selection_data(editor, DRAG_SOURCE_DATA_OFFSET, anchor.data);
    write_pointer(editor, HOVER_TARGET_NODE_OFFSET, outside_node);
    write_selection_data(editor, HOVER_TARGET_DATA_OFFSET, outside_data);

    dev_log!(
        "smart.redirect direction=finish outside=({},{},{}) anchor=({},{},{})",
        outside_data.voxel_position.x,
        outside_data.voxel_position.y,
        outside_data.voxel_position.z,
        anchor.data.voxel_position.x,
        anchor.data.voxel_position.y,
        anchor.data.voxel_position.z
    );

    set_smart_source_status(Some(SmartSourceStatus::ReverseRedirected {
        outside: outside_data.voxel_position,
        inherited: anchor.data.voxel_position,
        automatic: resolved.automatic,
    }));
    true
}

unsafe fn capture_source(editor: *mut u8) -> bool {
    let node = read_pointer(editor, DRAG_SOURCE_NODE_OFFSET);
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    if node == 0
        || vehicle == 0
        || read_i32(node as *const u8, NODE_LOGIC_TYPE_OFFSET) != ELECTRIC_LOGIC_TYPE
    {
        return false;
    }

    let data = read_selection_data(editor, DRAG_SOURCE_DATA_OFFSET);
    let Some(lookup) = COMPONENT_LOOKUP.get().copied() else {
        return false;
    };
    let component = lookup(vehicle as *mut u8, &data.voxel_position).addr();
    if component == 0 {
        return false;
    }

    let captured = PinnedSource { node, vehicle, component, data };
    if let Ok(mut pinned) = PINNED_SOURCE.lock() {
        *pinned = Some(captured);
    } else {
        return false;
    }

    let preset_index = PENDING_SOURCE_PRESET.swap(NO_SOURCE_PRESET, Ordering::AcqRel);
    if let Ok(mut presets) = SOURCE_PRESETS.lock() {
        if let Some(preset) = presets.get_mut(usize::from(preset_index)) {
            preset.source = Some(captured);
            ACTIVE_SOURCE_PRESET.store(preset_index, Ordering::Release);
            dev_log!(
                "source_preset.saved index={} position=({},{},{})",
                preset_index,
                data.voxel_position.x,
                data.voxel_position.y,
                data.voxel_position.z
            );
        } else {
            ACTIVE_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
        }
    } else {
        ACTIVE_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    }

    MODE.store(MODE_LOCKED, Ordering::Release);
    SOURCE_INVALID.store(false, Ordering::Release);
    true
}

unsafe fn pinned_source_matches_editor(editor: *const u8, pinned: PinnedSource) -> bool {
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    if vehicle == 0 || vehicle != pinned.vehicle {
        return false;
    }
    let Some(lookup) = COMPONENT_LOOKUP.get().copied() else {
        return false;
    };
    let component = lookup(vehicle as *mut u8, &pinned.data.voxel_position).addr();
    component != 0 && component == pinned.component
}

fn activate_source_preset(index: usize) {
    let Some(preset_id) = source_preset_id(index) else {
        return;
    };
    let preset = SOURCE_PRESETS
        .lock()
        .ok()
        .and_then(|presets| presets.get(index).and_then(|preset| preset.source));
    let Some(preset) = preset else {
        return;
    };
    let editor = EDITOR_POINTER.load(Ordering::Acquire) as *const u8;
    let valid = !editor.is_null() && unsafe { pinned_source_matches_editor(editor, preset) };
    if !valid {
        if let Ok(mut presets) = SOURCE_PRESETS.lock() {
            if let Some(preset) = presets.get_mut(index) {
                preset.source = None;
            }
        }
        dev_log!("source_preset.invalid index={index}");
        invalidate_source();
        return;
    }

    if let Ok(mut pinned) = PINNED_SOURCE.lock() {
        *pinned = Some(preset);
    } else {
        return;
    }
    PENDING_SOURCE_PRESET.store(NO_SOURCE_PRESET, Ordering::Release);
    ACTIVE_SOURCE_PRESET.store(preset_id, Ordering::Release);
    DRAG_ACTIVE.store(false, Ordering::Release);
    SOURCE_INVALID.store(false, Ordering::Release);
    MODE.store(MODE_LOCKED, Ordering::Release);
    dev_log!("source_preset.activated index={index}");
}

fn clear_source_preset(index: usize) {
    let Some(preset_id) = source_preset_id(index) else {
        return;
    };
    if let Ok(mut presets) = SOURCE_PRESETS.lock() {
        let Some(preset) = presets.get_mut(index) else {
            return;
        };
        preset.source = None;
    }
    let pending = PENDING_SOURCE_PRESET.load(Ordering::Acquire) == preset_id;
    let active = ACTIVE_SOURCE_PRESET.load(Ordering::Acquire) == preset_id;
    if pending || active {
        deactivate();
    }
    dev_log!("source_preset.cleared index={index}");
}

fn remove_source_preset(index: usize) {
    let Some(preset_id) = source_preset_id(index) else {
        return;
    };
    let pending = PENDING_SOURCE_PRESET.load(Ordering::Acquire);
    let active = ACTIVE_SOURCE_PRESET.load(Ordering::Acquire);
    if pending == preset_id || active == preset_id {
        deactivate();
    }
    if let Ok(mut presets) = SOURCE_PRESETS.lock() {
        if index >= presets.len() {
            return;
        }
        presets.remove(index);
    }
    if pending != NO_SOURCE_PRESET && pending > preset_id {
        PENDING_SOURCE_PRESET.store(pending - 1, Ordering::Release);
    }
    if active != NO_SOURCE_PRESET && active > preset_id {
        ACTIVE_SOURCE_PRESET.store(active - 1, Ordering::Release);
    }
    dev_log!("source_preset.removed index={index}");
}

unsafe fn apply_pinned_source(editor: *mut u8) -> bool {
    let pinned = PINNED_SOURCE.lock().ok().and_then(|pinned| *pinned);
    let Some(pinned) = pinned else {
        return false;
    };
    if !pinned_source_matches_editor(editor, pinned) {
        return false;
    }

    write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, pinned.node);
    write_selection_data(editor, DRAG_SOURCE_DATA_OFFSET, pinned.data);
    true
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
extern "fastcall" fn editor_logic_update_hook(
    editor: *mut u8,
    argument_1: usize,
    argument_2: usize,
    argument_3: usize,
    argument_4: usize,
    argument_5: usize,
    input_state_1: i32,
    input_state_2: i32,
) {
    let filter_pick_armed = logic_node_filter::note_logic_input(editor);
    connection_history::note_logic_input(editor);
    let history_halted = connection_history::halted();
    let source_lock_enabled =
        ENABLED.load(Ordering::Acquire) && !history_halted && !filter_pick_armed;
    let smart_source_enabled =
        SMART_SOURCE_ENABLED.load(Ordering::Acquire) && !history_halted && !filter_pick_armed;
    let prevent_cross_grid =
        PREVENT_CROSS_GRID.load(Ordering::Acquire) && !history_halted && !filter_pick_armed;
    let editor_address = if editor.is_null() { 0 } else { editor.addr() };
    let previous_editor = EDITOR_POINTER.swap(editor_address, Ordering::AcqRel);
    if previous_editor != editor_address {
        LOGIC_TAB_PANEL_POINTER.store(0, Ordering::Release);
        grid_rewire::reset();
        connection_history::reset();
    }
    let electrical_tab_active = update_electrical_tab_state(editor);
    if AUTO_OPTIONS_CHANGED.swap(false, Ordering::AcqRel)
        && !editor.is_null()
        && MODE.load(Ordering::Acquire) == MODE_OFF
    {
        // Apply UI changes on the editor thread, never write game memory
        // from the settings renderer. Cancel a source selected under old rules.
        unsafe { write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, 0) };
        clear_smart_drag_source();
        set_smart_source_status(None);
        grid_rewire::cancel_preview();
    }
    let history_capture = connection_history::begin(editor);
    let locked_drag = source_lock_enabled
        && MODE.load(Ordering::Acquire) == MODE_LOCKED
        && DRAG_ACTIVE.load(Ordering::Acquire);

    if locked_drag && !editor.is_null() {
        let valid = electrical_tab_active && unsafe { apply_pinned_source(editor) };
        if !valid {
            invalidate_source();
        }
    }

    let direct_connection_removal = (smart_source_enabled || prevent_cross_grid)
        && electrical_tab_active
        && MODE.load(Ordering::Acquire) == MODE_OFF
        && input_state_2 == 0
        && unsafe { restore_direct_connection_for_removal(editor) };

    let existing_anchor_link_preserved = !direct_connection_removal
        && smart_source_enabled
        && electrical_tab_active
        && MODE.load(Ordering::Acquire) == MODE_OFF
        && input_state_2 == 0
        && unsafe { prevent_existing_anchor_link_toggle(editor) };

    let cross_grid_blocked = !direct_connection_removal
        && !existing_anchor_link_preserved
        && prevent_cross_grid
        && electrical_tab_active
        && MODE.load(Ordering::Acquire) == MODE_OFF
        && input_state_2 == 0
        && unsafe { block_cross_grid_connection(editor) };

    if smart_source_enabled
        && electrical_tab_active
        && !direct_connection_removal
        && !existing_anchor_link_preserved
        && !cross_grid_blocked
        && MODE.load(Ordering::Acquire) == MODE_OFF
        && input_state_2 == 0
        && !SMART_DRAG_REDIRECTED.load(Ordering::Acquire)
    {
        unsafe {
            apply_reverse_smart_source(editor);
        }
    }

    if let Some(original) = EDITOR_LOGIC_UPDATE_ORIGINAL.get().copied() {
        original(
            editor,
            argument_1,
            argument_2,
            argument_3,
            argument_4,
            argument_5,
            input_state_1,
            input_state_2,
        );
    }

    connection_history::finish(history_capture);
    if filter_pick_armed && input_state_2 == 1 {
        // Picking a filter sample is not the start of a real wire. The native
        // handler has already resolved the exact node and component for us.
        if !editor.is_null() {
            unsafe {
                logic_node_filter::capture_pick(editor);
                write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, 0);
            }
        }
        DRAG_ACTIVE.store(false, Ordering::Release);
        clear_smart_drag_source();
        return;
    }
    if input_state_2 == 0 {
        clear_smart_drag_source();
    }

    if electrical_tab_active
        && MODE.load(Ordering::Acquire) == MODE_REWIRE_ARMED
        && input_state_2 == 1
    {
        unsafe {
            grid_rewire::select(editor);
            write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, 0);
        }
        MODE.store(MODE_OFF, Ordering::Release);
        clear_smart_drag_source();
        return;
    }

    if (!source_lock_enabled && !smart_source_enabled && !prevent_cross_grid) || editor.is_null() {
        return;
    }

    if !electrical_tab_active {
        if MODE.load(Ordering::Acquire) != MODE_OFF {
            deactivate();
        }
        set_smart_source_status(None);
        return;
    }

    if (smart_source_enabled || prevent_cross_grid)
        && MODE.load(Ordering::Acquire) == MODE_ANCHOR_ARMED
        && input_state_2 == 1
    {
        if unsafe { capture_grid_anchor(editor) } {
            // Selecting an anchor must not create a real wire in the editor.
            unsafe { write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, 0) };
        }
        MODE.store(MODE_OFF, Ordering::Release);
        DRAG_ACTIVE.store(false, Ordering::Release);
        clear_smart_drag_source();
        return;
    }

    if source_lock_enabled {
        match MODE.load(Ordering::Acquire) {
            MODE_ARMED if input_state_2 == 1 => {
                if unsafe { capture_source(editor) } {
                    // Pinning is a selection action, not the beginning of a real wire.
                    // Clearing the game's temporary source cancels this mouse drag.
                    unsafe { write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, 0) };
                    DRAG_ACTIVE.store(false, Ordering::Release);
                }
            },
            MODE_LOCKED if input_state_2 == 1 => {
                let clicked_node = unsafe { read_pointer(editor, DRAG_SOURCE_NODE_OFFSET) };
                if clicked_node != 0 {
                    if unsafe { apply_pinned_source(editor) } {
                        DRAG_ACTIVE.store(true, Ordering::Release);
                    } else {
                        invalidate_source();
                    }
                }
            },
            MODE_LOCKED if input_state_2 == 0 => {
                DRAG_ACTIVE.store(false, Ordering::Release);
            },
            _ => {},
        }
    } else if source_lock_mode_is_active() {
        deactivate();
    }

    if (smart_source_enabled || prevent_cross_grid)
        && MODE.load(Ordering::Acquire) == MODE_OFF
        && input_state_2 == 1
    {
        set_smart_drag_source(unsafe { current_drag_endpoint(editor) });
        let redirected = smart_source_enabled && unsafe { apply_smart_source(editor) };
        SMART_DRAG_REDIRECTED.store(redirected, Ordering::Release);
    }
}

pub struct SourceLockTweak {
    _editor_logic_update_detour: GenericDetour<EditorLogicUpdateFn>,
}

impl TweakConfig for SourceLockTweak {
    const CONFIG_ID: &'static str = "source_lock_tweak";
}

impl Tweak for SourceLockTweak {
    #[allow(clippy::too_many_lines)]
    fn new(builder: &mut super::TweakBuilder) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        start_dev_log();
        dev_log!(
            "session.start version={} smart_default={} cross_guard_default={} source_lock_default={}",
            env!("CARGO_PKG_VERSION"),
            SMART_SOURCE_DEFAULTS.default,
            PREVENT_CROSS_GRID_DEFAULTS.default,
            ENABLED_DEFAULTS.default
        );
        builder.set_category(Some("Electrical Wiring"));
        grid_rewire::initialize(builder.region.start_address);
        set_auto_anchor_options(auto_anchor::Options::DEFAULT);
        let layout = auto_anchor::detect_layout(builder.region.start_address);
        dev_log!("auto_anchors.layout supported={}", layout.is_some());
        if let Ok(mut current) = AUTO_ANCHOR_LAYOUT.lock() {
            *current = layout;
        }
        ENABLED.store(ENABLED_DEFAULTS.default, Ordering::Release);
        SMART_SOURCE_ENABLED.store(SMART_SOURCE_DEFAULTS.default, Ordering::Release);
        PREVENT_CROSS_GRID.store(PREVENT_CROSS_GRID_DEFAULTS.default, Ordering::Release);
        EDITOR_POINTER.store(0, Ordering::Release);
        LOGIC_TAB_PANEL_POINTER.store(0, Ordering::Release);
        LOGIC_TAB_PANEL_VTABLE.store(
            builder.region.start_address + LOGIC_TAB_PANEL_VTABLE_RVA,
            Ordering::Release,
        );
        ELECTRICAL_TAB_ACTIVE.store(false, Ordering::Release);
        clear_cleanup_request();
        deactivate();
        reset_source_presets();
        clear_grid_anchors();
        set_smart_source_status(None);
        SOURCE_INVALID.store(false, Ordering::Release);

        let editor_logic_update_detour = unsafe {
            #[rustfmt::skip]
            let component_lookup_pattern = generate_aob_pattern![
                0x48, 0x89, 0x5c, 0x24, 0x08,
                0x48, 0x89, 0x6c, 0x24, 0x10,
                0x48, 0x89, 0x74, 0x24, 0x18,
                0x57, 0x48, 0x83, 0xec, 0x30,
                0x8b, 0x71, 0x10, 0x48, 0x8b, 0xea,
                0x48, 0x8b, 0xf9, 0x33, 0xdb
            ];
            let component_lookup_address = builder
                .region
                .scan_aob_single(&component_lookup_pattern)
                .context("Error finding vehicle component lookup function")?;
            COMPONENT_LOOKUP
                .set(std::mem::transmute::<usize, ComponentLookupFn>(
                    component_lookup_address,
                ))
                .map_err(|_| {
                    anyhow::anyhow!("Component lookup function was already initialized")
                })?;

            #[rustfmt::skip]
            let ring_remove_pattern = generate_aob_pattern![
                0x48, 0x89, 0x5c, 0x24, 0x08,
                0x57, 0x48, 0x83, 0xec, 0x20,
                0x8b, 0x79, 0x10, 0x48, 0x8b, 0xd9,
                0x8d, 0x47, 0xff, 0x3b, 0xd0,
                0x0f, 0x84, _, _, _, _,
                0x44, 0x8b, 0x41, 0x0c, 0x4c, 0x8b, 0x19
            ];
            let ring_remove_address = builder
                .region
                .scan_aob_single(&ring_remove_pattern)
                .context("Error finding Logic connection removal function")?;
            RING_REMOVE
                .set(std::mem::transmute::<usize, RingRemoveFn>(
                    ring_remove_address,
                ))
                .map_err(|_| {
                    anyhow::anyhow!("Logic connection removal function was already initialized")
                })?;

            #[rustfmt::skip]
            let editor_logic_update_pattern = generate_aob_pattern![
                0x48, 0x8b, 0xc4,
                0x55, 0x53, 0x56, 0x57,
                0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57,
                0x48, 0x8d, 0xa8, 0xb8, 0xfb, 0xff, 0xff,
                0x48, 0x81, 0xec, 0x08, 0x05, 0x00, 0x00,
                0x0f, 0x29, 0x70, 0xa8
            ];
            let editor_logic_update_address = builder
                .region
                .scan_aob_single(&editor_logic_update_pattern)
                .context("Error finding vehicle editor Logic update function")?;
            let detour = GenericDetour::new(
                std::mem::transmute::<usize, EditorLogicUpdateFn>(editor_logic_update_address),
                editor_logic_update_hook,
            )
            .context("Error creating Source Lock editor detour")?;
            EDITOR_LOGIC_UPDATE_ORIGINAL
                .set(std::mem::transmute::<&(), EditorLogicUpdateFn>(
                    detour.trampoline(),
                ))
                .map_err(|_| anyhow::anyhow!("Source Lock editor trampoline was already set"))?;
            detour
                .enable()
                .context("Error enabling Source Lock editor detour")?;
            detour
        };

        builder
            .toggle("Smart Source [F6]", SMART_SOURCE_DEFAULTS)
            .hotkey(Key::F6, refresh_electrical_tab_state)
            .tooltip(
                "Follows existing electrical links to a manual or automatic anchor.\n\
                 Works in either drag direction. Manual Grid Anchors take priority;\n\
                 automatic choices must be unique at the best enabled priority.\n\
                 Open Electrical Wiring > Settings to choose automatic anchor types.\n\
                 F6 toggles Smart Source in the Electrical tab (also with the overlay hidden).\n\
                 Existing wires are not rewritten automatically.",
            )
            .config_key("smart_source_inheritance")
            .on_value_changed(|enabled| {
                dev_log!("setting.smart_source enabled={enabled}");
                SMART_SOURCE_ENABLED.store(enabled, Ordering::Release);
                AUTO_OPTIONS_CHANGED.store(true, Ordering::Release);
                if !enabled {
                    clear_smart_drag_source();
                    if !PREVENT_CROSS_GRID.load(Ordering::Acquire)
                        && MODE.load(Ordering::Acquire) == MODE_ANCHOR_ARMED
                    {
                        deactivate();
                    }
                    set_smart_source_status(None);
                }
            })
            .build()?;

        builder
            .toggle(
                "Prevent Cross-Grid Connections",
                PREVENT_CROSS_GRID_DEFAULTS,
            )
            .tooltip(
                "Safety guard for manual and automatically anchored electrical grids.\n\
                 If both ends already belong to different Grid Anchors, the attempted\n\
                 connection is cancelled. Connecting an unanchored outside node to one\n\
                 anchored grid is still allowed.",
            )
            .config_key("prevent_cross_grid_connections")
            .on_value_changed(|enabled| {
                dev_log!("setting.prevent_cross_grid enabled={enabled}");
                PREVENT_CROSS_GRID.store(enabled, Ordering::Release);
                if !enabled
                    && !SMART_SOURCE_ENABLED.load(Ordering::Acquire)
                    && MODE.load(Ordering::Acquire) == MODE_ANCHOR_ARMED
                {
                    deactivate();
                }
            })
            .build()?;

        builder
            .toggle("Source Lock Hotkey [F8]", ENABLED_DEFAULTS)
            .tooltip(
                "Pins one electrical source so later wire drags use that source.\n\
                 In the vehicle editor's electrical Logic mode, press F8 and click\n\
                 the source node once. Then drag from any electrical node to a target;\n\
                 Source Lock replaces the drag's start with the pinned source.\n\
                 Press F8 again to turn Source Lock off.",
            )
            .config_key("enabled")
            .on_value_changed(|enabled| {
                dev_log!("setting.source_lock enabled={enabled}");
                ENABLED.store(enabled, Ordering::Release);
                if !enabled && source_lock_mode_is_active() {
                    deactivate();
                }
            })
            .build()?;

        Ok(Self {
            _editor_logic_update_detour: editor_logic_update_detour,
        })
    }

    fn uninit(&mut self) -> anyhow::Result<()> {
        dev_log!("tweak.uninit");
        grid_rewire::reset();
        deactivate();
        clear_source_presets();
        clear_grid_anchors();
        set_smart_source_status(None);
        EDITOR_POINTER.store(0, Ordering::Release);
        LOGIC_TAB_PANEL_POINTER.store(0, Ordering::Release);
        LOGIC_TAB_PANEL_VTABLE.store(0, Ordering::Release);
        ELECTRICAL_TAB_ACTIVE.store(false, Ordering::Release);
        clear_cleanup_request();
        stop_dev_log();
        Ok(())
    }

    fn reset_to_default(&mut self) {
        grid_rewire::reset();
        set_auto_anchor_options(auto_anchor::Options::DEFAULT);
        deactivate();
        reset_source_presets();
        clear_grid_anchors();
        set_smart_source_status(None);
    }

    fn reset_to_vanilla(&mut self) {
        grid_rewire::reset();
        set_auto_anchor_options(auto_anchor::Options {
            enabled: false,
            ..auto_anchor::Options::DEFAULT
        });
        deactivate();
        reset_source_presets();
        clear_grid_anchors();
        set_smart_source_status(None);
    }

    fn load_config(&mut self, value: &toml::value::Table) -> anyhow::Result<()> {
        if let Some(options) = value.get("auto_anchors") {
            set_auto_anchor_options(
                options
                    .clone()
                    .try_into()
                    .context("Invalid automatic anchor settings")?,
            );
        }
        Ok(())
    }

    fn save_config(&mut self) -> anyhow::Result<toml::value::Table> {
        let options = *AUTO_ANCHOR_OPTIONS
            .lock()
            .map_err(|_| anyhow::anyhow!("Automatic anchor settings are unavailable"))?;
        let mut table = toml::value::Table::new();
        table.insert("auto_anchors".to_owned(), toml::Value::try_from(options)?);
        Ok(table)
    }

    #[allow(clippy::too_many_lines)]
    fn render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        if !refresh_electrical_tab_state() {
            return Ok(());
        }

        if let Some(_tab_bar) = ui.tab_bar("##electrical_wiring_tools_tabs") {
            if let Some(_smart_wiring_tab) = ui.tab_item("Smart Wiring") {
                let smart_source_enabled = SMART_SOURCE_ENABLED.load(Ordering::Acquire);
                let prevent_cross_grid = PREVENT_CROSS_GRID.load(Ordering::Acquire);
                if smart_source_enabled {
                    let automatic = AUTO_ANCHOR_OPTIONS
                        .lock()
                        .is_ok_and(|options| options.enabled);
                    ui.text(if automatic {
                        "Automatic anchors: ON"
                    } else {
                        "Automatic anchors: OFF (manual only)"
                    });
                }
                if smart_source_enabled || prevent_cross_grid {
                    let anchor_button = if MODE.load(Ordering::Acquire) == MODE_ANCHOR_ARMED {
                        "Cancel Anchor Selection"
                    } else {
                        "Add Grid Anchor [F7]"
                    };
                    if help_button(ui,anchor_button,"F7: select the exact electrical port that should feed this grid. The two terminals of a switch are separate anchors. Click again to cancel selection without making a wire.") {
                        toggle_anchor_selection();
                    }
                    ui.same_line();
                    let clear_label = format!("Clear Manual Anchors ({})", grid_anchor_count());
                    if help_button(ui,&clear_label,"Forget all manually selected anchors. Existing wires are unchanged; automatic anchor discovery remains controlled by Settings.") {
                        clear_grid_anchors();
                        set_smart_source_status(None);
                        if MODE.load(Ordering::Acquire) == MODE_ANCHOR_ARMED {
                            deactivate();
                        }
                    }
                    if help_button(ui,"Remove Redundant Connections","Remove only node-to-node links whose two ends are already directly connected to the grid's unique manual or automatic anchor. Automatic anchors follow Settings. Anchor links, unknown ports, unanchored and ambiguous grids are left untouched. Recorded as one Connection History step when enabled.") {
                        dev_log!("cleanup.requested");
                        request_cleanup();
                    }
                }
                grid_rewire::render(ui);
            }

            if let Some(_source_lock_tab) = ui.tab_item("Source Lock") {
                if ENABLED.load(Ordering::Acquire) {
                    let button_label = match MODE.load(Ordering::Acquire) {
                        MODE_ARMED => "Cancel Source Selection",
                        MODE_LOCKED => "Deactivate Source Lock",
                        _ => "Select Electrical Source",
                    };
                    if help_button(ui,format!("{button_label} [F8]"),"F8: choose one temporary electrical source, then reuse it for repeated wiring (like holding Ctrl). Deactivate to return to normal wiring. Slots below let you keep several sources ready; only one can be active.") {
                        if MODE.load(Ordering::Acquire) == MODE_ANCHOR_ARMED {
                            arm_source_selection();
                        } else {
                            toggle_source_lock_selection();
                        }
                    }
                    ui.separator();
                    ui.text("Source Lock Slots (session only)");

                    let presets = SOURCE_PRESETS
                        .lock()
                        .map_or_else(|_| Vec::new(), |presets| presets.clone());
                    let pending = PENDING_SOURCE_PRESET.load(Ordering::Acquire);
                    let active = ACTIVE_SOURCE_PRESET.load(Ordering::Acquire);
                    let mode = MODE.load(Ordering::Acquire);
                    for (index, preset) in presets.iter().enumerate() {
                        let Some(preset_id) = source_preset_id(index) else {
                            continue;
                        };
                        let position_text = preset.source.map_or_else(
                            || "not set".to_owned(),
                            |source| {
                                let position = source.data.voxel_position;
                                format!("({},{},{})", position.x, position.y, position.z)
                            },
                        );
                        ui.text(format!("{}.", index + 1));
                        ui.same_line();
                        let mut name = preset.name.clone();
                        ui.set_next_item_width(140.0);
                        if ui
                            .input_text(format!("##source_preset_name_{index}"), &mut name)
                            .build()
                        {
                            rename_source_preset(index, &name);
                        }
                        help_tip(ui,"Rename this source slot. Names and source references are session-only; they are not saved into the vehicle XML.");
                        ui.same_line();
                        ui.text(position_text);

                        let setting_this = mode == MODE_ARMED && pending == preset_id;
                        let set_label = if setting_this {
                            format!("Cancel Set##source_preset_set_{index}")
                        } else if preset.source.is_some() {
                            format!("Replace##source_preset_set_{index}")
                        } else {
                            format!("Set##source_preset_set_{index}")
                        };
                        if help_button(ui,&set_label,"Click here, then click the exact electrical source port to store in this slot. Replace changes the saved source; Cancel Set exits without choosing one.") {
                            if setting_this {
                                deactivate();
                            } else {
                                arm_source_preset_selection(index);
                            }
                        }

                        if preset.source.is_some() {
                            ui.same_line();
                            let active_this = mode == MODE_LOCKED && active == preset_id;
                            let use_label = if active_this {
                                format!("Deactivate##source_preset_use_{index}")
                            } else {
                                format!("Use##source_preset_use_{index}")
                            };
                            if help_button(ui,&use_label,"Use this saved source immediately. If already active, deactivate Source Lock but keep the source in this slot. Only one slot can be active.") {
                                if active_this {
                                    deactivate();
                                } else {
                                    activate_source_preset(index);
                                }
                            }
                            ui.same_line();
                            if help_button(ui,format!("Clear##source_preset_clear_{index}"),"Forget this slot's source while keeping its name and slot. Existing wires are unchanged.") {
                                clear_source_preset(index);
                            }
                        }
                        if mode == MODE_LOCKED && active == preset_id {
                            ui.same_line();
                            let color_token =
                                ui.push_style_color(StyleColor::Text, [0.35, 1.0, 0.55, 1.0]);
                            ui.text("ACTIVE");
                            color_token.end();
                        }
                        ui.same_line();
                        if help_button(ui,format!("Remove##source_preset_remove_{index}"),"Remove this slot and its saved source/name. Does not remove the actual component or any wires.") {
                            remove_source_preset(index);
                        }
                    }
                    ui.disabled(presets.len() >= MAX_SOURCE_PRESETS, || {
                        if help_button(ui,"+ Add Slot","Add a named source slot (up to 16). Set its source once, then use it without finding the component again. Slots last until reset, Eject, or their component disappears.") {
                            add_source_preset();
                        }
                    });
                    ui.same_line();
                    ui.text(format!("{}/{} slots", presets.len(), MAX_SOURCE_PRESETS));
                }
            }
            if let Some(_settings_tab) = ui.tab_item("Settings") {
                render_auto_anchor_settings(ui);
            }
        }
        Ok(())
    }

    fn constant_render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        let electrical_tab_active = refresh_electrical_tab_state();
        if ENABLED.load(Ordering::Acquire) && electrical_tab_active {
            if ui.is_key_pressed_no_repeat(Key::F8) {
                toggle_source_lock_selection();
            }
        } else if source_lock_mode_is_active() {
            deactivate();
        }
        if electrical_tab_active
            && (SMART_SOURCE_ENABLED.load(Ordering::Acquire)
                || PREVENT_CROSS_GRID.load(Ordering::Acquire))
            && ui.is_key_pressed_no_repeat(Key::F7)
        {
            toggle_anchor_selection();
        }

        let mode = MODE.load(Ordering::Acquire);
        let source_invalid = SOURCE_INVALID.load(Ordering::Acquire);
        let smart_status = SMART_SOURCE_STATUS.lock().ok().and_then(|status| *status);
        if electrical_tab_active && (mode != MODE_OFF || source_invalid || smart_status.is_some()) {
            let display_size = ui.io().display_size;
            ui.window("##source_lock_status")
                .no_decoration()
                .no_inputs()
                .always_auto_resize(true)
                .save_settings(false)
                .position_pivot([0.0, 1.0])
                .position([12.0, display_size[1] - 12.0], Condition::Always)
                .build(|| {
                    if source_invalid || mode != MODE_OFF {
                        let (text, color) = if source_invalid {
                            (
                                "Source Lock source disappeared [F8 to select again]".to_owned(),
                                [1.0, 0.35, 0.25, 1.0],
                            )
                        } else if mode == MODE_REWIRE_ARMED {
                            grid_rewire::status_text(grid_rewire::Status::Select)
                        } else if mode == MODE_ANCHOR_ARMED {
                            (
                                "Grid Anchors: click the exact electrical source port [F7 cancel]"
                                    .to_owned(),
                                [1.0, 0.8, 0.25, 1.0],
                            )
                        } else if mode == MODE_ARMED {
                            let pending = PENDING_SOURCE_PRESET.load(Ordering::Acquire);
                            let text = source_preset_name(usize::from(pending)).map_or_else(
                                || "Source Lock: click an electrical source [F8 cancel]".to_owned(),
                                |name| {
                                    format!(
                                        "Set {name} source: click an electrical source [F8 cancel]"
                                    )
                                },
                            );
                            (text, [1.0, 0.8, 0.25, 1.0])
                        } else {
                            let position = PINNED_SOURCE
                                .lock()
                                .ok()
                                .and_then(|pinned| pinned.map(|pinned| pinned.data.voxel_position));
                            let active = ACTIVE_SOURCE_PRESET.load(Ordering::Acquire);
                            let active_name = source_preset_name(usize::from(active));
                            let text = position.map_or_else(
                                || "Source Lock: active [F8 off]".to_owned(),
                                |position| {
                                    active_name.map_or_else(
                                        || {
                                            format!(
                                                "Source Lock: ({},{},{}) [F8 off]",
                                                position.x, position.y, position.z
                                            )
                                        },
                                        |name| {
                                            format!(
                                                "Source Lock [{name}]: ({},{},{}) [F8 off]",
                                                position.x, position.y, position.z
                                            )
                                        },
                                    )
                                },
                            );
                            (text, [0.35, 1.0, 0.55, 1.0])
                        };
                        let color_token = ui.push_style_color(StyleColor::Text, color);
                        ui.text(text);
                        color_token.end();
                    }

                    if let Some(status) = smart_status {
                        let (text, color) = smart_source_status_text(status);
                        let color_token = ui.push_style_color(StyleColor::Text, color);
                        ui.text(text);
                        color_token.end();
                    }
                });
        }

        Ok(())
    }

    fn is_visible(&self) -> bool {
        ELECTRICAL_TAB_ACTIVE.load(Ordering::Acquire)
    }
}

impl Drop for SourceLockTweak {
    fn drop(&mut self) {
        grid_rewire::reset();
        deactivate();
        clear_source_presets();
        clear_grid_anchors();
        set_smart_source_status(None);
        EDITOR_POINTER.store(0, Ordering::Release);
        LOGIC_TAB_PANEL_POINTER.store(0, Ordering::Release);
        LOGIC_TAB_PANEL_VTABLE.store(0, Ordering::Release);
        ELECTRICAL_TAB_ACTIVE.store(false, Ordering::Release);
        clear_cleanup_request();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        auto_anchor, choose_network_anchor, direct_connection_exists, grid_distances,
        prefer_manual_anchors, same_electrical_location, unique_direct_anchor_for_edge,
        NodeSelectionData, PinnedSource, ResolvedAnchor, VoxelPosition,
    };

    const SOURCE: VoxelPosition = VoxelPosition { x: 1, y: 2, z: 3 };
    const CLICKED: VoxelPosition = VoxelPosition { x: 4, y: 5, z: 6 };
    const OTHER: VoxelPosition = VoxelPosition { x: 7, y: 8, z: 9 };
    const FAR: VoxelPosition = VoxelPosition { x: 10, y: 11, z: 12 };

    #[test]
    fn idle_source_lock_allows_history_but_real_or_unrelated_drags_do_not() {
        assert!(!super::wire_drag_blocks_history(
            super::MODE_LOCKED,
            false,
            0,
            false
        ));
        assert!(!super::wire_drag_blocks_history(
            super::MODE_LOCKED,
            false,
            42,
            true
        ));
        assert!(super::wire_drag_blocks_history(
            super::MODE_LOCKED,
            true,
            42,
            true
        ));
        assert!(super::wire_drag_blocks_history(
            super::MODE_LOCKED,
            false,
            42,
            false
        ));
        assert!(super::wire_drag_blocks_history(
            super::MODE_OFF,
            false,
            42,
            true
        ));
        assert!(!super::wire_drag_blocks_history(
            super::MODE_ARMED,
            false,
            0,
            false
        ));
    }

    fn cleanup_records(
        connections: &[(VoxelPosition, VoxelPosition)],
    ) -> Vec<super::ElectricalConnectionRecord> {
        connections
            .iter()
            .enumerate()
            .map(
                |(index, &(source, target))| super::ElectricalConnectionRecord {
                    ring_index: u32::try_from(index).unwrap(),
                    source,
                    target,
                },
            )
            .collect()
    }

    #[test]
    fn cleanup_uses_auto_anchor_without_manual_marks_or_hovered_nodes() {
        let connections = [(SOURCE, CLICKED), (SOURCE, OTHER), (CLICKED, OTHER)];
        let mut scans = 0;
        let result = super::cleanup_network_candidates(
            &cleanup_records(&connections),
            &connections,
            |network| {
                scans += 1;
                assert_eq!(network.len(), 3);
                Ok(vec![SOURCE]) // Same resolver output for a unique automatic anchor.
            },
        );
        assert_eq!(scans, 1);
        assert_eq!(result, (vec![(CLICKED, OTHER, SOURCE)], 0, 0));
    }

    #[test]
    fn cleanup_refuses_whole_mixed_grid_even_with_only_one_common_direct_anchor() {
        let connections = [
            (SOURCE, CLICKED),
            (SOURCE, OTHER),
            (CLICKED, OTHER),
            (OTHER, FAR),
        ];
        let records = cleanup_records(&connections);
        assert_eq!(
            super::cleanup_network_candidates(&records, &connections, |_| Ok(vec![SOURCE, FAR])),
            (vec![], 0, 4)
        );
        assert_eq!(
            super::cleanup_network_candidates(&records, &connections, |_| Ok(vec![])),
            (vec![], 0, 0)
        );
        assert_eq!(
            super::cleanup_network_candidates(&records, &connections, |_| Err(
                auto_anchor::ScanError::UnreadableData
            )),
            (vec![], 4, 0)
        );
    }

    #[test]
    fn cleanup_keeps_chain_edges_and_treats_separate_grids_independently() {
        let connections = [(SOURCE, CLICKED), (CLICKED, OTHER)];
        assert!(super::cleanup_network_candidates(
            &cleanup_records(&connections),
            &connections,
            |_| Ok(vec![SOURCE])
        )
        .0
        .is_empty());
        let a = VoxelPosition { x: 100, y: 0, z: 0 };
        let b = VoxelPosition { x: 101, y: 0, z: 0 };
        let connections = [
            (SOURCE, CLICKED),
            (SOURCE, OTHER),
            (CLICKED, OTHER),
            (FAR, a),
            (FAR, b),
            (a, b),
        ];
        let result = super::cleanup_network_candidates(
            &cleanup_records(&connections),
            &connections,
            |grid| {
                Ok(vec![if grid.contains_key(&SOURCE) {
                    SOURCE
                } else {
                    FAR
                }])
            },
        );
        assert_eq!(result, (vec![(CLICKED, OTHER, SOURCE), (a, b, FAR)], 0, 0));
    }

    fn resolved(position: VoxelPosition, automatic: bool) -> ResolvedAnchor {
        ResolvedAnchor {
            source: PinnedSource {
                node: 1,
                vehicle: 2,
                component: 3,
                data: NodeSelectionData {
                    voxel_position: position,
                    component_group: 0,
                    component: 4,
                },
            },
            automatic: automatic.then_some(auto_anchor::Kind::CircuitBreaker),
        }
    }

    #[test]
    fn manual_anchors_skip_automatic_discovery_entirely() {
        let anchors =
            prefer_manual_anchors(vec![resolved(SOURCE, false)], || panic!("must not scan"))
                .unwrap();
        assert_eq!(anchors[0].source.data.voxel_position, SOURCE);
        assert_eq!(anchors[0].automatic, None);
        assert_eq!(
            prefer_manual_anchors(Vec::new(), || Err(auto_anchor::ScanError::UnreadableData)).err(),
            Some(auto_anchor::ScanError::UnreadableData)
        );
    }

    #[test]
    fn automatic_ties_are_not_broken_by_distance_or_drag_direction() {
        let edges = [(SOURCE, CLICKED), (CLICKED, OTHER), (OTHER, FAR)];
        let anchors = [resolved(SOURCE, true), resolved(FAR, true)];
        for start in [SOURCE, CLICKED, OTHER, FAR] {
            assert_eq!(
                choose_network_anchor(&anchors, &grid_distances(start, &edges)).err(),
                Some(2)
            );
        }
    }

    #[test]
    fn unique_automatic_anchor_and_legacy_nearest_manual_anchor_are_selected() {
        let edges = [(SOURCE, CLICKED), (CLICKED, OTHER), (OTHER, FAR)];
        let distances = grid_distances(CLICKED, &edges);
        let result = choose_network_anchor(&[resolved(FAR, true)], &distances)
            .unwrap()
            .unwrap();
        assert_eq!(result.source.data.voxel_position, FAR);
        let manual = [resolved(SOURCE, false), resolved(FAR, false)];
        let result = choose_network_anchor(&manual, &distances).unwrap().unwrap();
        assert_eq!(result.source.data.voxel_position, SOURCE);
        assert!(choose_network_anchor(&[], &distances).unwrap().is_none());
    }

    #[test]
    fn identifies_placed_electrical_nodes_by_vehicle_and_coordinate() {
        assert!(same_electrical_location(5, SOURCE, 5, SOURCE));
        assert!(!same_electrical_location(5, SOURCE, 5, CLICKED));
        assert!(!same_electrical_location(5, SOURCE, 6, SOURCE));
    }

    #[test]
    fn recognizes_an_existing_direct_link_in_either_recorded_direction() {
        let connections = [(SOURCE, CLICKED)];
        assert!(direct_connection_exists(&connections, SOURCE, CLICKED));
        assert!(direct_connection_exists(&connections, CLICKED, SOURCE));
        assert!(!direct_connection_exists(&connections, SOURCE, OTHER));
    }

    #[test]
    fn cleanup_selects_only_edges_redundant_to_one_direct_anchor() {
        let connections = [(SOURCE, CLICKED), (SOURCE, OTHER), (CLICKED, OTHER)];
        assert_eq!(
            unique_direct_anchor_for_edge(&connections, &[SOURCE], CLICKED, OTHER),
            Ok(Some(SOURCE))
        );
        assert_eq!(
            unique_direct_anchor_for_edge(&connections, &[SOURCE], SOURCE, CLICKED),
            Ok(None)
        );
        assert_eq!(
            unique_direct_anchor_for_edge(
                &[(SOURCE, CLICKED), (CLICKED, OTHER)],
                &[SOURCE],
                CLICKED,
                OTHER,
            ),
            Ok(None)
        );
    }

    #[test]
    fn cleanup_skips_edges_shared_by_multiple_direct_anchors() {
        let connections = [
            (SOURCE, CLICKED),
            (SOURCE, OTHER),
            (FAR, CLICKED),
            (FAR, OTHER),
            (CLICKED, OTHER),
        ];
        assert_eq!(
            unique_direct_anchor_for_edge(&connections, &[SOURCE, FAR], CLICKED, OTHER),
            Err(2)
        );
    }

    #[test]
    fn follows_a_grid_regardless_of_recorded_link_direction() {
        let middle = VoxelPosition { x: 2, y: 3, z: 4 };
        let distances = grid_distances(CLICKED, &[(CLICKED, middle), (SOURCE, middle)]);

        assert_eq!(distances.get(&CLICKED), Some(&0));
        assert_eq!(distances.get(&middle), Some(&1));
        assert_eq!(distances.get(&SOURCE), Some(&2));
    }

    #[test]
    fn does_not_cross_into_an_unrelated_grid() {
        let distances = grid_distances(CLICKED, &[(CLICKED, SOURCE), (OTHER, FAR)]);

        assert_eq!(distances.len(), 2);
        assert_eq!(distances.get(&CLICKED), Some(&0));
        assert_eq!(distances.get(&SOURCE), Some(&1));
        assert!(!distances.contains_key(&OTHER));
        assert!(!distances.contains_key(&FAR));
    }

    #[test]
    fn handles_electrical_cycles_without_looping_forever() {
        let distances = grid_distances(
            CLICKED,
            &[(SOURCE, CLICKED), (OTHER, SOURCE), (CLICKED, OTHER)],
        );

        assert_eq!(distances.len(), 3);
        assert_eq!(distances.get(&SOURCE), Some(&1));
        assert_eq!(distances.get(&OTHER), Some(&1));
    }
}
