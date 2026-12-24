//! `--stream`: serve what a run finds, as it finds it, to an HTTP endpoint an external
//! script can attach to.
//!
//! It exists because the runs that matter here take hours, and an incident response that
//! has to wait for the run to finish before it can search for the names in scope is an
//! incident response running at the speed of Tor. The bus and server are the
//! `eventstream` crate; this is the reference's `streaming()` context manager around them.

use crate::cli::Args;
use crate::config::{STREAM_BODY_RING_BYTES, STREAM_DRAIN};
use crate::logging::job_id;
use eventstream::server::StatusFn;
use eventstream::{EventBus, StreamServer, DEFAULT_QUEUE, RUN_START, RUN_STOP};
use log::{error, info};
use serde_json::{json, Value};
use std::sync::Arc;

/// How many events to keep for replay, given what each of them may weigh.
///
/// Counted in events, except that under `--stream-bodies` in crawl mode the ring is sized
/// by a byte budget instead: a replay depth of a few hundred findings is worth having,
/// and a gigabyte of somebody else's markup pinned in RAM for four hours is not.
pub fn stream_ring(args: &Args, mode: &str) -> usize {
    let events = args.int("stream_buffer");
    let body_bytes = args.int("stream_body_bytes");
    if mode != "crawl" || !args.flag("stream_bodies") || body_bytes <= 0 {
        return events.max(0) as usize;
    }
    let affordable = (STREAM_BODY_RING_BYTES as i64 / (2 * body_bytes)).max(100);
    if affordable >= events {
        return events.max(0) as usize;
    }
    info!(
        "--stream-bodies: keeping {affordable} events for replay rather than {events}, to \
         hold the page text under {} MiB.",
        STREAM_BODY_RING_BYTES / (1024 * 1024)
    );
    affordable as usize
}

/// An OS error as Python's `str(OSError)` words it: `[Errno 98] Address already in use`.
pub fn py_os_error(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => {
            let text = e.to_string();
            let strerror = text
                .strip_suffix(&format!(" (os error {code})"))
                .unwrap_or(&text);
            format!("[Errno {code}] {strerror}")
        }
        None => e.to_string(),
    }
}

/// Serve this run's events for as long as `run` lasts; `run` gets the bus to publish to,
/// or None when `--stream` was not given.
///
/// Returns Err(1) when the stream was asked for and cannot be served: somebody asked for
/// this run to be watched, and a run that quietly is not being watched is worse than no
/// run at all.
pub fn streaming<R>(
    args: &Args,
    mode: &str,
    target: Value,
    status: Option<StatusFn>,
    run: impl FnOnce(Option<&Arc<EventBus>>) -> R,
) -> Result<R, i32> {
    let Some(bind) = args.str("stream").filter(|s| !s.is_empty()) else {
        return Ok(run(None));
    };
    let ring = stream_ring(args, mode);
    // A consumer's queue is capped by the ring too: a deeper queue would pin events the
    // ring has already dropped, once per consumer.
    let bus = EventBus::new(job_id(), mode, ring, DEFAULT_QUEUE.min(ring));
    let token = args
        .str("stream_token")
        .filter(|t| !t.is_empty())
        .map(String::from);
    let server = StreamServer::new(Arc::clone(&bus), bind, token, status)
        .and_then(|s| s.start().map_err(|e| py_os_error(&e)));
    let mut server = match server {
        Ok(s) => s,
        Err(e) => {
            error!("Cannot start the event stream: {e}");
            return Err(1);
        }
    };
    if args.flag("stream_wait") {
        info!(
            "Waiting for a consumer on {}/events (--stream-wait; Ctrl-C to give up) ...",
            server.url()
        );
        server.wait_for_consumer(None);
        info!("Consumer attached; starting the run.");
    }
    bus.publish(
        RUN_START,
        json!({"mode": mode, "target": target, "job_id": job_id(),
               "bodies": args.flag("stream_bodies")}),
    );
    let result = run(Some(&bus));
    if bus.count(RUN_STOP) == 0 {
        // Every run ends with exactly one run.stop: a consumer that never sees one cannot
        // tell "still working" from "died an hour ago".
        bus.publish(
            RUN_STOP,
            json!({"mode": mode, "stopped_because": "ended without a summary"}),
        );
    }
    server.stop(STREAM_DRAIN);
    Ok(result)
}
