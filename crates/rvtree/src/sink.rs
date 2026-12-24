//! What a live consumer of a listing looks like from in here: one call per event.
//!
//! The kinds are plain strings and deliberately not shared with OnionAccelerator's event
//! stream: rvtree is its own crate and must not acquire a dependency on that stream to
//! hand it a listing. A test in the parent project checks the two tables agree.

use serde_json::Value;

pub const EVENT_OPEN: &str = "tree.open";
pub const EVENT_ENTRY: &str = "tree.entry";
pub const EVENT_DONE: &str = "tree.done";

/// Receives each event as it happens. Must not block for long; an `Err` is logged and
/// otherwise ignored, because a broken consumer is not a broken archive.
pub trait Sink: Send + Sync {
    fn publish(&self, kind: &str, data: &Value) -> Result<(), String>;
}

impl<F> Sink for F
where
    F: Fn(&str, &Value) -> Result<(), String> + Send + Sync,
{
    fn publish(&self, kind: &str, data: &Value) -> Result<(), String> {
        self(kind, data)
    }
}

/// Publish one event. A failing consumer must never take the listing down with it.
pub fn publish(sink: &dyn Sink, kind: &str, data: &Value) {
    if let Err(e) = sink.publish(kind, data) {
        log::debug!("event sink failed on {kind}: {e}");
    }
}
