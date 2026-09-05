//! Session-only Logic-node visibility filters.
//!
//! Native gates independently control node drawing, node hit testing and wire
//! drawing. Keeping node decisions identical means a hidden node cannot still
//! be clicked through empty-looking space. Unknown connection/layout data
//! fails open: the affected node or wire stays visible.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::Context;
use hudhook::imgui::{Condition, Key, StyleColor};
use memory_rs::generate_aob_pattern;
use memory_rs::internal::injections::{Inject, Injection};
use retour::GenericDetour;
use winapi::shared::minwindef::FALSE;
use winapi::um::memoryapi::{ReadProcessMemory, VirtualAlloc, VirtualFree, VirtualProtect};
use winapi::um::processthreadsapi::{FlushInstructionCache, GetCurrentProcess};
use winapi::um::winnt::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE};

use crate::tweaks::{DetourUntyped, MemoryRegionExt, Tweak, TweakConfig};

const DEFAULT_ENABLED: bool = false;
const LOGIC_EDITOR_MODE: i32 = 4;
const EDITOR_MODE_OFFSET: usize = 0xe7c;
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
// +0x58 is the current mirror/flip variant. Its first pointer is the stable
// component type used by the game's own eyedropper. Comparing the variant
// itself incorrectly splits identical blocks into left/right mirrored groups.
const COMPONENT_VARIANT_OFFSET: usize = 0x58;
// The game's component-definition loader stores the player-facing `name`
// attribute here as { pointer: u64, length: u32, capacity: u32 }.
const COMPONENT_NAME_OFFSET: usize = 0x298;
const MAX_COMPONENT_NAME_BYTES: usize = 96;
const COMPONENT_ORIGIN_OFFSET: usize = 0x18;
const COMPONENT_ROTATION_OFFSET: usize = 0x30;
const NODE_LOCAL_POSITION_OFFSET: usize = 0x20;
const MAX_CONNECTIONS: usize = 32_768;

const CONNECTIVITY_ANY: u8 = 0;
const CONNECTIVITY_CONNECTED: u8 = 1;
const CONNECTIVITY_UNCONNECTED: u8 = 2;
const WIRES_ALL: u8 = 0;
const WIRES_FILTERED: u8 = 1;
const WIRES_CONTEXT: u8 = 2;
const DEFAULT_WIRE_MODE: u8 = WIRES_FILTERED;
const PICK_OFF: u8 = 0;
const PICK_REPLACE_TYPES: u8 = 1;
const PICK_ADD_TYPE: u8 = 2;
const PICK_PIN_PART: u8 = 3;
const MAX_SELECTED_TYPES: usize = 16;
const MAX_PINNED_PARTS: usize = 32;

const RENDER_GATE_LENGTH: usize = 34;
const HIT_GATE_LENGTH: usize = 37;
const MAIN_WIRE_GATE_LENGTH: usize = 22;
const WIRE_GATE_LENGTH: usize = 18;

fn relative_target(instruction: usize, length: usize, displacement: i32) -> Option<usize> {
    instruction
        .checked_add(length)?
        .checked_add_signed(displacement as isize)
}

fn branch_target(
    region: &memory_rs::internal::memory_region::MemoryRegion,
    address: usize,
    opcode: &[u8],
) -> anyhow::Result<usize> {
    let length = opcode.len() + 4;
    let end = region
        .start_address
        .checked_add(region.size)
        .context("code region overflow")?;
    anyhow::ensure!(
        address >= region.start_address && address.checked_add(6).is_some_and(|a| a <= end),
        "branch outside code region"
    );
    let bytes = read_bytes::<6>(address).context("reading native branch")?;
    anyhow::ensure!(bytes.starts_with(opcode), "unexpected native branch opcode");
    let displacement = read_i32(&bytes, opcode.len()).context("reading branch displacement")?;
    let target =
        relative_target(address, length, displacement).context("branch target overflow")?;
    anyhow::ensure!(
        target >= region.start_address && target < end,
        "branch target outside code region"
    );
    Ok(target)
}

fn node_gate_target(
    region: &memory_rs::internal::memory_region::MemoryRegion,
    address: usize,
    length: usize,
) -> anyhow::Result<usize> {
    let first = branch_target(region, address + length - 14, &[0x0f, 0x84])?;
    let second = branch_target(region, address + length - 6, &[0x0f, 0x84])?;
    anyhow::ensure!(
        first == second && first > address + length,
        "inconsistent node gate branches"
    );
    Ok(first)
}

fn wire_gate_target(
    region: &memory_rs::internal::memory_region::MemoryRegion,
    address: usize,
) -> anyhow::Result<usize> {
    // Locate the loop increment and verify its back edge instead of fixing
    // the distance from the wire gate to the end of the drawing code.
    #[rustfmt::skip]
    let wire_next_pattern = generate_aob_pattern![
        0x49, 0x8b, 0xcf, 0xe8, _, _, _, _,
        0xff, 0xc3, 0xf3, 0x44, 0x0f, 0x10, 0x25, _, _, _, _,
        0xe9, _, _, _, _
    ];
    let draw_end = region
        .scan_aob_single(&wire_next_pattern)
        .context("finding Logic-wire loop increment")?;
    let hidden = draw_end + 8; // skip mov rcx,r15; call draw_wire
    let loop_start = branch_target(region, hidden + 11, &[0xe9])?;
    anyhow::ensure!(
        hidden > address + WIRE_GATE_LENGTH
            && loop_start < address
            && read_bytes::<2>(loop_start) == Some([0x3b, 0xdf])
            && branch_target(region, loop_start + 2, &[0x0f, 0x84])?
                == draw_end + wire_next_pattern.size,
        "inconsistent Logic-wire loop branches"
    );
    Ok(hidden)
}

#[rustfmt::skip]
const WIRE_GATE_ORIGINAL: [u8; WIRE_GATE_LENGTH] = [
    0x0f, 0x57, 0xc0,                         // xorps xmm0,xmm0
    0xf3, 0x0f, 0x2a, 0x02,                   // cvtsi2ss xmm0,dword ptr [rdx]
    0xf3, 0x41, 0x0f, 0x59, 0xc4,             // mulss xmm0,xmm12
    0x0f, 0x5a, 0xe8,                         // cvtps2pd xmm5,xmm0
    0x0f, 0x57, 0xc9,                         // xorps xmm1,xmm1
];

static ENABLED: AtomicBool = AtomicBool::new(DEFAULT_ENABLED);
static PICK_MODE: AtomicU8 = AtomicU8::new(PICK_OFF);
static PEEK_ALL: AtomicBool = AtomicBool::new(false);
static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);
static CONNECTIVITY: AtomicU8 = AtomicU8::new(CONNECTIVITY_ANY);
static WIRE_MODE: AtomicU8 = AtomicU8::new(DEFAULT_WIRE_MODE);
static EDITOR: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_VEHICLE: AtomicUsize = AtomicUsize::new(0);
static CONNECTION_REVISION: AtomicU64 = AtomicU64::new(0);
static LAST_INPUT_STATE: AtomicU64 = AtomicU64::new(u64::MAX);
static SELECTED_TYPES: Mutex<Vec<SelectedType>> = Mutex::new(Vec::new());
static PINNED_PARTS: Mutex<Vec<PinnedPart>> = Mutex::new(Vec::new());
static CONNECTION_CACHE: Mutex<Option<ConnectionCache>> = Mutex::new(None);
static EDITOR_LOGIC_UPDATE_ORIGINAL: OnceLock<EditorLogicUpdateFn> = OnceLock::new();
static COMPONENT_LOOKUP: OnceLock<ComponentLookupFn> = OnceLock::new();

