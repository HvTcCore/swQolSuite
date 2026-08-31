//! Bounded, checked edits of the existing connection buffer. No allocations in
//! the game and no cross-thread pointer writes. Tests use a fake memory backend.
use hudhook::windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use hudhook::windows::Win32::System::Threading::GetCurrentProcess;

use super::VoxelPosition;

pub(super) const STRIDE: usize = 0x30;
const MAX_RECORDS: usize = 32768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Error {
    Unreadable,
    InvalidRing,
    Changed,
    TooLarge,
    Capacity,
    WriteRestored,
    RollbackFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Record(pub [u8; STRIDE]);

impl Record {
    pub fn kind(&self) -> i32 {
        int(&self.0, 0x28)
    }
    pub fn first(&self) -> VoxelPosition {
        position(&self.0, 0)
    }
    pub fn second(&self) -> VoxelPosition {
        position(&self.0, 12)
    }
    pub fn electrical(first: VoxelPosition, second: VoxelPosition) -> Self {
        let mut bytes = [0; STRIDE];
        for (index, value) in [first.x, first.y, first.z, second.x, second.y, second.z]
            .into_iter()
            .enumerate()
        {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[0x28..0x2c].copy_from_slice(&4_i32.to_le_bytes());
        Self(bytes)
    }
}

fn int(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("fixed record field"),
    )
}
fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("fixed ring field"),
    )
}
fn position(bytes: &[u8], offset: usize) -> VoxelPosition {
    VoxelPosition {
        x: int(bytes, offset),
        y: int(bytes, offset + 4),
        z: int(bytes, offset + 8),
    }
}

pub(super) trait Memory {
    fn read(&mut self, address: usize, length: usize) -> Result<Vec<u8>, Error>;
    fn write(&mut self, address: usize, bytes: &[u8]) -> bool;
}

pub(super) struct LiveMemory;
impl Memory for LiveMemory {
    fn read(&mut self, address: usize, length: usize) -> Result<Vec<u8>, Error> {
        if address < 0x10000
            || length > MAX_RECORDS * STRIDE
            || address
                .checked_add(length)
                .is_none_or(|end| end > 0x0000_7fff_ffff_ffff)
        {
            return Err(Error::Unreadable);
        }
        let mut bytes = vec![0; length];
        let mut copied = 0;
        unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                address as *const _,
                bytes.as_mut_ptr().cast(),
                length,
                Some(&raw mut copied),
            )
        }
        .map_err(|_| Error::Unreadable)?;
        if copied != length {
            return Err(Error::Unreadable);
        }
        Ok(bytes)
    }
    fn write(&mut self, address: usize, bytes: &[u8]) -> bool {
        let mut copied = 0;
        unsafe {
            WriteProcessMemory(
                GetCurrentProcess(),
                address as *mut _,
                bytes.as_ptr().cast(),
                bytes.len(),
                Some(&raw mut copied),
            )
        }
        .is_ok()
            && copied == bytes.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub vehicle: usize,
    header: [u8; 20],
    pub records: Vec<Record>,
}
impl Snapshot {
    pub fn with_records(&self, records: Vec<Record>) -> Self {
        Self {
            vehicle: self.vehicle,
            header: self.header,
            records,
        }
    }

