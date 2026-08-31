//! A bounded, shared undo/redo timeline. No game pointers are dereferenced here.
use super::super::auto_anchor::LogicPort;
use super::super::connection_memory::{self as memory, Memory, Record, Snapshot};
use std::collections::HashMap;

const MAX_STEPS: usize = 64;
const MAX_BYTES: usize = 64 * 1024 * 1024;

pub(super) use super::super::editor_actions::Context;

pub(super) struct Entry {
    before: Vec<Record>,
    after: Vec<Record>,
    ports: Vec<LogicPort>,
    removed: Vec<Record>,
    added: Vec<Record>,
}
impl Entry {
    fn bytes(&self) -> usize {
        (self.before.len() + self.after.len() + self.removed.len() + self.added.len()) * 48
            + self.ports.len() * std::mem::size_of::<LogicPort>()
    }
}

pub(super) fn entry_fits(before: &[Record], after: &[Record], ports: usize) -> bool {
    let (removed, added) = difference(before, after);
    (before.len() + after.len() + removed.len() + added.len()) * 48
        + ports * std::mem::size_of::<LogicPort>()
        <= MAX_BYTES
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Error {
    Empty,
    Changed,
    Ports,
    TooLarge,
    Memory(memory::Error),
}
impl From<memory::Error> for Error {
    fn from(value: memory::Error) -> Self {
        Self::Memory(value)
    }
}

pub(super) fn difference(before: &[Record], after: &[Record]) -> (Vec<Record>, Vec<Record>) {
    fn missing(from: &[Record], to: &[Record]) -> Vec<Record> {
        let mut counts = HashMap::new();
        for record in to {
            *counts.entry(record).or_insert(0_usize) += 1;
        }
        from.iter()
            .filter(|record| {
                let count = counts.entry(*record).or_default();
                if *count == 0 {
                    true
                } else {
                    *count -= 1;
                    false
                }
            })
            .cloned()
            .collect()
    }
    (missing(before, after), missing(after, before))
}

pub(super) struct Stack {
    context: Option<Context>,
    expected: Vec<Record>,
    entries: Vec<Entry>,
    cursor: usize,
}
impl Stack {
    pub const fn new() -> Self {
        Self {
            context: None,
            expected: Vec::new(),
            entries: Vec::new(),
            cursor: 0,
        }
    }
    pub fn counts(&self) -> (usize, usize) {
        (self.cursor, self.entries.len() - self.cursor)
    }
    pub fn clear(&mut self) {
        self.context = None;
        self.expected.clear();
        self.entries.clear();
        self.cursor = 0;
    }
    /// Cheap frame-time lifecycle check; full wire bytes are checked again at restore.
    pub fn invalidate_context(&mut self, context: &Context) -> bool {
        if self
            .context
            .as_ref()
            .is_some_and(|stored| stored != context)
        {
            self.clear();
            true
        } else {
            false
        }
    }
    /// Unrecorded edits are a boundary, not an invitation to overwrite them.
    pub fn synchronize(&mut self, context: &Context, current: &Snapshot) -> bool {
        let changed = self.context.as_ref() != Some(context) || self.expected != current.records;
        let discarded = changed && !self.entries.is_empty();
        if changed {
            self.clear();
            self.context = Some(context.clone());
            self.expected.clone_from(&current.records);
        }
        discarded
    }
    pub fn record(
        &mut self,
        context: &Context,
        before: &Snapshot,
        after: &Snapshot,
        ports: Vec<LogicPort>,
    ) -> Result<(), Error> {
        if before.vehicle != context.vehicle || after.vehicle != context.vehicle {
            self.clear();
            return Err(Error::Changed);
        }
        self.synchronize(context, before);
        if before.records == after.records {
            return Ok(());
        }
        let (removed, added) = difference(&before.records, &after.records);
        let entry = Entry {
            before: before.records.clone(),
            after: after.records.clone(),
            ports,
            removed,
            added,
        };
        if entry.bytes() > MAX_BYTES {
            self.clear();
            return Err(Error::TooLarge);
        }
        self.entries.truncate(self.cursor); // A new edit branches off the old redo path.
        self.entries.push(entry);
        while self.entries.len() > MAX_STEPS
            || self.entries.iter().map(Entry::bytes).sum::<usize>() > MAX_BYTES
        {
            self.entries.remove(0);
        }
        self.cursor = self.entries.len();
        self.expected.clone_from(&after.records);
        Ok(())
    }
    pub fn restore(
        &mut self,
        redo: bool,
        context: &Context,
        current: &Snapshot,
        memory: &mut impl Memory,
        verify: impl FnOnce(&[LogicPort]) -> bool,
        mut notify: impl FnMut(&[LogicPort], &[Record], bool),
    ) -> Result<(), Error> {
        if self.context.as_ref() != Some(context)
            || current.vehicle != context.vehicle
            || self.expected != current.records
        {
            self.clear();
            return Err(Error::Changed);
        }
        let index = if redo {
            self.cursor
        } else {
            self.cursor.checked_sub(1).ok_or(Error::Empty)?
        };
        let entry = self.entries.get(index).ok_or(Error::Empty)?;
        if !verify(&entry.ports) {
            self.clear();
            return Err(Error::Ports);
        }
        let target = if redo { &entry.after } else { &entry.before };
        if let Err(error) = memory::commit(current, target, memory) {
            if error != memory::Error::WriteRestored && error != memory::Error::Capacity {
                self.clear();
            }
            return Err(error.into());
        }
        let (remove, add) = if redo {
            (&entry.removed, &entry.added)
        } else {
            (&entry.added, &entry.removed)
        };
        notify(&entry.ports, remove, false);
        notify(&entry.ports, add, true);
        self.expected.clone_from(target);
        self.cursor = if redo {
            self.cursor + 1
        } else {
            self.cursor - 1
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::VoxelPosition;
    use super::*;
    fn r(a: i32, b: i32, kind: i32) -> Record {
        let mut r = Record::electrical(
            VoxelPosition { x: a, y: 0, z: 0 },
            VoxelPosition { x: b, y: 0, z: 0 },
        );
        r.0[0x28..0x2c].copy_from_slice(&kind.to_le_bytes());
        r
    }
    fn context(snapshot: &Snapshot) -> Context {
        Context {
            editor: 42,
            vehicle: snapshot.vehicle,
            structural: [0; 28],
        }
    }
    fn restore(
        stack: &mut Stack,
        redo: bool,
        ctx: &Context,
        mem: &mut memory::tests::FakeMemory,
    ) -> Result<(), Error> {
        let now = Snapshot::capture(ctx.vehicle, mem).unwrap();
        stack.restore(redo, ctx, &now, mem, |_| true, |_, _, _| {})
    }
    #[test]
    fn every_logic_kind_including_rope_has_multiple_undo_redo_steps() {
        let (mut before, mut mem) = memory::tests::fixture(&[], 15);
        let ctx = context(&before);
        let mut stack = Stack::new();
        for kind in 0..=8 {
            let mut records = before.records.clone();
            records.push(r(kind, kind + 1, kind));
            let after = memory::commit(&before, &records, &mut mem).unwrap();
            stack.record(&ctx, &before, &after, vec![]).unwrap();
            before = after;
        }
        assert_eq!(stack.counts(), (9, 0));
        for count in (0..9).rev() {
            restore(&mut stack, false, &ctx, &mut mem).unwrap();
            assert_eq!(
                Snapshot::capture(ctx.vehicle, &mut mem)
                    .unwrap()
                    .records
                    .len(),
                count
            );
        }
        for _ in 0..9 {
            restore(&mut stack, true, &ctx, &mut mem).unwrap();
        }
        assert_eq!(
            Snapshot::capture(ctx.vehicle, &mut mem).unwrap().records,
            before.records
        );
    }
    #[test]
    fn replacement_restores_direction_type_payload_and_notifications() {
        let mut old = r(1, 2, 5);
        old.0[0x18] = 99;
        old.0[0x2c] = 77;
        let (before, mut mem) = memory::tests::fixture(&[old.clone(), r(1, 2, 8)], 15);
        let ctx = context(&before);
        let mut stack = Stack::new();
        let after = memory::commit(&before, &[r(3, 2, 5), r(1, 2, 8)], &mut mem).unwrap();
        stack.record(&ctx, &before, &after, vec![]).unwrap();
        let mut notifications = vec![];
        stack
            .restore(
                false,
                &ctx,
                &after,
                &mut mem,
                |_| true,
                |_, records, add| notifications.push((records.to_vec(), add)),
            )
            .unwrap();
        assert_eq!(
            Snapshot::capture(ctx.vehicle, &mut mem).unwrap().records,
            before.records
        );
        assert_eq!(
            notifications,
            vec![(vec![r(3, 2, 5)], false), (vec![old], true)]
        );
    }
    #[test]
    fn new_edit_after_undo_discards_redo_and_noop_keeps_it() {
        let (a, mut mem) = memory::tests::fixture(&[], 0);
        let ctx = context(&a);
        let mut stack = Stack::new();
        let b = memory::commit(&a, &[r(0, 1, 4)], &mut mem).unwrap();
        stack.record(&ctx, &a, &b, vec![]).unwrap();
        restore(&mut stack, false, &ctx, &mut mem).unwrap();
        let a = Snapshot::capture(ctx.vehicle, &mut mem).unwrap();
        stack.record(&ctx, &a, &a, vec![]).unwrap();
        assert_eq!(stack.counts(), (0, 1));
        let c = memory::commit(&a, &[r(2, 3, 8)], &mut mem).unwrap();
        stack.record(&ctx, &a, &c, vec![]).unwrap();
        assert_eq!(stack.counts(), (1, 0));
        assert_eq!(restore(&mut stack, true, &ctx, &mut mem), Err(Error::Empty));
    }
    #[test]
    fn structural_or_unrecorded_changes_and_invalid_ports_refuse_without_writes() {
        for reason in 0..3 {
            let (a, mut mem) = memory::tests::fixture(&[], 0);
            let mut ctx = context(&a);
            let mut stack = Stack::new();
            let mut b = memory::commit(&a, &[r(0, 1, 4)], &mut mem).unwrap();
            stack.record(&ctx, &a, &b, vec![]).unwrap();
            if reason == 0 {
                ctx.structural[24] = 1;
            }
            if reason == 1 {
                b = memory::commit(&b, &[r(5, 6, 0)], &mut mem).unwrap();
            }
            let writes = mem.writes;
            assert!(stack
                .restore(
                    false,
                    &ctx,
                    &b,
                    &mut mem,
                    |_| reason != 2,
                    |_, _, _| panic!("must not notify")
                )
                .is_err());
            assert_eq!(mem.writes, writes);
            assert_eq!(stack.counts(), (0, 0));
        }
    }
    #[test]
    fn frame_context_check_keeps_same_vehicle_and_clears_changed_structure_without_writes() {
        let (a, mut mem) = memory::tests::fixture(&[], 0);
        let ctx = context(&a);
        let mut stack = Stack::new();
        let b = memory::commit(&a, &[r(0, 1, 4)], &mut mem).unwrap();
        stack.record(&ctx, &a, &b, vec![]).unwrap();
        let writes = mem.writes;
        assert!(!stack.invalidate_context(&ctx));
        assert_eq!(stack.counts(), (1, 0));
        let mut changed = ctx.clone();
        changed.structural[24] = 1;
        assert!(stack.invalidate_context(&changed));
        assert_eq!(stack.counts(), (0, 0));
        assert_eq!(mem.writes, writes);
    }
    #[test]
    fn failed_write_rolls_back_without_moving_cursor_and_can_retry() {
        let (a, mut mem) = memory::tests::fixture(&[r(0, 1, 0)], 15);
        let ctx = context(&a);
        let mut stack = Stack::new();
        let b = memory::commit(&a, &[r(2, 1, 0)], &mut mem).unwrap();
        stack.record(&ctx, &a, &b, vec![]).unwrap();
        mem.fail_after(1, false);
        assert_eq!(
            stack.restore(
                false,
                &ctx,
                &b,
                &mut mem,
                |_| true,
                |_, _, _| panic!("must not notify")
            ),
            Err(Error::Memory(memory::Error::WriteRestored))
        );
        assert_eq!(stack.counts(), (1, 0));
        assert_eq!(Snapshot::capture(ctx.vehicle, &mut mem).unwrap(), b);
        restore(&mut stack, false, &ctx, &mut mem).unwrap();
    }
    #[test]
    fn timeline_limit_and_clear_are_explicit() {
        let (mut a, mut mem) = memory::tests::fixture(&[r(0, 1, 4)], 0);
        let ctx = context(&a);
        let mut stack = Stack::new();
        for n in 1..100 {
            let b = memory::commit(&a, &[r(n, n + 1, 4)], &mut mem).unwrap();
            stack.record(&ctx, &a, &b, vec![]).unwrap();
            a = b;
        }
        assert_eq!(stack.counts(), (64, 0));
        stack.clear();
        assert_eq!(stack.counts(), (0, 0));
    }
}