#[repr(C)]
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct VoxelPosition {
    x: i32,
    y: i32,
    z: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NodeSelectionData {
    voxel_position: VoxelPosition,
    component_group: i32,
    component: usize,
}

type EditorLogicUpdateFn =
    extern "fastcall" fn(*mut u8, usize, usize, usize, usize, usize, i32, i32);
type ComponentLookupFn = extern "fastcall" fn(*mut u8, *const VoxelPosition) -> *mut u8;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedType {
    component_type: usize,
    sample: VoxelPosition,
    name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PinnedPart {
    component: usize,
    component_type: usize,
    origin: VoxelPosition,
    sample: VoxelPosition,
    name: Option<String>,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct NodeKey {
    position: VoxelPosition,
    kind: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RingSignature {
    vehicle: usize,
    data: usize,
    capacity: u32,
    start: u32,
    length: u32,
    revision: u64,
}

struct ConnectionCache {
    signature: Option<RingSignature>,
    endpoints: HashSet<NodeKey>,
    valid: bool,
}

impl ConnectionCache {
    fn clear(&mut self) {
        self.signature = None;
        self.endpoints.clear();
        self.valid = false;
    }
}

fn read_bytes<const N: usize>(address: usize) -> Option<[u8; N]> {
    let end = address.checked_add(N)?;
    if address < 0x1_0000 || end > 0x0000_7fff_ffff_ffff {
        return None;
    }

    let mut bytes = [0_u8; N];
    let mut copied = 0;
    let succeeded = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const winapi::ctypes::c_void,
            bytes.as_mut_ptr().cast(),
            N,
            &mut copied,
        )
    };
    (succeeded != FALSE && copied == N).then_some(bytes)
}

unsafe fn read_pointer(base: *const u8, offset: usize) -> usize {
    std::ptr::read_unaligned(base.add(offset).cast::<usize>())
}

unsafe fn read_i32_at(base: *const u8, offset: usize) -> i32 {
    std::ptr::read_unaligned(base.add(offset).cast::<i32>())
}

unsafe fn read_u32_at(base: *const u8, offset: usize) -> u32 {
    std::ptr::read_unaligned(base.add(offset).cast::<u32>())
}

unsafe fn read_position_at(base: *const u8, offset: usize) -> VoxelPosition {
    std::ptr::read_unaligned(base.add(offset).cast::<VoxelPosition>())
}

unsafe fn read_selection_at(base: *const u8, offset: usize) -> NodeSelectionData {
    std::ptr::read_unaligned(base.add(offset).cast::<NodeSelectionData>())
}

unsafe fn write_pointer(base: *mut u8, offset: usize, value: usize) {
    std::ptr::write_unaligned(base.add(offset).cast::<usize>(), value);
}

/// Matches the signed axis-permutation transform used by the Logic picker.
/// A changed or invalid matrix fails instead of guessing a node position.
fn transform_port(
    origin: VoxelPosition,
    matrix: [i32; 9],
    local: VoxelPosition,
) -> Option<VoxelPosition> {
    for axis in 0..3 {
        let row = [matrix[axis], matrix[3 + axis], matrix[6 + axis]];
        let column = &matrix[axis * 3..axis * 3 + 3];
        for values in [&row[..], column] {
            if values
                .iter()
                .filter(|&&value| value == 1 || value == -1)
                .count()
                != 1
                || values.iter().any(|&value| !(-1..=1).contains(&value))
            {
                return None;
            }
        }
    }

    let local = [local.x, local.y, local.z];
    let origin = [origin.x, origin.y, origin.z];
    let mut result = [0_i32; 3];
    for row in 0..3 {
        let mut value = i64::from(origin[row]);
        for column in 0..3 {
            value = value
                .checked_add(i64::from(matrix[column * 3 + row]) * i64::from(local[column]))?;
        }
        result[row] = i32::try_from(value).ok()?;
    }
    Some(VoxelPosition { x: result[0], y: result[1], z: result[2] })
}

/// Executable bridge memory must outlive every patch that jumps to it.
struct ExecutableCode {
    address: usize,
}

impl ExecutableCode {
    fn new(code: &[u8]) -> anyhow::Result<Self> {
        let allocation = unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                code.len(),
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        if allocation.is_null() {
            return Err(std::io::Error::last_os_error()).context("allocating Logic filter bridge");
        }
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), allocation.cast::<u8>(), code.len());
            let mut previous_protection = 0;
            if VirtualProtect(
                allocation,
                code.len(),
                PAGE_EXECUTE_READ,
                &mut previous_protection,
            ) == FALSE
            {
                VirtualFree(allocation, 0, MEM_RELEASE);
                return Err(std::io::Error::last_os_error())
                    .context("protecting Logic filter bridge");
            }
            if FlushInstructionCache(GetCurrentProcess(), allocation, code.len()) == FALSE {
                VirtualFree(allocation, 0, MEM_RELEASE);
                return Err(std::io::Error::last_os_error())
                    .context("finalizing Logic filter bridge");
            }
        }
        Ok(Self { address: allocation.addr() })
    }
}

impl Drop for ExecutableCode {
    fn drop(&mut self) {
        unsafe {
            VirtualFree(self.address as *mut winapi::ctypes::c_void, 0, MEM_RELEASE);
        }
    }
}

#[derive(Clone, Copy)]
enum GateRegisters {
    Render,
    HitTest,
}

fn absolute_jump(target: usize) -> Vec<u8> {
    let mut bytes = vec![0xff, 0x25, 0, 0, 0, 0];
    bytes.extend_from_slice(&target.to_le_bytes());
    bytes
}

fn gate_patch(bridge: usize, length: usize) -> Vec<u8> {
    let mut bytes = absolute_jump(bridge);
    bytes.resize(length, 0x90);
    bytes
}

fn push_xmm_save(bytes: &mut Vec<u8>, load: bool) {
    let opcode = if load { 0x6f } else { 0x7f };
    for (register, displacement) in (0_u8..6).zip((0x20_u8..=0x70).step_by(0x10)) {
        bytes.extend_from_slice(&[
            0xf3,
            0x0f,
            opcode,
            0x44 | (register << 3),
            0x24,
            displacement,
        ]);
    }
}

fn bridge_code(registers: GateRegisters, visible: usize, hidden: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(160);

    // Preserve volatile registers that the original inline gate did not touch.
    bytes.extend_from_slice(&[0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53]);
    // 32 bytes of call shadow space plus 96 bytes for XMM0..XMM5.
    bytes.extend_from_slice(&[0x48, 0x81, 0xec, 0x80, 0x00, 0x00, 0x00]);
    push_xmm_save(&mut bytes, false);

    match registers {
        GateRegisters::Render => bytes.extend_from_slice(&[
            0x4c, 0x89, 0xf9, // rcx = r15 (editor)
            0x48, 0x89, 0xf2, // rdx = rsi (component)
            0x4d, 0x89, 0xf0, // r8  = r14 (node)
            0x41, 0x89, 0xd9, // r9d = ebx (native kind mask)
        ]),
        GateRegisters::HitTest => bytes.extend_from_slice(&[
            0x4c, 0x89, 0xf1, // rcx = r14 (editor)
            0x4c, 0x89, 0xfa, // rdx = r15 (component)
            0x49, 0x89, 0xf0, // r8  = rsi (node)
            0x41, 0x89, 0xd9, // r9d = ebx (native kind mask)
        ]),
    }
    bytes.extend_from_slice(&[0x48, 0xb8]);
    bytes.extend_from_slice(&(node_visible as usize).to_le_bytes());
    bytes.extend_from_slice(&[0xff, 0xd0, 0x88, 0x04, 0x24]); // call rax; save AL

    push_xmm_save(&mut bytes, true);
    bytes.extend_from_slice(&[
        0x8a, 0x04, 0x24, // restore result to AL
        0x48, 0x81, 0xc4, 0x80, 0x00, 0x00, 0x00, 0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58,
    ]);
    if matches!(registers, GateRegisters::HitTest) {
        // The native hit-test body keeps the Logic kind live in r11d.
        bytes.extend_from_slice(&[0x44, 0x8b, 0x5e, 0x34]);
    }
    bytes.extend_from_slice(&[
        0x84, 0xc0, // test al, al
        0x75, 0x0e, // visible: skip the first 14-byte absolute jump
    ]);
    bytes.extend_from_slice(&absolute_jump(hidden));
    bytes.extend_from_slice(&absolute_jump(visible));
    bytes
}

