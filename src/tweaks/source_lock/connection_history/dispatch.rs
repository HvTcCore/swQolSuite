//! One pending action, consumed by the editor frame rather than mouse input.
use super::stack::Context;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    Overlay,
    Shortcut,
    NativeToolbar,
}

#[derive(Clone, Debug)]
pub(super) struct Request {
    pub id: u64,
    pub context: Context,
    pub revision: u64,
    pub redo: bool,
    pub origin: Origin,
    pub queued_at: Instant,
}
impl Request {
    pub fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.queued_at) > Duration::from_secs(2)
    }
    pub fn current(&self, context: &Context, revision: u64) -> bool {
        self.context == *context && self.revision == revision
    }
}
#[derive(Default)]
pub(super) struct Pending {
    action: Option<Request>,
}
impl Pending {
    pub const fn new() -> Self {
        Self { action: None }
    }
    pub fn queue(&mut self, request: Request) -> bool {
        if self.action.is_some() {
            return false;
        }
        self.action = Some(request);
        true
    }
    pub fn take(&mut self) -> Option<Request> {
        self.action.take()
    }
    pub fn clear(&mut self) {
        self.action = None;
    }
}
pub(super) fn same_thread(owner: (usize, u32), editor: usize, thread: u32) -> bool {
    owner.0 == editor && owner.1 != 0 && owner.1 == thread
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(redo: bool, origin: Origin) -> Request {
        Request {
            id: 1,
            context: Context { editor: 1, vehicle: 2, structural: [0; 28] },
            revision: 4,
            redo,
            origin,
            queued_at: Instant::now(),
        }
    }
    #[test]
    fn overlay_undo_and_redo_can_be_consumed_without_any_mouse_event() {
        let mut pending = Pending::new();
        for redo in [false, true] {
            let action = request(redo, Origin::Overlay);
            assert!(pending.queue(action.clone()));
            // Represents the next editor refresh. No game mouse/key input needed.
            let applied = pending.take().unwrap();
            assert!(applied.current(&action.context, action.revision));
            assert_eq!(applied.redo, redo);
            assert_eq!(applied.origin, Origin::Overlay);
            assert!(pending.take().is_none());
        }
    }
    #[test]
    fn pending_repeat_is_rejected_and_clear_cannot_replay_an_old_action() {
        let mut pending = Pending::new();
        assert!(pending.queue(request(false, Origin::Shortcut)));
        assert!(!pending.queue(request(true, Origin::NativeToolbar)));
        assert!(!pending.take().unwrap().redo);
        assert!(pending.queue(request(true, Origin::Overlay)));
        pending.clear();
        assert!(pending.take().is_none());
    }
    #[test]
    fn changed_vehicle_structure_timeline_or_thread_cannot_replay() {
        let action = request(false, Origin::Overlay);
        assert!(!action.expired(action.queued_at + Duration::from_millis(50)));
        assert!(action.expired(action.queued_at + Duration::from_secs(3)));
        let mut ctx = action.context.clone();
        assert!(!action.current(&ctx, action.revision + 1));
        ctx.vehicle += 1;
        assert!(!action.current(&ctx, action.revision));
        ctx = action.context.clone();
        ctx.structural[0] = 1;
        assert!(!action.current(&ctx, action.revision));
        assert!(same_thread((1, 50), 1, 50));
        for owner in [(1, 0), (2, 50), (1, 51)] {
            assert!(!same_thread(owner, 1, 50));
        }
    }
}
