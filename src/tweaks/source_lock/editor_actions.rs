//! Bounded overlay commands, consumed on the verified editor thread.
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Context {
    pub editor: usize,
    pub vehicle: usize,
    pub structural: [u8; 28],
}
impl Context {
    pub fn read(editor: usize) -> Option<Self> {
        Some(Self {
            editor,
            vehicle: usize::from_le_bytes(
                super::auto_anchor::read_bytes(editor.checked_add(super::VEHICLE_OFFSET)?).ok()?,
            ),
            structural: super::auto_anchor::read_bytes(editor.checked_add(0x370)?).ok()?,
        })
    }
}

pub(super) struct Pending<T> {
    action: Option<(Context, Instant, T)>,
}
impl<T> Pending<T> {
    pub const fn new() -> Self {
        Self { action: None }
    }
    pub fn is_pending(&self) -> bool {
        self.action.is_some()
    }
    pub fn queue(&mut self, context: Context, action: T) -> bool {
        if self.action.is_some() {
            return false;
        }
        self.action = Some((context, Instant::now(), action));
        true
    }
    pub fn clear(&mut self) {
        self.action = None;
    }
    pub fn take(&mut self, current: Option<&Context>, now: Instant) -> Result<Option<T>, ()> {
        let Some((expected, queued_at, action)) = self.action.take() else {
            return Ok(None);
        };
        if current != Some(&expected)
            || now.saturating_duration_since(queued_at) > Duration::from_secs(2)
        {
            return Err(());
        }
        Ok(Some(action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context() -> Context {
        Context { editor: 1, vehicle: 2, structural: [0; 28] }
    }
    #[test]
    fn confirmation_runs_on_next_frame_without_mouse_and_only_once() {
        let mut pending = Pending::new();
        assert!(pending.queue(context(), "confirm"));
        assert!(!pending.queue(context(), "duplicate"));
        assert_eq!(
            pending.take(Some(&context()), Instant::now()),
            Ok(Some("confirm"))
        );
        assert_eq!(pending.take(Some(&context()), Instant::now()), Ok(None));
    }
    #[test]
    fn changed_vehicle_structure_expiry_and_cancel_cannot_replay() {
        let mut pending = Pending::new();
        for field in 0..3 {
            pending.queue(context(), ());
            let mut changed = context();
            match field {
                0 => changed.editor += 1,
                1 => changed.vehicle += 1,
                _ => changed.structural[0] = 1,
            }
            assert_eq!(pending.take(Some(&changed), Instant::now()), Err(()));
        }
        pending.queue(context(), ());
        assert_eq!(
            pending.take(Some(&context()), Instant::now() + Duration::from_secs(3)),
            Err(())
        );
        pending.queue(context(), ());
        assert_eq!(pending.take(None, Instant::now()), Err(()));
        pending.queue(context(), ());
        pending.clear();
        assert_eq!(pending.take(Some(&context()), Instant::now()), Ok(None));
    }
}