    pub fn capture(vehicle: usize, memory: &mut impl Memory) -> Result<Self, Error> {
        let header: [u8; 20] = memory
            .read(vehicle.checked_add(0x50).ok_or(Error::InvalidRing)?, 20)?
            .try_into()
            .map_err(|_| Error::Unreadable)?;
        let length = word(&header, 16) as usize;
        let mut snapshot = Self { vehicle, header, records: Vec::new() };
        let capacity = word(&header, 8) as usize;
        if length > MAX_RECORDS || capacity > 1_000_000 {
            return Err(Error::TooLarge);
        }
        if length > capacity
            || (length != 0 && (capacity == 0 || word(&header, 12) as usize >= capacity))
        {
            return Err(Error::InvalidRing);
        }
        // At most two contiguous reads, even when the ring wraps. Per-record
        // process reads are too expensive for an ordinary wiring recorder.
        let mut index = 0;
        while index < length {
            let start = word(&snapshot.header, 12) as usize;
            let count = (length - index).min(capacity - (start + index) % capacity);
            let bytes = memory.read(snapshot.slot(index)?, count * STRIDE)?;
            for record in bytes.chunks_exact(STRIDE) {
                snapshot
                    .records
                    .push(Record(record.try_into().map_err(|_| Error::Unreadable)?));
            }
            index += count;
        }
        Ok(snapshot)
    }
    fn slot(&self, index: usize) -> Result<usize, Error> {
        let data = usize::from_le_bytes(
            self.header[..8]
                .try_into()
                .map_err(|_| Error::InvalidRing)?,
        );
        let capacity = word(&self.header, 8) as usize;
        let start = word(&self.header, 12) as usize;
        if data < 0x10000 || capacity == 0 || start >= capacity || index >= capacity {
            return Err(Error::InvalidRing);
        }
        data.checked_add(((start + index) % capacity) * STRIDE)
            .ok_or(Error::InvalidRing)
    }
}

struct Edit {
    address: usize,
    before: Vec<u8>,
    after: Vec<u8>,
}

/// Restore every touched byte on a detected write/readback failure. Notifications
/// are deliberately outside this transaction and happen only after success.
pub(super) fn commit(
    expected: &Snapshot,
    records: &[Record],
    memory: &mut impl Memory,
) -> Result<Snapshot, Error> {
    if Snapshot::capture(expected.vehicle, memory)? != *expected {
        return Err(Error::Changed);
    }
    if records.len() > MAX_RECORDS {
        return Err(Error::TooLarge);
    }
    if records.len() > word(&expected.header, 8) as usize {
        return Err(Error::Capacity);
    }
    let mut edits = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let address = expected.slot(index)?;
        let before = memory.read(address, STRIDE)?;
        if before != record.0 {
            edits.push(Edit { address, before, after: record.0.to_vec() });
        }
    }
    let length = u32::try_from(records.len())
        .map_err(|_| Error::TooLarge)?
        .to_le_bytes()
        .to_vec();
    if length != expected.header[16..20] {
        edits.push(Edit {
            address: expected.vehicle + 0x60,
            before: expected.header[16..20].to_vec(),
            after: length,
        });
    }
    for (index, edit) in edits.iter().enumerate() {
        let written = memory.write(edit.address, &edit.after);
        if !written
            || memory.read(edit.address, edit.after.len()).ok().as_deref() != Some(&edit.after)
        {
            return Err(rollback(&edits[..=index], memory));
        }
    }
    match Snapshot::capture(expected.vehicle, memory) {
        Ok(after) if after.records == records => Ok(after),
        _ => Err(rollback(&edits, memory)),
    }
}