fn wire_bridge_code(visible: usize, hidden: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(192);

    // The native loop keeps the connection record in rdx. Preserve it and the
    // remaining volatile registers used after this inline gate.
    bytes.extend_from_slice(&[
        0x52, // push rdx
        0x41, 0x50, // push r8
        0x41, 0x51, // push r9
        0x41, 0x52, // push r10
        0x41, 0x53, // push r11
    ]);
    // Align the stack and reserve call shadow space plus XMM0..XMM5 storage.
    bytes.extend_from_slice(&[0x48, 0x81, 0xec, 0x88, 0x00, 0x00, 0x00]);
    push_xmm_save(&mut bytes, false);

    bytes.extend_from_slice(&[
        0x4c, 0x89, 0xf9, // rcx = r15 (editor)
        // rdx already contains the connection record
        0x41, 0x89, 0xd8, // r8d = ebx (wire index)
        0x48, 0xb8, // mov rax, callback
    ]);
    bytes.extend_from_slice(&(wire_visible as usize).to_le_bytes());
    bytes.extend_from_slice(&[0xff, 0xd0, 0x88, 0x04, 0x24]); // call rax; save AL

    push_xmm_save(&mut bytes, true);
    bytes.extend_from_slice(&[
        0x8a, 0x04, 0x24, // restore result to AL
        0x48, 0x81, 0xc4, 0x88, 0x00, 0x00, 0x00, 0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58,
        0x5a, // pop rdx
        0x84, 0xc0, // test al, al
        0x75, 0x0e, // visible: skip the first 14-byte absolute jump
    ]);
    bytes.extend_from_slice(&absolute_jump(hidden));
    // Re-run the exact native instructions replaced by our jump.
    bytes.extend_from_slice(&WIRE_GATE_ORIGINAL);
    bytes.extend_from_slice(&absolute_jump(visible));
    bytes
}

fn main_wire_bridge_code(visible: usize, hidden: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(192);

    bytes.extend_from_slice(&[0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53]);
    bytes.extend_from_slice(&[0x48, 0x81, 0xec, 0x80, 0x00, 0x00, 0x00]);
    push_xmm_save(&mut bytes, false);
    bytes.extend_from_slice(&[
        0x4c, 0x89, 0xf9, // rcx = r15 (editor)
        0x48, 0x89, 0xf2, // rdx = rsi (connection record)
        0x48, 0xb8, // mov rax, callback
    ]);
    bytes.extend_from_slice(&(wire_visible as usize).to_le_bytes());
    bytes.extend_from_slice(&[0xff, 0xd0, 0x88, 0x04, 0x24]);

    push_xmm_save(&mut bytes, true);
    bytes.extend_from_slice(&[
        0x8a, 0x04, 0x24, 0x48, 0x81, 0xc4, 0x80, 0x00, 0x00, 0x00, 0x41, 0x5b, 0x41, 0x5a, 0x41,
        0x59, 0x41, 0x58, 0x84, 0xc0, // test al, al
        0x75, 0x0e, // visible: skip the hidden jump
    ]);
    bytes.extend_from_slice(&absolute_jump(hidden));

    // Preserve the native drag-source kind check replaced at the main wire
    // site. A mismatched active drag still skips this connection exactly as it
    // did before the filter was installed.
    bytes.extend_from_slice(&[
        0x49, 0x8b, 0x87, 0x60, 0x0b, 0x00, 0x00, // mov rax,[r15+0xb60]
        0x48, 0x85, 0xc0, // test rax,rax
        0x74, 0x14, // no active drag: jump to visible continuation
        0x44, 0x3b, 0x70, 0x34, // cmp r14d,[rax+0x34]
        0x74, 0x0e, // matching kind: skip the hidden jump
    ]);
    bytes.extend_from_slice(&absolute_jump(hidden));
    bytes.extend_from_slice(&absolute_jump(visible));
    bytes
}

fn native_visible(kind: i32, mask: u32) -> bool {
    // Preserve the native x86 bit pattern, including its masked shift count.
    let kind_bits = u32::from_ne_bytes(kind.to_ne_bytes());
    let kind_selected = (1_u32.wrapping_shl(kind_bits) & mask) != 0;
    let supported_kind = kind_bits.wrapping_sub(2) > 1;
    kind_selected && supported_kind
}

