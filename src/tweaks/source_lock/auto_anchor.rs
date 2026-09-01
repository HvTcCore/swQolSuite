//! Automatic anchor discovery. New game-memory reads are fallible copies, and
//! no unverified virtual functions are called. Layout evidence is documented in
//! docs/connection-history.md; an unrecognized executable disables discovery.

use std::collections::{HashMap, HashSet};

use hudhook::windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use hudhook::windows::Win32::System::Threading::GetCurrentProcess;
use serde::{Deserialize, Serialize};

use super::{NodeSelectionData, PinnedSource, VoxelPosition};

const MAX_NETWORK_NODES: usize = 4096;
const MAX_GROUPS: usize = 1024;
const MAX_DEFINITION_NODES: usize = 256;
const NODE_SIZE: usize = 0x40;
const ELECTRIC_VTABLE_RVA: usize = 0xb824d8;
const CONNECTOR_VTABLE_RVA: usize = 0xb51958;
const DEFINITION_OFFSET: usize = 0x58;
const DEFINITION_NODES_OFFSET: usize = 0x78;
const ELECTRIC_SUBTYPE_OFFSET: usize = 0x1418;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    CircuitBreaker,
    Relay,
    Connector,
    Generator,
    Battery,
}

impl Kind {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::CircuitBreaker => "Circuit Breaker",
            Self::Relay => "Relay / Solenoid",
            Self::Connector => "Connector",
            Self::Generator => "Generator",
            Self::Battery => "Battery",
        }
    }

    const fn priority(self) -> u8 {
        match self {
            Self::CircuitBreaker | Self::Relay => 0,
            Self::Connector => 1,
            Self::Generator => 2,
            Self::Battery => 3,
        }
    }
}

#[allow(clippy::struct_excessive_bools)] // Independent user-selectable filters.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub(super) struct Options {
    pub enabled: bool,
    pub circuit_breakers: bool,
    pub relays: bool,
    pub connectors: bool,
    pub generators: bool,
    pub batteries: bool,
}

impl Options {
    pub(super) const DEFAULT: Self = Self {
        enabled: true,
        circuit_breakers: true,
        relays: true,
        connectors: true,
        generators: true,
        batteries: false,
    };

    pub(super) const fn should_scan(self) -> bool {
        self.enabled
            && (self.circuit_breakers
                || self.relays
                || self.connectors
                || self.generators
                || self.batteries)
    }

    fn includes(self, kind: Kind) -> bool {
        self.enabled
            && match kind {
                Kind::CircuitBreaker => self.circuit_breakers,
                Kind::Relay => self.relays,
                Kind::Connector => self.connectors,
                Kind::Generator => self.generators,
                Kind::Battery => self.batteries,
            }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone, Copy)]
pub(super) struct Layout {
    electric_vtable: usize,
    connector_vtable: usize,
    code_start: usize,
    code_end: usize,
}

#[derive(Clone, Copy)]
pub(super) struct Candidate {
    pub source: PinnedSource,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScanError {
    UnsupportedLayout,
    UnreadableData,
    LimitExceeded,
    InvalidTransform,
    ChangedComponent,
    DuplicatePort,
}

impl ScanError {
    pub(super) const fn message(self) -> &'static str {
        match self {
            Self::UnsupportedLayout => "automatic discovery is unavailable for this game build",
            Self::UnreadableData => "component or connection data could not be read safely",
            Self::LimitExceeded => "automatic discovery safety limit exceeded",
            Self::InvalidTransform => "component port transform could not be verified",
            Self::ChangedComponent => "a component moved, changed, or disappeared",
            Self::DuplicatePort => "more than one electrical port occupies the same location",
        }
    }
}

pub(super) fn read_bytes<const N: usize>(address: usize) -> Result<[u8; N], ScanError> {
    let end = address.checked_add(N).ok_or(ScanError::UnreadableData)?;
    if address < 0x1_0000 || end > 0x0000_7fff_ffff_ffff {
        return Err(ScanError::UnreadableData);
    }
    let mut bytes = [0_u8; N];
    let mut copied = 0;
    // ReadProcessMemory fails on inaccessible pages instead of dereferencing a
    // guessed pointer in Rust. The destination is always our own sized buffer.
    unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const _,
            bytes.as_mut_ptr().cast(),
            N,
            Some(&raw mut copied),
        )
    }
    .map_err(|_| ScanError::UnreadableData)?;
    if copied != N {
        return Err(ScanError::UnreadableData);
    }
    Ok(bytes)
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, ScanError> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or(ScanError::UnreadableData)?;
    Ok(u32::from_le_bytes(
        value.try_into().map_err(|_| ScanError::UnreadableData)?,
    ))
}

fn i32_at(bytes: &[u8], offset: usize) -> Result<i32, ScanError> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or(ScanError::UnreadableData)?;
    Ok(i32::from_le_bytes(
        value.try_into().map_err(|_| ScanError::UnreadableData)?,
    ))
}

fn pointer_at(bytes: &[u8], offset: usize) -> Result<usize, ScanError> {
    let value = bytes
        .get(offset..offset + 8)
        .ok_or(ScanError::UnreadableData)?;
    let pointer = u64::from_le_bytes(value.try_into().map_err(|_| ScanError::UnreadableData)?);
    usize::try_from(pointer).map_err(|_| ScanError::UnreadableData)
}

