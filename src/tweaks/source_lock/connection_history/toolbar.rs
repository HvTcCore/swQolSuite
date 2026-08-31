//! Resolve only the two verified native history buttons. The native setter still
//! owns their enabled/hover visuals; never force a byte after it has disabled them.
use super::super::connection_memory::{Error, Memory};

const EDITOR_VTABLE: usize = 0xb484a0;
const POINT_BUTTON_VTABLE: usize = 0xae68a0;
pub(super) const SET_ENABLED_RVA: usize = 0x24a110;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Override {
    context: usize,
    undo: usize,
    redo: usize,
    counts: (usize, usize),
}
impl Override {
    pub fn resolve(
        memory: &mut impl Memory,
        base: usize,
        editor: usize,
        counts: (usize, usize),
    ) -> Result<Self, Error> {
        fn pointer(memory: &mut impl Memory, address: usize) -> Result<usize, Error> {
            let bytes = memory.read(address, 8)?;
            let value = usize::from_le_bytes(bytes.try_into().map_err(|_| Error::Unreadable)?);
            if !(0x10000..=0x0000_7fff_ffff_ffff).contains(&value) {
                return Err(Error::Unreadable);
            }
            Ok(value)
        }
        if pointer(memory, editor)? != base + EDITOR_VTABLE {
            return Err(Error::Changed);
        }
        let ui = pointer(memory, editor + 0x8a8)?;
        let toolbar = pointer(memory, ui + 0x60)?;
        let undo = pointer(memory, toolbar + 0xe0)?;
        let redo = pointer(memory, toolbar + 0xe8)?;
        if undo == redo {
            return Err(Error::Changed);
        }
        for button in [undo, redo] {
            let vtable = pointer(memory, button)?;
            if vtable != base + POINT_BUTTON_VTABLE
                || pointer(memory, vtable + 0x128)? != base + SET_ENABLED_RVA
                || !matches!(memory.read(button + 0xa0, 1)?.as_slice(), [0 | 1])
            {
                return Err(Error::Changed);
            }
        }
        Ok(Self { context: editor + 0x448, undo, redo, counts })
    }

    pub fn enabled(self, button: usize, context: usize, native: bool) -> bool {
        if context != self.context {
            native
        } else if button == self.undo {
            self.counts.0 != 0
        } else if button == self.redo {
            self.counts.1 != 0
        } else {
            native
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct ReadOnly(HashMap<usize, Vec<u8>>);
    impl ReadOnly {
        fn pointer(&mut self, at: usize, value: usize) {
            self.0.insert(at, value.to_le_bytes().to_vec());
        }
    }
    impl Memory for ReadOnly {
        fn read(&mut self, at: usize, len: usize) -> Result<Vec<u8>, Error> {
            self.0
                .get(&at)
                .filter(|v| v.len() == len)
                .cloned()
                .ok_or(Error::Unreadable)
        }
        fn write(&mut self, _: usize, _: &[u8]) -> bool {
            panic!("Toolbar resolution must not write memory")
        }
    }
    const BASE: usize = 0x140000000;
    const EDITOR: usize = 0x20000;
    fn fixture() -> ReadOnly {
        let mut mem = ReadOnly(HashMap::new());
        for (at, value) in [
            (EDITOR, BASE + EDITOR_VTABLE),
            (EDITOR + 0x8a8, 0x30000),
            (0x30060, 0x40000),
            (0x400e0, 0x50000),
            (0x400e8, 0x60000),
            (0x50000, BASE + POINT_BUTTON_VTABLE),
            (0x60000, BASE + POINT_BUTTON_VTABLE),
            (BASE + POINT_BUTTON_VTABLE + 0x128, BASE + SET_ENABLED_RVA),
        ] {
            mem.pointer(at, value);
        }
        mem.0.insert(0x500a0, vec![1]);
        mem.0.insert(0x600a0, vec![0]);
        mem
    }
    #[test]
    fn connection_counts_override_native_block_counts_for_both_buttons_only() {
        let mut mem = fixture();
        for counts in [(5, 4), (0, 4), (5, 0), (0, 0)] {
            let toolbar = Override::resolve(&mut mem, BASE, EDITOR, counts).unwrap();
            for native in [false, true] {
                assert_eq!(
                    toolbar.enabled(0x50000, EDITOR + 0x448, native),
                    counts.0 > 0
                );
                assert_eq!(
                    toolbar.enabled(0x60000, EDITOR + 0x448, native),
                    counts.1 > 0
                );
                assert_eq!(toolbar.enabled(0x70000, EDITOR + 0x448, native), native);
                assert_eq!(toolbar.enabled(0x60000, EDITOR + 0x449, native), native);
            }
        }
    }
    #[test]
    fn unfamiliar_editor_button_setter_or_missing_pointer_is_refused() {
        for at in [
            EDITOR,
            EDITOR + 0x8a8,
            0x400e0,
            0x60000,
            BASE + POINT_BUTTON_VTABLE + 0x128,
        ] {
            let mut mem = fixture();
            mem.pointer(at, 0x77777);
            assert!(Override::resolve(&mut mem, BASE, EDITOR, (5, 4)).is_err());
        }
        let mut mem = fixture();
        mem.pointer(0x400e8, 0x50000);
        assert!(Override::resolve(&mut mem, BASE, EDITOR, (5, 4)).is_err());
    }
}