fn read_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    Some(i32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_position(bytes: &[u8], offset: usize) -> Option<VoxelPosition> {
    Some(VoxelPosition {
        x: read_i32(bytes, offset)?,
        y: read_i32(bytes, offset + 4)?,
        z: read_i32(bytes, offset + 8)?,
    })
}

fn ring_signature(editor: *const u8) -> Option<RingSignature> {
    if editor.is_null() {
        return None;
    }
    let vehicle = unsafe { read_pointer(editor, VEHICLE_OFFSET) };
    if vehicle == 0 {
        return None;
    }
    let connections = vehicle.checked_add(VEHICLE_CONNECTIONS_OFFSET)? as *const u8;
    Some(RingSignature {
        vehicle,
        data: unsafe { read_pointer(connections, RING_DATA_OFFSET) },
        capacity: unsafe { read_u32_at(connections, RING_CAPACITY_OFFSET) },
        start: unsafe { read_u32_at(connections, RING_START_OFFSET) },
        length: unsafe { read_u32_at(connections, RING_LENGTH_OFFSET) },
        revision: CONNECTION_REVISION.load(Ordering::Acquire),
    })
}

fn rebuild_connections(signature: RingSignature) -> Option<HashSet<NodeKey>> {
    let length = usize::try_from(signature.length).ok()?;
    let capacity = usize::try_from(signature.capacity).ok()?;
    let start = usize::try_from(signature.start).ok()?;
    if length > MAX_CONNECTIONS || capacity > 1_000_000 {
        return None;
    }
    if length == 0 {
        return Some(HashSet::new());
    }
    if signature.data == 0 || capacity == 0 || length > capacity || start >= capacity {
        return None;
    }

    let mut endpoints = HashSet::with_capacity(length.saturating_mul(2));
    for logical_index in 0..length {
        let physical_index = start.checked_add(logical_index)? % capacity;
        let offset = physical_index.checked_mul(LOGIC_CONNECTION_SIZE)?;
        let address = signature.data.checked_add(offset)?;
        let record = read_bytes::<LOGIC_CONNECTION_SIZE>(address)?;
        let kind = read_i32(&record, LOGIC_CONNECTION_TYPE_OFFSET)?;
        endpoints.insert(NodeKey { position: read_position(&record, 0)?, kind });
        endpoints.insert(NodeKey {
            position: read_position(&record, LOGIC_CONNECTION_TARGET_OFFSET)?,
            kind,
        });
    }
    Some(endpoints)
}

fn connected(editor: *const u8, key: NodeKey) -> Option<bool> {
    let signature = ring_signature(editor)?;
    let mut cache_slot = CONNECTION_CACHE.lock().ok()?;
    let cache = cache_slot.get_or_insert_with(|| ConnectionCache {
        signature: None,
        endpoints: HashSet::new(),
        valid: false,
    });
    if cache.signature != Some(signature) {
        cache.signature = Some(signature);
        if let Some(endpoints) = rebuild_connections(signature) {
            cache.endpoints = endpoints;
            cache.valid = true;
        } else {
            cache.endpoints.clear();
            cache.valid = false;
        }
    }
    cache.valid.then(|| cache.endpoints.contains(&key))
}

unsafe fn node_world_position(component: *const u8, node: *const u8) -> Option<VoxelPosition> {
    let origin = read_position_at(component, COMPONENT_ORIGIN_OFFSET);
    let local = read_position_at(node, NODE_LOCAL_POSITION_OFFSET);
    let mut rotation = [0_i32; 9];
    for (index, value) in rotation.iter_mut().enumerate() {
        *value = read_i32_at(component, COMPONENT_ROTATION_OFFSET + index * 4);
    }
    transform_port(origin, rotation, local)
}

unsafe fn component_type(component: *const u8) -> Option<usize> {
    let variant = read_pointer(component, COMPONENT_VARIANT_OFFSET);
    if variant == 0 {
        return None;
    }
    let component_type = read_pointer(variant as *const u8, 0);
    (component_type != 0).then_some(component_type)
}

fn game_string_parts(header: &[u8; 16]) -> Option<(usize, usize)> {
    let pointer = usize::try_from(u64::from_le_bytes(header[0..8].try_into().ok()?)).ok()?;
    let length = usize::try_from(u32::from_le_bytes(header[8..12].try_into().ok()?)).ok()?;
    let capacity = usize::try_from(u32::from_le_bytes(header[12..16].try_into().ok()?)).ok()?;
    (pointer >= 0x1_0000 && length > 0 && length <= MAX_COMPONENT_NAME_BYTES && capacity >= length)
        .then_some((pointer, length))
}

fn decode_component_name(bytes: &[u8], length: usize) -> Option<String> {
    let value = std::str::from_utf8(bytes.get(..length)?).ok()?.trim();
    (!value.is_empty() && value.chars().all(|character| !character.is_control()))
        .then(|| value.to_owned())
}

fn definition_name(definition: usize) -> Option<String> {
    let header_address = definition.checked_add(COMPONENT_NAME_OFFSET)?;
    let header = read_bytes::<16>(header_address)?;
    let (pointer, length) = game_string_parts(&header)?;
    let bytes = read_bytes::<MAX_COMPONENT_NAME_BYTES>(pointer)?;
    decode_component_name(&bytes, length)
}

unsafe fn component_name(component: *const u8, component_type: usize) -> Option<String> {
    // The canonical type keeps mirrored variants grouped like the game's
    // eyedropper. Fall back to the current variant if only it owns the name.
    definition_name(component_type).or_else(|| {
        let variant = read_pointer(component, COMPONENT_VARIANT_OFFSET);
        (variant != 0).then(|| definition_name(variant)).flatten()
    })
}

fn part_label(name: Option<&str>, fallback_number: usize) -> String {
    name.map_or_else(
        || format!("Unknown Part Type {fallback_number}"),
        ToOwned::to_owned,
    )
}

fn filtered_visibility(
    native: bool,
    type_matches: bool,
    pinned: bool,
    connectivity: u8,
    is_connected: Option<bool>,
) -> bool {
    if !native {
        return false;
    }
    if pinned {
        return true;
    }
    if !type_matches {
        return false;
    }
    match (connectivity, is_connected) {
        (CONNECTIVITY_CONNECTED, Some(value)) => value,
        (CONNECTIVITY_UNCONNECTED, Some(value)) => !value,
        // Unknown live data fails open; never make a node disappear on a guess.
        _ => true,
    }
}

fn wire_visibility(mode: u8, first: Option<bool>, second: Option<bool>) -> bool {
    let (Some(first), Some(second)) = (first, second) else {
        // Unknown endpoint data fails open. A wire is never hidden on a guess.
        return true;
    };
    match mode {
        WIRES_FILTERED => first && second,
        WIRES_CONTEXT => first || second,
        _ => true,
    }
}

extern "fastcall" fn wire_visible(editor: *const u8, connection: *const u8) -> bool {
    if editor.is_null() || connection.is_null() {
        return true;
    }
    let vehicle = unsafe { read_pointer(editor, VEHICLE_OFFSET) };
    if vehicle == 0 {
        return true;
    }

    let mode = WIRE_MODE.load(Ordering::Acquire);
    if !ENABLED.load(Ordering::Acquire)
        || mode == WIRES_ALL
        || PICK_MODE.load(Ordering::Acquire) != PICK_OFF
        || PEEK_ALL.load(Ordering::Acquire)
    {
        return true;
    }

    // The native instructions immediately following this gate dereference this
    // exact record. Reuse those already-validated live bytes instead of making
    // one ReadProcessMemory system call for every wire on every frame.
    let kind = unsafe { read_i32_at(connection, LOGIC_CONNECTION_TYPE_OFFSET) };
    if !(0..=8).contains(&kind) {
        return true;
    }
    let first_position = unsafe { read_position_at(connection, 0) };
    let second_position = unsafe { read_position_at(connection, LOGIC_CONNECTION_TARGET_OFFSET) };
    let Some(lookup) = COMPONENT_LOOKUP.get().copied() else {
        return true;
    };
    let Ok(selected_types) = SELECTED_TYPES.lock() else {
        return true;
    };
    let Ok(pinned_parts) = PINNED_PARTS.lock() else {
        return true;
    };
    let connectivity = CONNECTIVITY.load(Ordering::Acquire);
    let endpoint_visible = |position: VoxelPosition| {
        let component = lookup(vehicle as *mut u8, &position);
        if component.is_null() {
            return None;
        }
        let current_type = unsafe { component_type(component) };
        let current_origin = unsafe { read_position_at(component, COMPONENT_ORIGIN_OFFSET) };
        let pinned = pinned_parts.iter().any(|part| {
            part.component == component.addr()
                && Some(part.component_type) == current_type
                && part.origin == current_origin
        });
        let type_matches = selected_types.is_empty()
            || current_type.is_none()
            || selected_types
                .iter()
                .any(|selected| Some(selected.component_type) == current_type);
        Some(filtered_visibility(
            true,
            type_matches,
            pinned,
            connectivity,
            Some(true),
        ))
    };
    wire_visibility(
        mode,
        endpoint_visible(first_position),
        endpoint_visible(second_position),
    )
}

extern "fastcall" fn node_visible(
    editor: *const u8,
    component: *const u8,
    node: *const u8,
    native_mask: u32,
) -> bool {
    if component.is_null() || node.is_null() {
        return true;
    }
    let kind = unsafe { read_i32_at(node, NODE_LOGIC_TYPE_OFFSET) };
    let native = native_visible(kind, native_mask);
    let position = unsafe { node_world_position(component, node) };
    let visible = if !native
        || !ENABLED.load(Ordering::Acquire)
        || PICK_MODE.load(Ordering::Acquire) != PICK_OFF
        || PEEK_ALL.load(Ordering::Acquire)
    {
        native
    } else {
        let current_type = unsafe { component_type(component) };
        let current_origin = unsafe { read_position_at(component, COMPONENT_ORIGIN_OFFSET) };
        let pinned = PINNED_PARTS.lock().map_or(true, |parts| {
            parts.iter().any(|part| {
                part.component == component.addr()
                    && Some(part.component_type) == current_type
                    && part.origin == current_origin
            })
        });
        let type_matches = SELECTED_TYPES.lock().map_or(true, |types| {
            types.is_empty()
                || current_type.is_none()
                || types
                    .iter()
                    .any(|selected| Some(selected.component_type) == current_type)
        });
        let connectivity = CONNECTIVITY.load(Ordering::Acquire);
        let is_connected = if pinned || connectivity == CONNECTIVITY_ANY {
            None
        } else {
            position.and_then(|position| connected(editor, NodeKey { position, kind }))
        };
        filtered_visibility(native, type_matches, pinned, connectivity, is_connected)
    };
    visible
}

fn note_logic_input(editor: *mut u8) -> bool {
    let address = editor.addr();
    if EDITOR.swap(address, Ordering::AcqRel) != address {
        if let Ok(mut cache) = CONNECTION_CACHE.lock() {
            if let Some(cache) = cache.as_mut() {
                cache.clear();
            }
        }
    }
    let vehicle = if editor.is_null() {
        0
    } else {
        unsafe { read_pointer(editor, VEHICLE_OFFSET) }
    };
    if ACTIVE_VEHICLE.swap(vehicle, Ordering::AcqRel) != vehicle {
        if let Ok(mut pinned) = PINNED_PARTS.lock() {
            pinned.clear();
        }
    }
    PICK_MODE.load(Ordering::Acquire) != PICK_OFF
}

unsafe fn capture_pick(editor: *mut u8) {
    let pick_mode = PICK_MODE.load(Ordering::Acquire);
    if editor.is_null() || pick_mode == PICK_OFF {
        return;
    }
    let node = read_pointer(editor, DRAG_SOURCE_NODE_OFFSET);
    let vehicle = read_pointer(editor, VEHICLE_OFFSET);
    if node == 0 || vehicle == 0 {
        return;
    }
    let data = read_selection_at(editor, DRAG_SOURCE_DATA_OFFSET);
    let Some(lookup) = COMPONENT_LOOKUP.get().copied() else {
        return;
    };
    let component = lookup(vehicle as *mut u8, &data.voxel_position).addr();
    if component == 0 {
        return;
    }
    let Some(component_type) = component_type(component as *const u8) else {
        return;
    };
    let name = component_name(component as *const u8, component_type);
    match pick_mode {
        PICK_REPLACE_TYPES => {
            if let Ok(mut types) = SELECTED_TYPES.lock() {
                types.clear();
                types.push(SelectedType { component_type, sample: data.voxel_position, name });
            } else {
                return;
            }
        },
        PICK_ADD_TYPE => {
            if let Ok(mut types) = SELECTED_TYPES.lock() {
                if !types
                    .iter()
                    .any(|selected| selected.component_type == component_type)
                    && types.len() < MAX_SELECTED_TYPES
                {
                    types.push(SelectedType { component_type, sample: data.voxel_position, name });
                }
            } else {
                return;
            }
        },
        PICK_PIN_PART => {
            if let Ok(mut pinned) = PINNED_PARTS.lock() {
                if !pinned.iter().any(|part| part.component == component)
                    && pinned.len() < MAX_PINNED_PARTS
                {
                    pinned.push(PinnedPart {
                        component,
                        component_type,
                        origin: read_position_at(component as *const u8, COMPONENT_ORIGIN_OFFSET),
                        sample: data.voxel_position,
                        name,
                    });
                }
            } else {
                return;
            }
        },
        _ => return,
    }
    PICK_MODE.store(PICK_OFF, Ordering::Release);
}

const fn input_state_signature(first: i32, second: i32) -> u64 {
    let first = u32::from_ne_bytes(first.to_ne_bytes());
    let second = u32::from_ne_bytes(second.to_ne_bytes());
    (first as u64) | ((second as u64) << 32)
}

#[allow(clippy::too_many_arguments)]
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
    let pick_armed = note_logic_input(editor);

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

    let input_state = input_state_signature(input_state_1, input_state_2);
    if LAST_INPUT_STATE.swap(input_state, Ordering::AcqRel) != input_state {
        CONNECTION_REVISION.fetch_add(1, Ordering::AcqRel);
    }

    if pick_armed && input_state_2 == 1 && !editor.is_null() {
        // The native handler resolves the exact node before this point. Keep
        // that result, then clear its temporary wire source.
        unsafe {
            capture_pick(editor);
            write_pointer(editor, DRAG_SOURCE_NODE_OFFSET, 0);
        }
    }
}