fn position_at(bytes: &[u8], offset: usize) -> Result<VoxelPosition, ScanError> {
    Ok(VoxelPosition {
        x: i32_at(bytes, offset)?,
        y: i32_at(bytes, offset + 4)?,
        z: i32_at(bytes, offset + 8)?,
    })
}

fn offset_address(base: usize, offset: usize) -> Result<usize, ScanError> {
    base.checked_add(offset).ok_or(ScanError::UnreadableData)
}

/// Fail closed if any of the independent layout fingerprints differs.
pub(super) fn detect_layout(base: usize) -> Option<Layout> {
    if read_bytes::<16>(base.checked_add(0x7f141c)?).ok()?
        != [
            0x41, 0x0f, 0x10, 0x47, 0x18, 0x0f, 0x11, 0x44, 0x24, 0x70, 0xf2, 0x45, 0x0f, 0x10,
            0x5f, 0x28,
        ]
        || read_bytes::<17>(base.checked_add(0x326fef)?).ok()?
            != [
                0x48, 0x8b, 0x41, 0x58, 0x45, 0x33, 0xc0, 0x4c, 0x8b, 0xd2, 0x44, 0x8b, 0x98, 0x88,
                0x00, 0x00, 0x00,
            ]
        || read_bytes::<11>(base.checked_add(0x40360d)?).ok()?
            != [
                0x48, 0x8b, 0x43, 0x58, 0x83, 0xb8, 0x18, 0x14, 0x00, 0x00, 0x03,
            ]
    {
        return None;
    }
    let layout = Layout {
        electric_vtable: base.checked_add(ELECTRIC_VTABLE_RVA)?,
        connector_vtable: base.checked_add(CONNECTOR_VTABLE_RVA)?,
        code_start: base.checked_add(0x1000)?,
        code_end: base.checked_add(0xa934cc)?,
    };
    for vtable in [layout.electric_vtable, layout.connector_vtable] {
        if pointer_at(&read_bytes::<8>(vtable.checked_add(8)?).ok()?, 0).ok()?
            != base.checked_add(0x326d60)?
            || pointer_at(&read_bytes::<8>(vtable.checked_add(0x120)?).ok()?, 0).ok()?
                != base.checked_add(0x8fd10)?
        {
            return None;
        }
    }
    Some(layout)
}

fn ring_addresses(header: &[u8; 20], stride: usize, limit: usize) -> Result<Vec<usize>, ScanError> {
    let data = pointer_at(header, 0)?;
    let capacity = u32_at(header, 8)? as usize;
    let start = u32_at(header, 12)? as usize;
    let length = u32_at(header, 16)? as usize;
    if length > limit || capacity > 1_000_000 {
        return Err(ScanError::LimitExceeded);
    }
    if length == 0 {
        return Ok(Vec::new());
    }
    if data == 0 || capacity == 0 || length > capacity || start >= capacity {
        return Err(ScanError::UnreadableData);
    }
    (0..length)
        .map(|index| {
            let offset = ((start + index) % capacity)
                .checked_mul(stride)
                .ok_or(ScanError::UnreadableData)?;
            offset_address(data, offset)
        })
        .collect()
}

fn read_ring(address: usize, stride: usize, limit: usize) -> Result<Vec<usize>, ScanError> {
    ring_addresses(&read_bytes::<20>(address)?, stride, limit)
}

/// Matches the integer, column-major port transform in the game's Logic picker.
pub(super) fn transform_port(
    origin: VoxelPosition,
    matrix: [i32; 9],
    local: VoxelPosition,
) -> Result<VoxelPosition, ScanError> {
    // Placed voxel components use signed axis permutations, not arbitrary
    // scaling or shearing. Reject a changed layout before inventing a port.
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
                return Err(ScanError::InvalidTransform);
            }
        }
    }
    let local = [local.x, local.y, local.z];
    let origin = [origin.x, origin.y, origin.z];
    let mut result = [0_i32; 3];
    for row in 0..3 {
        let mut value = i64::from(origin[row]);
        for column in 0..3 {
            let product = i64::from(matrix[column * 3 + row]) * i64::from(local[column]);
            value = value
                .checked_add(product)
                .ok_or(ScanError::InvalidTransform)?;
        }
        result[row] = i32::try_from(value).map_err(|_| ScanError::InvalidTransform)?;
    }
    Ok(VoxelPosition { x: result[0], y: result[1], z: result[2] })
}

fn electric_kind(subtype: u32) -> Option<Kind> {
    match subtype {
        1 => Some(Kind::Generator),
        2 => Some(Kind::Battery),
        3 => Some(Kind::CircuitBreaker),
        4 => Some(Kind::Relay),
        // Chargers, consumers, and unknown/modded subtypes are not guessed.
        _ => None,
    }
}

fn classify_component(header: &[u8; 0x60], layout: Layout) -> Result<Option<Kind>, ScanError> {
    let vtable = pointer_at(header, 0)?;
    if vtable == layout.connector_vtable {
        return Ok(Some(Kind::Connector));
    }
    if vtable != layout.electric_vtable {
        return Ok(None);
    }
    let definition = pointer_at(header, DEFINITION_OFFSET)?;
    let subtype = read_bytes::<4>(offset_address(definition, ELECTRIC_SUBTYPE_OFFSET)?)?;
    Ok(electric_kind(u32_at(&subtype, 0)?))
}

