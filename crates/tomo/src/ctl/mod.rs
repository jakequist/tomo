//! The local control channel (UX-V2 §2; docs/SPEC.md §13): a unix-domain socket
//! at `.tomo/state/ctl.sock` served by every session, exposing a versioned event
//! stream and a command channel to any local client (`tomo events`, the future
//! TUI, scripts). State stays inside `.tomo/` (invariant #2), and `.tomo/**` is
//! hardcoded-ignored so the socket is never watched or synced (invariant #1).
//!
//! - [`proto`] — the newline-delimited JSON schema (versioned, additive-only).
//! - [`broadcast`] — the bounded fan-out that keeps a slow subscriber from ever
//!   back-pressuring the sync loop.
//! - [`server`] (private) — the [`ControlServer`] accept loop and command
//!   handlers.
//!
//! The session taps the [`crate::report::Reporter`] with an [`EventSink`] so the
//! same call sites that print human lines also publish structured records; no
//! logic is duplicated.

pub mod broadcast;
pub mod proto;
mod server;

use std::sync::Arc;

use broadcast::{Broadcaster, StateSlot};
use proto::{ConflictSide, Event};

pub use server::{CommandContext, ControlServer};

/// A cheap, cloneable handle the [`crate::report::Reporter`] holds to publish
/// events to every attached control-channel subscriber.
///
/// The default (`None`) sink makes every emit a no-op, so a session with no
/// control server — or code paths that run before the server is attached — pays
/// nothing. Publishing is non-blocking (the [`Broadcaster`] drops slow
/// subscribers), so tapping the reporter never affects sync latency.
#[derive(Clone, Default)]
pub struct EventSink(Option<Arc<Broadcaster>>);

impl EventSink {
    /// Bind the sink to a live broadcaster.
    #[must_use]
    pub fn new(broadcaster: Arc<Broadcaster>) -> Self {
        EventSink(Some(broadcaster))
    }

    /// Publish one event to all subscribers (no-op when the sink is unbound).
    ///
    /// Session-state events (`connected`/`disconnected`, `paused`/`resumed`) are
    /// routed through [`Broadcaster::publish_state`] so their current value is
    /// remembered and replayed to a late subscriber (docs/SPEC.md §13.1); every
    /// other event is an ordinary tail publish. The wire record is byte-identical
    /// either way — a subscriber cannot tell a replayed record from a live one.
    pub fn emit(&self, event: &Event) {
        let Some(broadcaster) = &self.0 else { return };
        let line = proto::to_line(event);
        match event {
            // The connection slot: the record itself is the sticky value.
            Event::Connected { .. } | Event::Disconnected => {
                broadcaster.publish_state(StateSlot::Connection, Some(line.clone()), &line);
            }
            // Pause sets the slot; resume clears it (so a subscriber attaching
            // after resume replays no stale `paused`).
            Event::Paused => {
                broadcaster.publish_state(StateSlot::Pause, Some(line.clone()), &line);
            }
            Event::Resumed => {
                broadcaster.publish_state(StateSlot::Pause, None, &line);
            }
            _ => broadcaster.publish(&line),
        }
    }

    /// Whether any client is currently subscribed to the event stream. The
    /// session uses this to skip heartbeat work entirely when nobody is
    /// watching, so an idle session with no observer stays fully idle.
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        self.0.as_ref().is_some_and(|b| b.subscriber_count() > 0)
    }
}

/// Map a "winner is local" boolean to the wire [`ConflictSide`].
#[must_use]
pub fn winner_side(winner_is_local: bool) -> ConflictSide {
    if winner_is_local {
        ConflictSide::Local
    } else {
        ConflictSide::Peer
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// A `connected` event routed through the sink becomes sticky: a subscriber
    /// that attaches AFTER the handshake replays the connection record (with the
    /// peer identity) as its first line — the fix for the stale-attach bug.
    #[test]
    fn connected_event_is_replayed_to_a_late_subscriber() {
        let b = Broadcaster::new();
        let sink = EventSink::new(Arc::clone(&b));
        sink.emit(&Event::Connected {
            peer_name: Some("vm8".to_owned()),
            peer_addr: Some("::1".to_owned()),
        });
        let late = b.subscribe();
        let line = late.recv().expect("sticky connected line replayed");
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["event"], "connected");
        assert_eq!(v["peer_name"], "vm8");
        assert_eq!(v["peer_addr"], "::1");
    }

    /// A `paused` event is sticky too; a late subscriber learns the pause state
    /// after the connection state, and a subsequent `resumed` clears it.
    #[test]
    fn paused_is_replayed_and_resumed_clears_it() {
        let b = Broadcaster::new();
        let sink = EventSink::new(Arc::clone(&b));
        sink.emit(&Event::Connected {
            peer_name: None,
            peer_addr: None,
        });
        sink.emit(&Event::Paused);
        let paused_sub = b.subscribe();
        // connection first, then paused.
        let l1: serde_json::Value = serde_json::from_str(&paused_sub.recv().unwrap()).unwrap();
        assert_eq!(l1["event"], "connected");
        let l2: serde_json::Value = serde_json::from_str(&paused_sub.recv().unwrap()).unwrap();
        assert_eq!(l2["event"], "paused");

        sink.emit(&Event::Resumed);
        let resumed_sub = b.subscribe();
        // Only the connection state replays now; no stale paused.
        let only: serde_json::Value = serde_json::from_str(&resumed_sub.recv().unwrap()).unwrap();
        assert_eq!(only["event"], "connected");
    }

    /// Ordinary events are never sticky — a late subscriber does not replay a
    /// `synced` that happened before it attached.
    #[test]
    fn ordinary_events_are_not_sticky() {
        let b = Broadcaster::new();
        let sink = EventSink::new(Arc::clone(&b));
        sink.emit(&Event::Synced {
            path: "a".to_owned(),
            size: 1,
        });
        let late = b.subscribe();
        sink.emit(&Event::Synced {
            path: "b".to_owned(),
            size: 2,
        });
        // The first (and only) line is the post-subscribe event.
        let v: serde_json::Value = serde_json::from_str(&late.recv().unwrap()).unwrap();
        assert_eq!(v["path"], "b");
    }
}