fn logic_editor_active() -> bool {
    let editor = EDITOR.load(Ordering::Acquire);
    if editor == 0 {
        return false;
    }
    let Some(address) = editor.checked_add(EDITOR_MODE_OFFSET) else {
        return false;
    };
    read_bytes::<4>(address).and_then(|bytes| read_i32(&bytes, 0)) == Some(LOGIC_EDITOR_MODE)
}

pub(crate) fn logic_filter_window_open() -> bool {
    WINDOW_OPEN.load(Ordering::Acquire) && logic_editor_active()
}

fn set_pick_mode(mode: u8) {
    let next = if PICK_MODE.load(Ordering::Acquire) == mode {
        PICK_OFF
    } else {
        mode
    };
    PICK_MODE.store(next, Ordering::Release);
}

fn pick_status(mode: u8) -> &'static str {
    match mode {
        PICK_REPLACE_TYPES => "Logic Filter: click a node to replace visible part types",
        PICK_ADD_TYPE => "Logic Filter: click a node to add its part type",
        PICK_PIN_PART => "Logic Filter: click a node to pin this exact part",
        _ => "Logic Filter",
    }
}

fn wire_mode_label(mode: u8) -> &'static str {
    match mode {
        WIRES_CONTEXT => "Wires: Touch",
        WIRES_ALL => "Wires: All",
        _ => "Wires: Both",
    }
}

const fn next_wire_mode(mode: u8) -> u8 {
    match mode {
        WIRES_FILTERED => WIRES_CONTEXT,
        WIRES_CONTEXT => WIRES_ALL,
        _ => WIRES_FILTERED,
    }
}

fn clear_types() {
    if let Ok(mut selected) = SELECTED_TYPES.lock() {
        selected.clear();
    }
}

fn clear_all_filters() {
    clear_types();
    if let Ok(mut pinned) = PINNED_PARTS.lock() {
        pinned.clear();
    }
    CONNECTIVITY.store(CONNECTIVITY_ANY, Ordering::Release);
    PICK_MODE.store(PICK_OFF, Ordering::Release);
    PEEK_ALL.store(false, Ordering::Release);
}

fn reset_session() {
    clear_all_filters();
    WINDOW_OPEN.store(false, Ordering::Release);
    EDITOR.store(0, Ordering::Release);
    ACTIVE_VEHICLE.store(0, Ordering::Release);
    CONNECTION_REVISION.store(0, Ordering::Release);
    LAST_INPUT_STATE.store(u64::MAX, Ordering::Release);
    if let Ok(mut cache) = CONNECTION_CACHE.lock() {
        *cache = None;
    }
}

fn help_tip(ui: &hudhook::imgui::Ui, text: &str) {
    if ui.is_item_hovered() {
        ui.tooltip(|| {
            let _wrap = ui.push_text_wrap_pos_with_pos(420.0);
            ui.text(text);
        });
    }
}

fn install_editor_detour(
    builder: &crate::tweaks::TweakBuilder<'_>,
) -> anyhow::Result<GenericDetour<EditorLogicUpdateFn>> {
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
        .context("finding vehicle component lookup function")?;
    COMPONENT_LOOKUP
        .set(unsafe { std::mem::transmute::<usize, ComponentLookupFn>(component_lookup_address) })
        .map_err(|_| anyhow::anyhow!("component lookup function was already initialized"))?;

    // The frame-base displacement distinguishes otherwise identical prologues.
    #[rustfmt::skip]
    let editor_logic_update_pattern = generate_aob_pattern![
        0x48, 0x8b, 0xc4,
        0x55, 0x53, 0x56, 0x57,
        0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57,
        0x48, 0x8d, 0xa8, 0xb8, 0xfb, 0xff, 0xff,
        0x48, 0x81, 0xec, _, _, _, _,
        0x0f, 0x29, 0x70, _
    ];
    let editor_logic_update_address = builder
        .region
        .scan_aob_single(&editor_logic_update_pattern)
        .context("finding vehicle editor Logic update function")?;
    let mut detour = unsafe {
        GenericDetour::new(
            std::mem::transmute::<usize, EditorLogicUpdateFn>(editor_logic_update_address),
            editor_logic_update_hook,
        )
    }
    .context("creating Logic filter editor detour")?;
    EDITOR_LOGIC_UPDATE_ORIGINAL
        .set(unsafe { std::mem::transmute::<&(), EditorLogicUpdateFn>(detour.trampoline()) })
        .map_err(|_| anyhow::anyhow!("Logic editor trampoline was already initialized"))?;
    DetourUntyped::enable(&mut detour).context("enabling Logic filter editor detour")?;
    Ok(detour)
}

pub struct LogicNodeFilterTweak {
    editor_logic_update_detour: GenericDetour<EditorLogicUpdateFn>,
    // Patches precede bridges so they are restored before bridge memory is freed.
    render_gate: Injection,
    hit_gate: Injection,
    main_wire_gate: Injection,
    wire_gate: Injection,
    _render_bridge: ExecutableCode,
    _hit_bridge: ExecutableCode,
    _main_wire_bridge: ExecutableCode,
    _wire_bridge: ExecutableCode,
    enabled: bool,
    window_open: bool,
}