fn component_ports(
    component: usize,
    header: &[u8; 0x60],
    vehicle: usize,
    groups: &HashSet<usize>,
) -> Result<Vec<PinnedSource>, ScanError> {
    let definition = pointer_at(header, DEFINITION_OFFSET)?;
    typed_component_ports(
        component,
        header,
        vehicle,
        groups,
        super::ELECTRIC_LOGIC_TYPE,
        offset_address(definition, DEFINITION_NODES_OFFSET)?,
    )
}

fn typed_component_ports(
    component: usize,
    header: &[u8; 0x60],
    vehicle: usize,
    groups: &HashSet<usize>,
    kind: i32,
    nodes_ring: usize,
) -> Result<Vec<PinnedSource>, ScanError> {
    let origin = position_at(header, 0x18)?;
    let group = pointer_at(header, 0x28)?;
    if !groups.contains(&group) {
        return Err(ScanError::ChangedComponent);
    }
    let mut matrix = [0_i32; 9];
    for (index, element) in matrix.iter_mut().enumerate() {
        *element = i32_at(header, 0x30 + index * 4)?;
    }
    let nodes = read_ring(nodes_ring, NODE_SIZE, MAX_DEFINITION_NODES)?;
    let mut sources = Vec::new();
    let mut positions = HashSet::new();
    for node in nodes {
        let bytes = read_bytes::<NODE_SIZE>(node)?;
        if i32_at(&bytes, 0x34)? != kind {
            continue;
        }
        let position = transform_port(origin, matrix, position_at(&bytes, 0x20)?)?;
        if !positions.insert(position) {
            return Err(ScanError::DuplicatePort);
        }
        sources.push(PinnedSource {
            node,
            vehicle,
            component,
            data: NodeSelectionData {
                voxel_position: position,
                component_group: i32_at(header, 0x24)?,
                component: group,
            },
        });
    }
    Ok(sources)
}

/// All vehicle-Logic kinds, including rope (8). The picker at 0x7f13b0
/// uses static definition+0x78, or microprocessor+0x2d0 when slot 0x120
/// returns `this`. We reproduce those reads; never call an unknown getter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LogicPort {
    pub port: VerifiedPort,
    pub kind: i32,
    mode: i32,
    node_metadata: [u8; 0x20],
}