fn rollback(edits: &[Edit], memory: &mut impl Memory) -> Error {
    let mut restored = true;
    for edit in edits.iter().rev() {
        let written = memory.write(edit.address, &edit.before);
        restored &= written
            && memory.read(edit.address, edit.before.len()).ok().as_deref() == Some(&edit.before);
    }
    if restored {
        Error::WriteRestored
    } else {
        Error::RollbackFailed
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub struct FakeMemory {
        bytes: Vec<u8>,
        pub writes: usize,
        fail_at: Option<usize>,
        persistent: bool,
    }
    impl FakeMemory {
        pub fn fail_after(&mut self, writes: usize, persistent: bool) {
            self.fail_at = Some(self.writes + writes);
            self.persistent = persistent;
        }
    }
    impl Memory for FakeMemory {
        fn read(&mut self, address: usize, length: usize) -> Result<Vec<u8>, Error> {
            self.bytes
                .get(address..address + length)
                .map(<[u8]>::to_vec)
                .ok_or(Error::Unreadable)
        }
        fn write(&mut self, address: usize, bytes: &[u8]) -> bool {
            self.writes += 1;
            let fail = self
                .fail_at
                .is_some_and(|at| self.writes == at || (self.persistent && self.writes >= at));
            if fail {
                // A real failed write may already have changed some bytes.
                self.bytes[address] = bytes[0];
                return false;
            }
            self.bytes[address..address + bytes.len()].copy_from_slice(bytes);
            true
        }
    }
    pub fn fixture(records: &[Record], start: usize) -> (Snapshot, FakeMemory) {
        let vehicle = 0x10000;
        let data = 0x11000_usize;
        let capacity = 16_usize;
        let mut mem = FakeMemory {
            bytes: vec![0; 0x12000],
            writes: 0,
            fail_at: None,
            persistent: false,
        };
        mem.bytes[vehicle + 0x50..vehicle + 0x58].copy_from_slice(&data.to_le_bytes());
        mem.bytes[vehicle + 0x58..vehicle + 0x5c]
            .copy_from_slice(&u32::try_from(capacity).unwrap().to_le_bytes());
        mem.bytes[vehicle + 0x5c..vehicle + 0x60]
            .copy_from_slice(&u32::try_from(start).unwrap().to_le_bytes());
        mem.bytes[vehicle + 0x60..vehicle + 0x64]
            .copy_from_slice(&u32::try_from(records.len()).unwrap().to_le_bytes());
        for (index, record) in records.iter().enumerate() {
            let address = data + ((start + index) % capacity) * STRIDE;
            mem.bytes[address..address + STRIDE].copy_from_slice(&record.0);
        }
        (Snapshot::capture(vehicle, &mut mem).unwrap(), mem)
    }
    fn edges() -> Vec<Record> {
        (0..3)
            .map(|x| {
                Record::electrical(
                    VoxelPosition { x, y: 0, z: 0 },
                    VoxelPosition { x: x + 1, y: 0, z: 0 },
                )
            })
            .collect()
    }
    #[test]
    fn writes_and_restores_exact_records_with_a_wrapped_ring() {
        let (before, mut memory) = fixture(&edges(), 15);
        let after = commit(&before, &before.records[..1], &mut memory).unwrap();
        let restored = commit(&after, &before.records, &mut memory).unwrap();
        assert_eq!(restored, before);
    }
    #[test]
    fn every_write_failure_rolls_back_even_partial_writes() {
        for failure in 1..=3 {
            let (before, mut memory) = fixture(&edges(), 15);
            let desired = [
                Record::electrical(
                    VoxelPosition { x: 0, y: 0, z: 0 },
                    VoxelPosition { x: 7, y: 0, z: 0 },
                ),
                before.records[2].clone(),
            ];
            memory.fail_at = Some(failure);
            assert_eq!(
                commit(&before, &desired, &mut memory),
                Err(Error::WriteRestored)
            );
            assert_eq!(
                Snapshot::capture(before.vehicle, &mut memory).unwrap(),
                before
            );
        }
    }
    #[test]
    fn changed_history_and_insufficient_capacity_never_write() {
        let (before, mut memory) = fixture(&edges(), 0);
        let mut stale = before.clone();
        stale.records.reverse();
        assert_eq!(commit(&stale, &[], &mut memory), Err(Error::Changed));
        assert_eq!(
            commit(&before, &vec![before.records[0].clone(); 17], &mut memory),
            Err(Error::Capacity)
        );
        assert_eq!(memory.writes, 0);
    }
    #[test]
    fn rollback_failure_is_reported_not_claimed_as_success() {
        let (before, mut memory) = fixture(&edges(), 0);
        memory.fail_at = Some(1);
        memory.persistent = true;
        assert_eq!(
            commit(&before, &before.records[..1], &mut memory),
            Err(Error::RollbackFailed)
        );
    }
}