impl LogicNodeFilterTweak {
    fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            ENABLED.store(enabled, Ordering::Release);
            return;
        }
        if enabled {
            self.render_gate.inject();
            self.hit_gate.inject();
            self.main_wire_gate.inject();
            self.wire_gate.inject();
        } else {
            self.wire_gate.remove_injection();
            self.main_wire_gate.remove_injection();
            self.hit_gate.remove_injection();
            self.render_gate.remove_injection();
            PICK_MODE.store(PICK_OFF, Ordering::Release);
            PEEK_ALL.store(false, Ordering::Release);
        }
        self.enabled = enabled;
        ENABLED.store(enabled, Ordering::Release);
    }

    fn set_window_open(&mut self, open: bool) {
        self.set_enabled(open);
        self.window_open = open;
        WINDOW_OPEN.store(open, Ordering::Release);
        if !open {
            PICK_MODE.store(PICK_OFF, Ordering::Release);
            PEEK_ALL.store(false, Ordering::Release);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_filter_window_contents(&mut self, ui: &hudhook::imgui::Ui) {
        let _peek_clicked = ui.button("Peek(P)");
        let peeking = self.enabled && (ui.is_item_active() || ui.is_key_down(Key::P));
        PEEK_ALL.store(peeking, Ordering::Release);
        help_tip(
            ui,
            "Hold this button or P to temporarily reveal every native node and wire.",
        );
        ui.same_line();
        if ui.button("Clear All") {
            clear_all_filters();
        }
        help_tip(
            ui,
            "Clear visible types, pinned parts and connection-state filtering.",
        );
        let wire_mode = WIRE_MODE.load(Ordering::Acquire);
        let wire_label = wire_mode_label(wire_mode);
        let style = ui.clone_style();
        let wire_button_width = ui.calc_text_size(wire_label)[0] + style.frame_padding[0] * 2.0;
        let wire_button_x = ui.window_content_region_max()[0] - wire_button_width;
        ui.same_line_with_pos(wire_button_x);
        if ui.small_button(format!("{wire_label}##logic_filter_wire_mode")) {
            WIRE_MODE.store(next_wire_mode(wire_mode), Ordering::Release);
        }
        help_tip(
            ui,
            "Click to cycle wire visibility: Both = both endpoint nodes are visible; Touch = at least one endpoint is visible; All = every wire is visible.",
        );

        ui.separator();
        let selected_types = SELECTED_TYPES
            .lock()
            .map_or_else(|_| Vec::new(), |types| types.clone());
        ui.text(format!("Visible Part Types ({})", selected_types.len()));
        let mut remove_type = None;
        for (index, selected) in selected_types.iter().enumerate() {
            let sample = selected.sample;
            ui.text(part_label(selected.name.as_deref(), index + 1));
            help_tip(
                ui,
                &format!(
                    "Selected from node at ({},{},{}).",
                    sample.x, sample.y, sample.z
                ),
            );
            ui.same_line();
            if ui.small_button(format!("X##remove_logic_filter_type_{index}")) {
                remove_type = Some(index);
            }
            help_tip(ui, "Remove this part type from the visible set.");
        }
        if let Some(index) = remove_type {
            if let Ok(mut types) = SELECTED_TYPES.lock() {
                if index < types.len() {
                    types.remove(index);
                }
            }
        }
        ui.disabled(!self.enabled, || {
            let mode = PICK_MODE.load(Ordering::Acquire);
            let replace_label = if mode == PICK_REPLACE_TYPES {
                "Cancel Replace"
            } else {
                "Replace Types"
            };
            if ui.button(replace_label) {
                set_pick_mode(PICK_REPLACE_TYPES);
            }
            help_tip(
                ui,
                "Click, then pick a node. Existing visible types are replaced by that part type.",
            );
            ui.same_line();
            ui.disabled(selected_types.len() >= MAX_SELECTED_TYPES, || {
                let add_label = if mode == PICK_ADD_TYPE {
                    "Cancel Add"
                } else {
                    "+ Add Type"
                };
                if ui.button(add_label) {
                    set_pick_mode(PICK_ADD_TYPE);
                }
            });
            help_tip(
                ui,
                "Click, then pick a node to add its part type to the visible set.",
            );
        });

        ui.separator();
        let pinned_parts = PINNED_PARTS
            .lock()
            .map_or_else(|_| Vec::new(), |parts| parts.clone());
        ui.text(format!("Pinned Parts ({})", pinned_parts.len()));
        let mut remove_pin = None;
        for (index, part) in pinned_parts.iter().enumerate() {
            let sample = part.sample;
            ui.text(part_label(part.name.as_deref(), index + 1));
            help_tip(
                ui,
                &format!("Pinned node at ({},{},{}).", sample.x, sample.y, sample.z),
            );
            ui.same_line();
            if ui.small_button(format!("X##remove_logic_filter_pin_{index}")) {
                remove_pin = Some(index);
            }
            help_tip(ui, "Stop keeping this exact placed part visible.");
        }
        if let Some(index) = remove_pin {
            if let Ok(mut pinned) = PINNED_PARTS.lock() {
                if index < pinned.len() {
                    pinned.remove(index);
                }
            }
        }
        ui.disabled(
            !self.enabled || pinned_parts.len() >= MAX_PINNED_PARTS,
            || {
                let pin_label = if PICK_MODE.load(Ordering::Acquire) == PICK_PIN_PART {
                    "Cancel Pin"
                } else {
                    "+ Pin Part"
                };
                if ui.button(pin_label) {
                    set_pick_mode(PICK_PIN_PART);
                }
            },
        );
        help_tip(ui, "Click, then pick one exact placed part. All of its Logic nodes remain visible regardless of other filters.");

        ui.separator();
        ui.text("Connection State");
        let mut connectivity = CONNECTIVITY.load(Ordering::Acquire);
        ui.radio_button("Any", &mut connectivity, CONNECTIVITY_ANY);
        help_tip(ui, "Show nodes whether or not they currently have a wire.");
        ui.same_line();
        ui.radio_button("Connected", &mut connectivity, CONNECTIVITY_CONNECTED);
        help_tip(
            ui,
            "Show only nodes used by at least one current Logic connection.",
        );
        ui.same_line();
        ui.radio_button("Unconnected", &mut connectivity, CONNECTIVITY_UNCONNECTED);
        help_tip(
            ui,
            "Show only nodes that currently have no Logic connection.",
        );
        CONNECTIVITY.store(connectivity, Ordering::Release);
    }
}

impl TweakConfig for LogicNodeFilterTweak {
    const CONFIG_ID: &'static str = "logic_node_filter_tweak";
}

impl Tweak for LogicNodeFilterTweak {
    #[allow(clippy::too_many_lines)]
    fn new(builder: &mut crate::tweaks::TweakBuilder) -> anyhow::Result<Self> {
        builder.set_category(Some("Editor"));
        reset_session();
        ENABLED.store(false, Ordering::Release);
        WIRE_MODE.store(DEFAULT_WIRE_MODE, Ordering::Release);

        #[rustfmt::skip]
        let render_pattern = generate_aob_pattern![
            0x41, 0x8b, 0x4e, 0x34, 0x41, 0x8b, 0xd4, 0xd3, 0xe2,
            0x8d, 0x41, 0xfe, 0x83, 0xf8, 0x01, 0x0f, 0x97, 0xc0,
            0x23, 0xd3, 0x0f, 0x84, _, _, _, _,
            0x84, 0xc0, 0x0f, 0x84, _, _, _, _
        ];
        #[rustfmt::skip]
        let hit_pattern = generate_aob_pattern![
            0x44, 0x8b, 0x5e, 0x34, 0x41, 0x8b, 0xcb, 0x8b, 0xd7,
            0xd3, 0xe2, 0x41, 0x8d, 0x43, 0xfe, 0x83, 0xf8, 0x01,
            0x0f, 0x97, 0xc0, 0x23, 0xd3,
            0x0f, 0x84, _, _, _, _,
            0x84, 0xc0, 0x0f, 0x84, _, _, _, _
        ];
        #[rustfmt::skip]
        let main_wire_pattern = generate_aob_pattern![
            0x49, 0x8b, 0x87, 0x60, 0x0b, 0x00, 0x00,
            0x48, 0x85, 0xc0, 0x74, 0x0a,
            0x44, 0x3b, 0x70, 0x34,
            0x0f, 0x85, _, _, _, _
        ];
        #[rustfmt::skip]
        let wire_pattern = generate_aob_pattern![
            0x0f, 0x57, 0xc0, 0xf3, 0x0f, 0x2a, 0x02,
            0xf3, 0x41, 0x0f, 0x59, 0xc4, 0x0f, 0x5a, 0xe8,
            0x0f, 0x57, 0xc9, 0xf3, 0x0f, 0x2a, 0x4a, 0x04,
            0xf3, 0x41, 0x0f, 0x59, 0xcc, 0x0f, 0x5a, 0xd1
        ];
        let render_address = builder
            .region
            .scan_aob_single(&render_pattern)
            .context("finding Logic-node drawing gate")?;
        let hit_address = builder
            .region
            .scan_aob_single(&hit_pattern)
            .context("finding Logic-node click gate")?;
        let main_wire_address = builder
            .region
            .scan_aob_single(&main_wire_pattern)
            .context("finding main Logic-wire drawing gate")?;
        let wire_address = builder
            .region
            .scan_aob_single(&wire_pattern)
            .context("finding Logic-wire drawing gate")?;

        let render_hidden = node_gate_target(builder.region, render_address, RENDER_GATE_LENGTH)
            .context("validating Logic-node drawing branches")?;
        let hit_hidden = node_gate_target(builder.region, hit_address, HIT_GATE_LENGTH)
            .context("validating Logic-node click branches")?;
        let main_wire_hidden = branch_target(
            builder.region,
            main_wire_address + MAIN_WIRE_GATE_LENGTH - 6,
            &[0x0f, 0x85],
        )?;
        anyhow::ensure!(
            main_wire_hidden > main_wire_address + MAIN_WIRE_GATE_LENGTH,
            "invalid main wire continuation"
        );
        let wire_hidden = wire_gate_target(builder.region, wire_address)?;

        let render_bridge = ExecutableCode::new(&bridge_code(
            GateRegisters::Render,
            render_address + RENDER_GATE_LENGTH,
            render_hidden,
        ))?;
        let hit_bridge = ExecutableCode::new(&bridge_code(
            GateRegisters::HitTest,
            hit_address + HIT_GATE_LENGTH,
            hit_hidden,
        ))?;
        let main_wire_bridge = ExecutableCode::new(&main_wire_bridge_code(
            main_wire_address + MAIN_WIRE_GATE_LENGTH,
            main_wire_hidden,
        ))?;
        let wire_bridge = ExecutableCode::new(&wire_bridge_code(
            wire_address + WIRE_GATE_LENGTH,
            wire_hidden,
        ))?;
        let render_gate = Injection::new(
            render_address,
            gate_patch(render_bridge.address, RENDER_GATE_LENGTH),
        );
        let hit_gate = Injection::new(hit_address, gate_patch(hit_bridge.address, HIT_GATE_LENGTH));
        let main_wire_gate = Injection::new(
            main_wire_address,
            gate_patch(main_wire_bridge.address, MAIN_WIRE_GATE_LENGTH),
        );
        let wire_gate = Injection::new(
            wire_address,
            gate_patch(wire_bridge.address, WIRE_GATE_LENGTH),
        );

        // Finish gate validation before enabling the editor hook.
        let editor_logic_update_detour = install_editor_detour(builder)?;

        Ok(Self {
            editor_logic_update_detour,
            render_gate,
            hit_gate,
            main_wire_gate,
            wire_gate,
            _render_bridge: render_bridge,
            _hit_bridge: hit_bridge,
            _main_wire_bridge: main_wire_bridge,
            _wire_bridge: wire_bridge,
            enabled: false,
            window_open: false,
        })
    }

    fn uninit(&mut self) -> anyhow::Result<()> {
        self.set_window_open(false);
        let result = DetourUntyped::disable(&mut self.editor_logic_update_detour);
        reset_session();
        result
    }

    fn render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        let mut open = self.window_open;
        if ui.checkbox("Logic Filter", &mut open) {
            self.set_window_open(open);
        }
        help_tip(ui, "Open the Logic Filter.");
        Ok(())
    }

    fn constant_render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        let logic_active = logic_editor_active();
        if !logic_active {
            PICK_MODE.store(PICK_OFF, Ordering::Release);
            PEEK_ALL.store(false, Ordering::Release);
        }
        if logic_active && self.window_open {
            let mut open = true;
            ui.window("Logic Filter")
                .opened(&mut open)
                .position([520.0, 80.0], Condition::FirstUseEver)
                .size([420.0, 390.0], Condition::FirstUseEver)
                .size_constraints([340.0, 220.0], [720.0, 820.0])
                .build(|| self.render_filter_window_contents(ui));
            if !open {
                self.set_window_open(false);
            }
        } else {
            PEEK_ALL.store(false, Ordering::Release);
        }
        WINDOW_OPEN.store(self.window_open, Ordering::Release);

        let pick_mode = PICK_MODE.load(Ordering::Acquire);
        if self.enabled && logic_active && pick_mode != PICK_OFF {
            let display = ui.io().display_size;
            ui.window("##logic_filter_pick_status")
                .no_decoration()
                .no_inputs()
                .always_auto_resize(true)
                .save_settings(false)
                .position_pivot([0.0, 1.0])
                .position([12.0, display[1] - 12.0], Condition::Always)
                .build(|| {
                    let color = ui.push_style_color(StyleColor::Text, [1.0, 0.8, 0.25, 1.0]);
                    ui.text(pick_status(pick_mode));
                    color.end();
                });
        }
        Ok(())
    }

    fn is_visible(&self) -> bool {
        logic_editor_active()
    }

    fn reset_to_default(&mut self) {
        WIRE_MODE.store(DEFAULT_WIRE_MODE, Ordering::Release);
        self.set_window_open(false);
        reset_session();
    }

    fn reset_to_vanilla(&mut self) {
        WIRE_MODE.store(WIRES_ALL, Ordering::Release);
        self.set_window_open(false);
        reset_session();
    }

    fn load_config(&mut self, value: &toml::value::Table) -> anyhow::Result<()> {
        let connectivity = match value.get("connectivity").and_then(toml::Value::as_str) {
            Some("connected") => CONNECTIVITY_CONNECTED,
            Some("unconnected") => CONNECTIVITY_UNCONNECTED,
            _ => CONNECTIVITY_ANY,
        };
        let window_open = value
            .get("window_open")
            .and_then(toml::Value::as_bool)
            .or_else(|| value.get("enabled").and_then(toml::Value::as_bool))
            .unwrap_or(DEFAULT_ENABLED);
        let wire_mode = match value.get("wire_mode").and_then(toml::Value::as_str) {
            Some("all") => WIRES_ALL,
            Some("context") => WIRES_CONTEXT,
            _ => DEFAULT_WIRE_MODE,
        };
        CONNECTIVITY.store(connectivity, Ordering::Release);
        WIRE_MODE.store(wire_mode, Ordering::Release);
        self.set_window_open(window_open);
        Ok(())
    }

    fn save_config(&mut self) -> anyhow::Result<toml::value::Table> {
        let mut table = toml::value::Table::new();
        table.insert(
            "window_open".to_owned(),
            toml::Value::Boolean(self.window_open),
        );
        let connectivity = match CONNECTIVITY.load(Ordering::Acquire) {
            CONNECTIVITY_CONNECTED => "connected",
            CONNECTIVITY_UNCONNECTED => "unconnected",
            _ => "any",
        };
        table.insert(
            "connectivity".to_owned(),
            toml::Value::String(connectivity.to_owned()),
        );
        let wire_mode = match WIRE_MODE.load(Ordering::Acquire) {
            WIRES_ALL => "all",
            WIRES_CONTEXT => "context",
            _ => "filtered",
        };
        table.insert(
            "wire_mode".to_owned(),
            toml::Value::String(wire_mode.to_owned()),
        );
        Ok(table)
    }
}