pub(super) fn inspect_logic_ports(
    layout: Layout,
    vehicle: usize,
    endpoints: &[(VoxelPosition, i32)],
    mut lookup: impl FnMut(VoxelPosition) -> usize,
) -> Result<Vec<LogicPort>, ScanError> {
    if endpoints.len() > 8192 {
        return Err(ScanError::LimitExceeded);
    }
    let base = layout.code_start - 0x1000;
    let mut groups = HashSet::new();
    for entry in read_ring(vehicle, 8, MAX_GROUPS)? {
        groups.insert(pointer_at(&read_bytes::<8>(entry)?, 0)?);
    }
    let mut result = Vec::new();
    let mut cache = HashMap::new();
    for &(position, kind) in endpoints {
        if !(0..=8).contains(&kind) {
            return Err(ScanError::UnsupportedLayout);
        }
        let component = lookup(position);
        if component == 0 {
            return Err(ScanError::ChangedComponent);
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry((component, kind)) {
            let header = read_bytes::<0x60>(component)?;
            let vtable = pointer_at(&header, 0)?;
            if pointer_at(&read_bytes::<8>(offset_address(vtable, 8)?)?, 0)? != base + 0x326d60 {
                return Err(ScanError::UnsupportedLayout);
            }
            let getter = pointer_at(&read_bytes::<8>(offset_address(vtable, 0x120)?)?, 0)?;
            let definition = pointer_at(&header, 0x58)?;
            let nodes_ring = logic_nodes_ring(base, vtable, getter, component, definition)?;
            let callback = pointer_at(&read_bytes::<8>(offset_address(vtable, 0x200)?)?, 0)?;
            if !(layout.code_start..layout.code_end).contains(&callback) {
                return Err(ScanError::UnsupportedLayout);
            }
            let mut rotation = [0; 9];
            for (axis, item) in rotation.iter_mut().enumerate() {
                *item = i32_at(&header, 0x30 + axis * 4)?;
            }
            let mut ports = Vec::new();
            for source in
                typed_component_ports(component, &header, vehicle, &groups, kind, nodes_ring)?
            {
                let bytes = read_bytes::<0x40>(source.node)?;
                ports.push(LogicPort {
                    port: VerifiedPort {
                        source,
                        local_position: position_at(&bytes, 0x20)?,
                        callback,
                        definition,
                        rotation,
                        vtable,
                    },
                    kind,
                    mode: i32_at(&bytes, 0x30)?,
                    node_metadata: bytes[0x20..0x40]
                        .try_into()
                        .map_err(|_| ScanError::UnreadableData)?,
                });
            }
            entry.insert(ports);
        }
        result.push(
            cache[&(component, kind)]
                .iter()
                .find(|port| port.port.source.data.voxel_position == position)
                .cloned()
                .ok_or(ScanError::ChangedComponent)?,
        );
    }
    Ok(result)
}

fn logic_nodes_ring(
    base: usize,
    vtable: usize,
    getter: usize,
    component: usize,
    definition: usize,
) -> Result<usize, ScanError> {
    if getter == base + 0x8fd10 {
        offset_address(definition, 0x78)
    } else if getter == base + 0xcb6a0 && vtable == base + 0xb860d8 {
        offset_address(component, 0x2d0)
    } else {
        Err(ScanError::UnsupportedLayout)
    }
}

/// Keep every top-priority candidate. Callers must not break a tie by distance,
/// iteration order, or direction of a wire drag.
fn best_candidates(candidates: Vec<Candidate>, options: Options) -> Vec<Candidate> {
    let best = candidates
        .iter()
        .filter(|candidate| options.includes(candidate.kind))
        .map(|candidate| candidate.kind.priority())
        .min();
    candidates
        .into_iter()
        .filter(|candidate| {
            options.includes(candidate.kind) && Some(candidate.kind.priority()) == best
        })
        .collect()
}

pub(super) fn scan_network(
    layout: Layout,
    vehicle: usize,
    reachable: &HashMap<VoxelPosition, u32>,
    options: Options,
    mut lookup: impl FnMut(VoxelPosition) -> usize,
) -> Result<Vec<Candidate>, ScanError> {
    if !options.should_scan() {
        return Ok(Vec::new());
    }
    if reachable.len() > MAX_NETWORK_NODES {
        return Err(ScanError::LimitExceeded);
    }
    let mut groups = HashSet::new();
    for entry in read_ring(vehicle, 8, MAX_GROUPS)? {
        groups.insert(pointer_at(&read_bytes::<8>(entry)?, 0)?);
    }
    let mut seen_components = HashSet::new();
    let mut seen_ports = HashSet::new();
    let mut candidates = Vec::new();
    for &position in reachable.keys() {
        let component = lookup(position);
        if component == 0 {
            return Err(ScanError::ChangedComponent);
        }
        if !seen_components.insert(component) {
            continue;
        }
        let header = read_bytes::<0x60>(component)?;
        let Some(kind) = classify_component(&header, layout)? else {
            continue;
        };
        if !options.includes(kind) {
            continue;
        }
        for source in component_ports(component, &header, vehicle, &groups)? {
            let port = source.data.voxel_position;
            // Electrical A and B stay distinct: only actual wires form edges.
            // Merely sharing a physical component does not join their grids.
            if !reachable.contains_key(&port) {
                continue;
            }
            if lookup(port) != component {
                return Err(ScanError::ChangedComponent);
            }
            if !seen_ports.insert(port) {
                return Err(ScanError::DuplicatePort);
            }
            candidates.push(Candidate { source, kind });
        }
    }
    Ok(best_candidates(candidates, options))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VerifiedPort {
    pub source: PinnedSource,
    pub local_position: VoxelPosition,
    pub callback: usize,
    definition: usize,
    rotation: [i32; 9],
    vtable: usize,
}

/// The bulk operation needs every endpoint, including consumers such as lights.
/// Accept only the verified static-definition layout; dynamic custom-node
/// components are refused rather than partially processing their grid.
pub(super) fn inspect_network_ports(
    layout: Layout,
    vehicle: usize,
    positions: &[VoxelPosition],
    mut lookup: impl FnMut(VoxelPosition) -> usize,
) -> Result<Vec<VerifiedPort>, ScanError> {
    let mut groups = HashSet::new();
    for entry in read_ring(vehicle, 8, MAX_GROUPS)? {
        groups.insert(pointer_at(&read_bytes::<8>(entry)?, 0)?);
    }
    let expected_setter = pointer_at(&read_bytes::<8>(layout.electric_vtable + 8)?, 0)?;
    let static_node_getter = pointer_at(&read_bytes::<8>(layout.electric_vtable + 0x120)?, 0)?;
    let mut verified = Vec::new();
    let mut cache = HashMap::new();
    for &position in positions {
        let component = lookup(position);
        if component == 0 {
            return Err(ScanError::ChangedComponent);
        }
        if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(component) {
            let header = read_bytes::<0x60>(component)?;
            let vtable = pointer_at(&header, 0)?;
            if pointer_at(&read_bytes::<8>(offset_address(vtable, 8)?)?, 0)? != expected_setter
                || pointer_at(&read_bytes::<8>(offset_address(vtable, 0x120)?)?, 0)?
                    != static_node_getter
            {
                return Err(ScanError::UnsupportedLayout);
            }
            let callback = pointer_at(&read_bytes::<8>(offset_address(vtable, 0x200)?)?, 0)?;
            if !(layout.code_start..layout.code_end).contains(&callback) {
                return Err(ScanError::UnsupportedLayout);
            }
            read_bytes::<1>(callback)?;
            let ports = component_ports(component, &header, vehicle, &groups)?;
            let mut rotation = [0; 9];
            for (axis, item) in rotation.iter_mut().enumerate() {
                *item = i32_at(&header, 0x30 + 4 * axis)?;
            }
            entry.insert((
                ports,
                vtable,
                callback,
                pointer_at(&header, 0x58)?,
                rotation,
            ));
        }
        let (ports, vtable, callback, definition, rotation) = &cache[&component];
        let source = ports
            .iter()
            .find(|source| source.data.voxel_position == position)
            .copied()
            .ok_or(ScanError::ChangedComponent)?;
        let local_position = position_at(&read_bytes::<0x40>(source.node)?, 0x20)?;
        verified.push(VerifiedPort {
            source,
            local_position,
            callback: *callback,
            definition: *definition,
            rotation: *rotation,
            vtable: *vtable,
        });
    }
    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: VoxelPosition = VoxelPosition { x: -6, y: 2, z: 5 };
    const IDENTITY: [i32; 9] = [1, 0, 0, 0, 1, 0, 0, 0, 1];
    const MOCK_LAYOUT: Layout = Layout {
        electric_vtable: 0x10000,
        connector_vtable: 0x20000,
        code_start: 0,
        code_end: usize::MAX,
    };
    const MOCK_GROUP: usize = 0x1234_5000;

    struct MockComponent {
        header: Box<[u8; 0x60]>,
        _definition: Box<[u8; 0x1420]>,
        nodes: Vec<[u8; NODE_SIZE]>,
        positions: Vec<VoxelPosition>,
    }

    fn put_position(bytes: &mut [u8], offset: usize, position: VoxelPosition) {
        for (axis, value) in [position.x, position.y, position.z].into_iter().enumerate() {
            bytes[offset + axis * 4..offset + axis * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
    }

    fn put_ring(bytes: &mut [u8], offset: usize, data: usize, length: u32) {
        bytes[offset..offset + 8].copy_from_slice(&data.to_le_bytes());
        bytes[offset + 8..offset + 12].copy_from_slice(&length.to_le_bytes());
        bytes[offset + 16..offset + 20].copy_from_slice(&length.to_le_bytes());
    }

    impl MockComponent {
        fn new(origin: VoxelPosition, subtype: u32, ports: &[(VoxelPosition, i32)]) -> Self {
            let mut nodes = Vec::new();
            let mut positions = Vec::new();
            for &(local, logic_type) in ports {
                let mut node = [0; NODE_SIZE];
                put_position(&mut node, 0x20, local);
                node[0x34..0x38].copy_from_slice(&logic_type.to_le_bytes());
                nodes.push(node);
                positions.push(transform_port(origin, IDENTITY, local).unwrap());
            }
            let mut definition = Box::new([0; 0x1420]);
            put_ring(
                &mut definition[..],
                0x78,
                nodes.as_ptr().addr(),
                u32::try_from(nodes.len()).unwrap(),
            );
            definition[0x1418..0x141c].copy_from_slice(&subtype.to_le_bytes());
            let mut header = Box::new([0; 0x60]);
            header[..8].copy_from_slice(&MOCK_LAYOUT.electric_vtable.to_le_bytes());
            header[0x58..0x60].copy_from_slice(&definition.as_ptr().addr().to_le_bytes());
            put_position(&mut header[..], 0x18, origin);
            header[0x24..0x28].copy_from_slice(&7_i32.to_le_bytes());
            header[0x28..0x30].copy_from_slice(&MOCK_GROUP.to_le_bytes());
            for (index, value) in IDENTITY.into_iter().enumerate() {
                header[0x30 + index * 4..0x34 + index * 4].copy_from_slice(&value.to_le_bytes());
            }
            Self { header, _definition: definition, nodes, positions }
        }
    }

    struct MockVehicle {
        header: Box<[u8; 20]>,
        _groups: Box<[usize; 1]>,
        components: Vec<MockComponent>,
    }

    impl MockVehicle {
        fn new(components: Vec<MockComponent>) -> Self {
            let groups = Box::new([MOCK_GROUP]);
            let mut header = Box::new([0; 20]);
            put_ring(&mut header[..], 0, groups.as_ptr().addr(), 1);
            Self { header, _groups: groups, components }
        }

        fn scan(
            &self,
            start: VoxelPosition,
            edges: &[(VoxelPosition, VoxelPosition)],
        ) -> Result<Vec<Candidate>, ScanError> {
            let reachable = super::super::grid_distances(start, edges);
            scan_network(
                MOCK_LAYOUT,
                self.header.as_ptr().addr(),
                &reachable,
                Options::DEFAULT,
                |position| {
                    self.components
                        .iter()
                        .find(|component| component.positions.contains(&position))
                        .map_or(0, |component| component.header.as_ptr().addr())
                },
            )
        }
    }

    #[test]
    fn discovery_follows_existing_wires_and_preserves_exact_port_metadata() {
        let zero = VoxelPosition { x: 0, y: 0, z: 0 };
        let second = VoxelPosition { x: 0, y: 1, z: 0 };
        let light = VoxelPosition { x: -8, y: 2, z: 5 };
        let vehicle = MockVehicle::new(vec![
            MockComponent::new(ORIGIN, 3, &[(zero, 4), (second, 4), (zero, 1)]),
            MockComponent::new(light, 0, &[(zero, 4)]),
        ]);
        for start in [ORIGIN, light] {
            let anchors = vehicle.scan(start, &[(ORIGIN, light)]).unwrap();
            assert_eq!(anchors.len(), 1);
            let anchor = anchors[0];
            assert_eq!(anchor.kind, Kind::CircuitBreaker);
            assert_eq!(anchor.source.data.voxel_position, ORIGIN);
            assert_eq!(anchor.source.data.component_group, 7);
            assert_eq!(anchor.source.data.component, MOCK_GROUP);
            assert_eq!(
                anchor.source.component,
                vehicle.components[0].header.as_ptr().addr()
            );
            assert_eq!(
                anchor.source.node,
                vehicle.components[0].nodes.as_ptr().addr()
            );
            assert_eq!(anchor.source.vehicle, vehicle.header.as_ptr().addr());
        }
        // The other terminal is not pulled into this network just because it
        // belongs to the same physical breaker. Shared-coordinate logic is ignored.
        let other_port = vehicle.components[0].positions[1];
        let anchors = vehicle.scan(other_port, &[(ORIGIN, light)]).unwrap();
        assert_eq!(anchors.len(), 1);
        assert_eq!(anchors[0].source.data.voxel_position, other_port);
        assert_eq!(
            anchors[0].source.node,
            vehicle.components[0].nodes.as_ptr().addr() + NODE_SIZE
        );
    }

    #[test]
    fn both_switch_ports_wired_together_are_ambiguous() {
        let vehicle = MockVehicle::new(vec![MockComponent::new(
            ORIGIN,
            4,
            &[
                (VoxelPosition { x: 0, y: 0, z: 0 }, 4),
                (VoxelPosition { x: 0, y: 1, z: 0 }, 4),
            ],
        )]);
        let other = vehicle.components[0].positions[1];
        assert_eq!(vehicle.scan(ORIGIN, &[(ORIGIN, other)]).unwrap().len(), 2);
    }

    #[test]
    fn shared_definitions_do_not_collapse_two_placed_breakers() {
        let zero = VoxelPosition { x: 0, y: 0, z: 0 };
        let other = VoxelPosition { x: -10, y: 2, z: 5 };
        let first = MockComponent::new(ORIGIN, 3, &[(zero, 4)]);
        let mut second = MockComponent::new(other, 3, &[(zero, 4)]);
        second.header[0x58..0x60].copy_from_slice(&first.header[0x58..0x60]);
        let vehicle = MockVehicle::new(vec![first, second]);
        let anchors = vehicle.scan(ORIGIN, &[(ORIGIN, other)]).unwrap();
        assert_eq!(anchors.len(), 2);
        assert_ne!(anchors[0].source.component, anchors[1].source.component);
        assert_eq!(anchors[0].source.node, anchors[1].source.node);
    }

    #[test]
    fn discovery_fails_closed_on_missing_or_wrong_group_components() {
        let missing = MockVehicle::new(Vec::new());
        assert_eq!(
            missing.scan(ORIGIN, &[]).err(),
            Some(ScanError::ChangedComponent)
        );
        let mut component =
            MockComponent::new(ORIGIN, 3, &[(VoxelPosition { x: 0, y: 0, z: 0 }, 4)]);
        component.header[0x28..0x30].fill(0);
        assert_eq!(
            MockVehicle::new(vec![component]).scan(ORIGIN, &[]).err(),
            Some(ScanError::ChangedComponent)
        );
    }

    #[test]
    fn duplicate_electric_ports_and_invalid_transforms_are_rejected() {
        let zero = VoxelPosition { x: 0, y: 0, z: 0 };
        let component = MockComponent::new(ORIGIN, 3, &[(zero, 4), (zero, 4)]);
        assert_eq!(
            MockVehicle::new(vec![component]).scan(ORIGIN, &[]).err(),
            Some(ScanError::DuplicatePort)
        );
        assert_eq!(
            transform_port(ORIGIN, [0; 9], zero),
            Err(ScanError::InvalidTransform)
        );
        assert_eq!(
            transform_port(ORIGIN, [2; 9], zero),
            Err(ScanError::InvalidTransform)
        );
    }

    #[test]
    fn electrical_connectors_are_classified_but_non_electrical_ones_are_not_anchors() {
        let zero = VoxelPosition { x: 0, y: 0, z: 0 };
        for logic_type in [4, 1] {
            let mut connector = MockComponent::new(ORIGIN, 0, &[(zero, logic_type)]);
            connector.header[..8].copy_from_slice(&MOCK_LAYOUT.connector_vtable.to_le_bytes());
            let anchors = MockVehicle::new(vec![connector]).scan(ORIGIN, &[]).unwrap();
            assert_eq!(anchors.len(), usize::from(logic_type == 4));
            if let Some(anchor) = anchors.first() {
                assert_eq!(anchor.kind, Kind::Connector);
            }
        }
    }

    fn candidate(kind: Kind, x: i32) -> Candidate {
        Candidate {
            kind,
            source: PinnedSource {
                node: 1,
                vehicle: 2,
                component: 3,
                data: NodeSelectionData {
                    voxel_position: VoxelPosition { x, y: 0, z: 0 },
                    component_group: 0,
                    component: 4,
                },
            },
        }
    }

    #[test]
    fn default_filters_exclude_batteries_and_unknown_types() {
        assert!(Options::DEFAULT.includes(Kind::CircuitBreaker));
        assert!(!Options::DEFAULT.includes(Kind::Battery));
        assert_eq!(electric_kind(6), None);
        assert_eq!(electric_kind(99), None);
    }

    #[test]
    fn logic_inspection_distinguishes_all_types_at_one_coordinate_and_changed_modes() {
        let mut vtable = Box::new([0_usize; 65]);
        vtable[1] = 0x326d60;
        vtable[36] = 0x8fd10;
        vtable[64] = 0x10000;
        let layout = Layout { code_start: 0x1000, ..MOCK_LAYOUT };
        let zero = VoxelPosition { x: 0, y: 0, z: 0 };
        let mut component = MockComponent::new(
            ORIGIN,
            0,
            &(0..=8).map(|kind| (zero, kind)).collect::<Vec<_>>(),
        );
        component.header[..8].copy_from_slice(&vtable.as_ptr().addr().to_le_bytes());
        let mut vehicle = MockVehicle::new(vec![component]);
        let vehicle_address = vehicle.header.as_ptr().addr();
        let component_address = vehicle.components[0].header.as_ptr().addr();
        let endpoints: Vec<_> = (0..=8).map(|kind| (ORIGIN, kind)).collect();
        let before =
            inspect_logic_ports(layout, vehicle_address, &endpoints, |_| component_address)
                .unwrap();
        assert_eq!(before.len(), 9);
        for (kind, port) in before.iter().enumerate() {
            assert_eq!(port.kind, i32::try_from(kind).unwrap());
            assert_eq!(port.port.local_position, zero);
        }
        vehicle.components[0].nodes[5][0x30..0x34].copy_from_slice(&1_i32.to_le_bytes());
        let after = inspect_logic_ports(layout, vehicle_address, &endpoints, |_| component_address)
            .unwrap();
        assert_ne!(before, after);
        assert!(
            inspect_logic_ports(layout, vehicle_address, &[(ORIGIN, 9)], |_| {
                component_address
            })
            .is_err()
        );
        assert!(inspect_logic_ports(layout, vehicle_address, &endpoints, |_| 0).is_err());
    }

    #[test]
    fn microcontroller_uses_its_dynamic_port_ring_and_unknown_getters_are_refused() {
        let zero = VoxelPosition { x: 0, y: 0, z: 0 };
        let component = MockComponent::new(ORIGIN, 0, &[(zero, 5)]);
        let mut dynamic = Box::new([0_u8; 0x300]);
        dynamic[..0x60].copy_from_slice(component.header.as_slice());
        let address = dynamic.as_ptr().addr();
        put_ring(
            dynamic.as_mut_slice(),
            0x2d0,
            component.nodes.as_ptr().addr(),
            1,
        );
        let ring = logic_nodes_ring(0, 0xb860d8, 0xcb6a0, address, 0).unwrap();
        let ports = typed_component_ports(
            address,
            &component.header,
            123,
            &HashSet::from([MOCK_GROUP]),
            5,
            ring,
        )
        .unwrap();
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].data.voxel_position, ORIGIN);
        assert_eq!(
            logic_nodes_ring(0, 0xb860d8, 0x8fd10, address, 0x20000).unwrap(),
            0x20078
        );
        assert!(logic_nodes_ring(0, 0x1234, 0xcb6a0, address, 0).is_err());
        assert!(logic_nodes_ring(0, 0xb860d8, 0x999, address, 0).is_err());
    }

    #[test]
    fn bulk_endpoint_inspection_rejects_dynamic_or_changed_ports() {
        extern "fastcall" fn callback(
            _component: *mut u8,
            _position: *const VoxelPosition,
            _kind: i32,
            _on: bool,
        ) {
        }
        let mut vtable = Box::new([0_usize; 65]);
        vtable[1] = 1;
        vtable[36] = 2;
        vtable[64] = callback as *const () as usize;
        let layout = Layout {
            electric_vtable: vtable.as_ptr().addr(),
            ..MOCK_LAYOUT
        };
        let zero = VoxelPosition { x: 0, y: 0, z: 0 };
        let mut consumer = MockComponent::new(ORIGIN, 0, &[(zero, 4)]);
        consumer.header[..8].copy_from_slice(&vtable.as_ptr().addr().to_le_bytes());
        let mut vehicle = MockVehicle::new(vec![consumer]);
        let vehicle_address = vehicle.header.as_ptr().addr();
        let component_address = vehicle.components[0].header.as_ptr().addr();
        let before =
            inspect_network_ports(layout, vehicle_address, &[ORIGIN], |_| component_address)
                .unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].callback, vtable[64]);
        // Rotation changed but the zero-position port stayed at the same voxel.
        // Fingerprints still catch the change when confirming the preview.
        vehicle.components[0].header[0x30..0x34].copy_from_slice(&(-1_i32).to_le_bytes());
        let after =
            inspect_network_ports(layout, vehicle_address, &[ORIGIN], |_| component_address)
                .unwrap();
        assert_ne!(before, after);
        let mut dynamic = vtable.clone();
        dynamic[36] = 3;
        vehicle.components[0].header[..8].copy_from_slice(&dynamic.as_ptr().addr().to_le_bytes());
        assert_eq!(
            inspect_network_ports(layout, vehicle_address, &[ORIGIN], |_| component_address).err(),
            Some(ScanError::UnsupportedLayout)
        );
        assert_eq!(
            inspect_network_ports(layout, vehicle_address, &[ORIGIN], |_| 0).err(),
            Some(ScanError::ChangedComponent)
        );
    }

    #[test]
    fn disabling_every_type_skips_memory_discovery() {
        let options = Options {
            enabled: true,
            circuit_breakers: false,
            relays: false,
            connectors: false,
            generators: false,
            batteries: false,
        };
        let result = scan_network(
            MOCK_LAYOUT,
            0,
            &HashMap::from([(ORIGIN, 0)]),
            options,
            |_| panic!("all filters disabled: must not read game memory"),
        );
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn unique_switch_takes_priority_over_generator_and_connector() {
        let result = best_candidates(
            vec![
                candidate(Kind::Generator, 1),
                candidate(Kind::CircuitBreaker, 2),
                candidate(Kind::Connector, 3),
            ],
            Options::DEFAULT,
        );
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].kind, Kind::CircuitBreaker);
    }

    #[test]
    fn multiple_switches_remain_ambiguous_even_with_different_distances() {
        let result = best_candidates(
            vec![
                candidate(Kind::CircuitBreaker, 1),
                candidate(Kind::Relay, 100),
                candidate(Kind::Generator, 2),
            ],
            Options::DEFAULT,
        );
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn filters_and_disabled_auto_mode_are_respected() {
        let mut options = Options { circuit_breakers: false, ..Options::DEFAULT };
        let result = best_candidates(
            vec![
                candidate(Kind::CircuitBreaker, 1),
                candidate(Kind::Connector, 2),
            ],
            options,
        );
        assert_eq!(result[0].kind, Kind::Connector);
        options.enabled = false;
        assert!(best_candidates(vec![candidate(Kind::Connector, 1)], options).is_empty());
    }

    #[test]
    fn battery_fallback_requires_opt_in() {
        assert!(best_candidates(vec![candidate(Kind::Battery, 1)], Options::DEFAULT).is_empty());
        let options = Options { batteries: true, ..Options::DEFAULT };
        assert_eq!(
            best_candidates(vec![candidate(Kind::Battery, 1)], options).len(),
            1
        );
    }

    #[test]
    fn two_ports_on_one_component_keep_separate_coordinates() {
        assert_eq!(
            transform_port(ORIGIN, IDENTITY, VoxelPosition { x: 0, y: 0, z: 0 }),
            Ok(ORIGIN)
        );
        assert_eq!(
            transform_port(ORIGIN, IDENTITY, VoxelPosition { x: 0, y: 1, z: 0 }),
            Ok(VoxelPosition { x: -6, y: 3, z: 5 })
        );
    }

    #[test]
    fn port_transform_handles_rotation_mirroring_and_overflow() {
        assert_eq!(
            transform_port(
                ORIGIN,
                [0, 1, 0, -1, 0, 0, 0, 0, 1],
                VoxelPosition { x: 0, y: 1, z: 0 }
            ),
            Ok(VoxelPosition { x: -7, y: 2, z: 5 })
        );
        assert_eq!(
            transform_port(
                ORIGIN,
                [-1, 0, 0, 0, 1, 0, 0, 0, 1],
                VoxelPosition { x: 1, y: 0, z: 0 }
            ),
            Ok(VoxelPosition { x: -7, y: 2, z: 5 })
        );
        assert_eq!(
            transform_port(
                VoxelPosition { x: i32::MAX, y: 0, z: 0 },
                IDENTITY,
                VoxelPosition { x: 1, y: 0, z: 0 }
            ),
            Err(ScanError::InvalidTransform)
        );
    }

    #[test]
    fn invalid_memory_and_unknown_build_are_rejected_without_dereferencing() {
        assert_eq!(read_bytes::<8>(0), Err(ScanError::UnreadableData));
        assert_eq!(read_bytes::<8>(usize::MAX), Err(ScanError::UnreadableData));
        assert!(detect_layout(0).is_none());
        let bytes = [17_u8; 8];
        assert_eq!(read_bytes::<8>(bytes.as_ptr().addr()), Ok(bytes));
    }

    #[test]
    fn wrapped_and_invalid_rings_are_checked() {
        let mut header = [0_u8; 20];
        header[..8].copy_from_slice(&0x10000_u64.to_le_bytes());
        header[8..12].copy_from_slice(&4_u32.to_le_bytes());
        header[12..16].copy_from_slice(&3_u32.to_le_bytes());
        header[16..20].copy_from_slice(&2_u32.to_le_bytes());
        assert_eq!(ring_addresses(&header, 8, 10), Ok(vec![0x10018, 0x10000]));
        header[16..20].copy_from_slice(&5_u32.to_le_bytes());
        assert_eq!(
            ring_addresses(&header, 8, 10),
            Err(ScanError::UnreadableData)
        );
        assert_eq!(ring_addresses(&header, 8, 1), Err(ScanError::LimitExceeded));
    }

    #[test]
    fn config_roundtrip_and_missing_fields_preserve_safe_defaults() {
        let options = Options {
            generators: false,
            batteries: true,
            ..Options::DEFAULT
        };
        let table = toml::Value::try_from(options).unwrap();
        assert_eq!(table.try_into::<Options>().unwrap(), options);
        assert_eq!(toml::from_str::<Options>("").unwrap(), Options::DEFAULT);
        assert!(toml::from_str::<Options>("enabled = 'invalid'").is_err());
    }
}
