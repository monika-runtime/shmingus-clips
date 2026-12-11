//! The backend's own event channel.
//!
//! The capture engine and game detector run on their own threads and cannot
//! touch the Slint window directly, so they push events here. The interface
//! drains them (for example from a Slint `Timer`) and updates its properties.

use std::collections::VecDeque;
use std::sync::OnceLock;

use parking_lot::Mutex;

use super::RecorderStatus;

/// Something the interface may want to reflect.
#[derive(Debug, Clone)]
pub enum BackendEvent {
    /// The recorder state, encoder, held seconds or error changed.
    Status(RecorderStatus),
    /// A clip was written and indexed; the library can be reloaded.
    ClipSaved { id: String, title: String, path: String },
    /// The detected game changed (or none is running).
    GameChanged { name: Option<String> },
    /// A message worth showing as a toast.
    Toast { level: String, message: String },
}

/// Keep the queue bounded: a UI that never drains it must not grow forever.
const MAX_EVENTS: usize = 256;

fn queue() -> &'static Mutex<VecDeque<BackendEvent>> {
    static QUEUE: OnceLock<Mutex<VecDeque<BackendEvent>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

pub(crate) fn push(event: BackendEvent) {
    let mut queue = queue().lock();
    if queue.len() >= MAX_EVENTS {
        queue.pop_front();
    }
    queue.push_back(event);
}

/// Every event queued since the last call, oldest first.
pub fn drain() -> Vec<BackendEvent> {
    queue().lock().drain(..).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_queue_and_drain_in_order() {
        // Other tests may run in parallel in the same process; drain first so
        // this test only sees its own events.
        let _ = drain();
        push(BackendEvent::GameChanged { name: None });
        push(BackendEvent::Toast {
            level: "info".into(),
            message: "hello".into(),
        });
        let events = drain();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], BackendEvent::GameChanged { .. }));
        assert!(matches!(events[1], BackendEvent::Toast { .. }));
        assert!(drain().is_empty());
    }
}