impl Drop for LogicNodeFilterTweak {
    fn drop(&mut self) {
        self.set_window_open(false);
        reset_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_gate_matches_expected_logic_kinds() {
        assert!(native_visible(4, 1 << 4));
        assert!(!native_visible(4, 1 << 1));
        assert!(!native_visible(2, u32::MAX));
        assert!(!native_visible(3, u32::MAX));
    }

    #[test]
    fn unknown_connection_data_fails_open() {
        assert!(filtered_visibility(
            true,
            true,
            false,
            CONNECTIVITY_CONNECTED,
            None
        ));
        assert!(filtered_visibility(
            true,
            true,
            false,
            CONNECTIVITY_UNCONNECTED,
            None
        ));
        assert!(!filtered_visibility(
            true,
            false,
            false,
            CONNECTIVITY_ANY,
            None
        ));
    }

    #[test]
    fn connectivity_filters_have_opposite_results() {
        assert!(filtered_visibility(
            true,
            true,
            false,
            CONNECTIVITY_CONNECTED,
            Some(true)
        ));
        assert!(!filtered_visibility(
            true,
            true,
            false,
            CONNECTIVITY_CONNECTED,
            Some(false)
        ));
        assert!(filtered_visibility(
            true,
            true,
            false,
            CONNECTIVITY_UNCONNECTED,
            Some(false)
        ));
        assert!(!filtered_visibility(
            true,
            true,
            false,
            CONNECTIVITY_UNCONNECTED,
            Some(true)
        ));
    }

    #[test]
    fn pinned_part_overrides_type_and_connection_filters() {
        assert!(filtered_visibility(
            true,
            false,
            true,
            CONNECTIVITY_UNCONNECTED,
            Some(true)
        ));
        assert!(!filtered_visibility(
            false,
            true,
            true,
            CONNECTIVITY_ANY,
            None
        ));
    }

    #[test]
    fn wire_modes_follow_visible_endpoints_and_fail_open() {
        assert!(wire_visibility(WIRES_FILTERED, Some(true), Some(true)));
        assert!(!wire_visibility(WIRES_FILTERED, Some(true), Some(false)));
        assert!(wire_visibility(WIRES_CONTEXT, Some(true), Some(false)));
        assert!(!wire_visibility(WIRES_CONTEXT, Some(false), Some(false)));
        assert!(wire_visibility(WIRES_FILTERED, None, Some(false)));
        assert!(wire_visibility(WIRES_ALL, Some(false), Some(false)));
    }

    #[test]
    fn wire_mode_button_cycles_both_context_all() {
        assert_eq!(next_wire_mode(WIRES_FILTERED), WIRES_CONTEXT);
        assert_eq!(next_wire_mode(WIRES_CONTEXT), WIRES_ALL);
        assert_eq!(next_wire_mode(WIRES_ALL), WIRES_FILTERED);
    }

    #[test]
    fn relative_branches_handle_signed_offsets_and_overflow() {
        assert_eq!(relative_target(0x1000, 6, 0x120), Some(0x1126));
        assert_eq!(relative_target(0x1000, 5, -0x105), Some(0xf00));
        assert_eq!(relative_target(usize::MAX, 6, 0), None);
        assert_eq!(relative_target(0, 5, -6), None);
    }

    #[test]
    fn node_branches_follow_changed_distances_and_reject_inconsistent_targets() {
        let mut code = [0_u8; 256];
        let address = code.as_ptr() as usize;
        let region =
            memory_rs::internal::memory_region::MemoryRegion::new(address, code.len(), true)
                .unwrap();
        for length in [RENDER_GATE_LENGTH, HIT_GATE_LENGTH] {
            for target in [128, 192] {
                for offset in [length - 14, length - 6] {
                    code[offset..offset + 2].copy_from_slice(&[0x0f, 0x84]);
                    let displacement = i32::try_from(target - offset - 6).unwrap();
                    code[offset + 2..offset + 6].copy_from_slice(&displacement.to_le_bytes());
                }
                assert_eq!(
                    node_gate_target(&region, address, length).unwrap(),
                    address + target
                );
            }
            code[length - 4] += 1;
            assert!(node_gate_target(&region, address, length).is_err());
            code[length - 6] = 0x90;
            assert!(node_gate_target(&region, address, length).is_err());
        }
    }

    #[test]
    fn native_branches_reject_out_of_region_targets() {
        let mut code = [0_u8; 32];
        code[..2].copy_from_slice(&[0x0f, 0x85]);
        code[2..6].copy_from_slice(&100_i32.to_le_bytes());
        let address = code.as_ptr() as usize;
        let region =
            memory_rs::internal::memory_region::MemoryRegion::new(address, code.len(), true)
                .unwrap();
        assert!(branch_target(&region, address, &[0x0f, 0x85]).is_err());
        code[2..6].copy_from_slice(&(-100_i32).to_le_bytes());
        assert!(branch_target(&region, address, &[0x0f, 0x85]).is_err());
        assert!(branch_target(&region, address + 30, &[0xe9]).is_err());
    }

    #[test]
    fn native_patch_is_an_absolute_jump_with_exact_gate_size() {
        let patch = gate_patch(0x1122_3344_5566_7788, RENDER_GATE_LENGTH);
        assert_eq!(patch.len(), RENDER_GATE_LENGTH);
        assert_eq!(&patch[..6], &[0xff, 0x25, 0, 0, 0, 0]);
        assert_eq!(&patch[6..14], &0x1122_3344_5566_7788_usize.to_le_bytes());
        assert!(patch[14..].iter().all(|byte| *byte == 0x90));
    }

    #[test]
    fn wire_patch_preserves_exact_overwritten_native_instructions() {
        assert_eq!(WIRE_GATE_ORIGINAL.len(), WIRE_GATE_LENGTH);
        assert_eq!(
            WIRE_GATE_ORIGINAL,
            [
                0x0f, 0x57, 0xc0, 0xf3, 0x0f, 0x2a, 0x02, 0xf3, 0x41, 0x0f, 0x59, 0xc4, 0x0f, 0x5a,
                0xe8, 0x0f, 0x57, 0xc9,
            ]
        );
    }

    #[test]
    fn port_transform_accepts_axis_permutations_only() {
        let origin = VoxelPosition { x: 5, y: -2, z: 8 };
        let local = VoxelPosition { x: 2, y: 3, z: -4 };
        let identity = [1, 0, 0, 0, 1, 0, 0, 0, 1];
        assert_eq!(
            transform_port(origin, identity, local),
            Some(VoxelPosition { x: 7, y: 1, z: 4 })
        );
        assert_eq!(transform_port(origin, [0; 9], local), None);
    }

    #[test]
    fn input_state_signature_preserves_signed_bit_patterns() {
        assert_ne!(input_state_signature(-1, 0), input_state_signature(0, -1));
        assert_eq!(input_state_signature(-1, -1), u64::MAX);
    }

    #[test]
    fn mirrored_variants_share_the_game_eyedropper_component_type() {
        let component_type_marker = Box::new(0_u8);
        let stable_type = std::ptr::from_ref(component_type_marker.as_ref()).addr();
        let first_variant = Box::new([stable_type]);
        let second_variant = Box::new([stable_type]);
        let mut first_component = Box::new([0_u8; 0x60]);
        let mut second_component = Box::new([0_u8; 0x60]);
        first_component[COMPONENT_VARIANT_OFFSET..COMPONENT_VARIANT_OFFSET + 8]
            .copy_from_slice(&(first_variant.as_ptr().addr()).to_le_bytes());
        second_component[COMPONENT_VARIANT_OFFSET..COMPONENT_VARIANT_OFFSET + 8]
            .copy_from_slice(&(second_variant.as_ptr().addr()).to_le_bytes());

        assert_ne!(first_variant.as_ptr(), second_variant.as_ptr());
        assert_eq!(
            unsafe { component_type(first_component.as_ptr()) },
            unsafe { component_type(second_component.as_ptr()) }
        );
        assert_eq!(
            unsafe { component_type(first_component.as_ptr()) },
            Some(stable_type)
        );
    }

    #[test]
    fn game_string_header_accepts_a_bounded_player_facing_name() {
        let mut header = [0_u8; 16];
        header[0..8].copy_from_slice(&0x12345_u64.to_le_bytes());
        header[8..12].copy_from_slice(&25_u32.to_le_bytes());
        header[12..16].copy_from_slice(&32_u32.to_le_bytes());
        assert_eq!(game_string_parts(&header), Some((0x12345, 25)));
    }

    #[test]
    fn game_string_header_rejects_untrusted_lengths_and_pointers() {
        let mut header = [0_u8; 16];
        header[0..8].copy_from_slice(&1_u64.to_le_bytes());
        header[8..12].copy_from_slice(&25_u32.to_le_bytes());
        header[12..16].copy_from_slice(&25_u32.to_le_bytes());
        assert_eq!(game_string_parts(&header), None);

        header[0..8].copy_from_slice(&0x12345_u64.to_le_bytes());
        header[8..12].copy_from_slice(&97_u32.to_le_bytes());
        assert_eq!(game_string_parts(&header), None);
    }

    #[test]
    fn component_name_decoder_rejects_control_characters() {
        assert_eq!(
            decode_component_name(b"Small Spotlight (Mounted)", 25).as_deref(),
            Some("Small Spotlight (Mounted)")
        );
        assert_eq!(decode_component_name(b"Bad\nName", 8), None);
    }
}
