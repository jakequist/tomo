//! A bounded fan-out broadcaster for the control channel's event stream.
//!
//! One [`Broadcaster`] is shared by the session (the producer, via the
//! [`crate::report::Reporter`] tap) and every events-mode socket connection (a
//! consumer). Publishing is **non-blocking**: each subscriber owns a bounded
//! queue ([`SUBSCRIBER_CAP`] lines), and a subscriber that falls behind is
//! dropped rather than allowed to back-pressure the producer — sync latency is
//! never sacrificed for an observer (CLAUDE.md invariant #3). A dropped
//! subscriber's [`Subscription::lagged`] flag is set so its consumer can emit a
//! final best-effort `{"event":"lagged"}` line before closing.
//!
//! The logic is deliberately I/O-free and unit-tested (fill / lag / disconnect)
//! so the memory bound and drop policy are verified without sockets or threads.
//!
//! **Sticky session-state (on-subscribe replay).** A live subscriber learns the
//! session's connection and pause state from `connected`/`disconnected` and
//! `paused`/`resumed` records — but those are emitted only at *state changes*. A
//! late subscriber (a fresh `tomo attach`) would otherwise never hear them and
//! render a stale "reconnecting…" / unnamed-peer status even though the session
//! has been connected all along (docs/SPEC.md §13.1). To fix this at the source,
//! the broadcaster remembers the *current* value of each sticky slot and replays
//! it to every new subscriber before the live tail. Crucially, both the update
//! ([`Broadcaster::publish_state`]) and the replay ([`Broadcaster::subscribe`])
//! run under the **same** mutex, so a concurrent state change either already
//! updated the slot this subscribe reads (and is replayed) or serializes *after*
//! the subscribe and reaches the queue as an ordinary tail event — never dropped,
//! never reordered relative to the snapshot.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};

/// Per-subscriber queue depth. A subscriber this far behind is disconnected to
/// keep the producer non-blocking and memory bounded.
pub const SUBSCRIBER_CAP: usize = 1024;

/// Which sticky session-state slot a state event updates. Each slot holds at most
/// one line, replayed (in [`StateSlot`] declaration order) to every new
/// subscriber before the live tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateSlot {
    /// The connection line: the latest `connected {…}` or `disconnected` record.
    Connection,
    /// The pause line: the `paused` record while paused, cleared on `resumed`.
    Pause,
}

/// The current sticky session-state, replayed to a late subscriber (§13.1).
#[derive(Debug, Default)]
struct Sticky {
    /// The latest connection record (`connected`/`disconnected`), or `None`
    /// before the first handshake.
    connection: Option<String>,
    /// The `paused` record while the session is paused, `None` otherwise.
    pause: Option<String>,
}

impl Sticky {
    /// The sticky lines to replay to a new subscriber, in a stable order:
    /// connection first, then pause (so an attaching client learns it is
    /// connected, then that it is paused).
    fn replay(&self) -> impl Iterator<Item = &String> {
        self.connection.iter().chain(self.pause.iter())
    }
}

/// The shared fan-out hub. Cheap to clone via `Arc`; every method takes `&self`.
#[derive(Debug)]
pub struct Broadcaster {
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    subs: Vec<Sub>,
    sticky: Sticky,
}

#[derive(Debug)]
struct Sub {
    tx: SyncSender<String>,
    lagged: Arc<AtomicBool>,
}

/// A consumer's handle to the stream: the receiving queue plus the shared
/// `lagged` flag the producer sets when it drops this subscriber for lagging.
#[derive(Debug)]
pub struct Subscription {
    rx: Receiver<String>,
    lagged: Arc<AtomicBool>,
}

impl Broadcaster {
    /// Create an empty broadcaster.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Broadcaster {
            inner: Mutex::new(Inner {
                subs: Vec::new(),
                sticky: Sticky::default(),
            }),
        })
    }

    /// Register a new subscriber and return its [`Subscription`].
    ///
    /// The current sticky session-state (§13.1) is seeded into the new
    /// subscriber's queue *before* it joins the broadcast set, all under the one
    /// lock, so a late subscriber immediately learns the connection and pause
    /// state without waiting for the next change — and no concurrent state change
    /// can interleave (it either updated the slot we replay here, or serializes
    /// after this subscribe and arrives as an ordinary tail event).
    pub fn subscribe(&self) -> Subscription {
        let (tx, rx) = sync_channel(SUBSCRIBER_CAP);
        let lagged = Arc::new(AtomicBool::new(false));
        let mut inner = self.lock();
        // Seed the sticky snapshot first. The queue is empty and SUBSCRIBER_CAP
        // deep, so these few lines always fit; a send error only means the
        // consumer already vanished, in which case the sub is dropped on the
        // first live publish anyway.
        for line in inner.sticky.replay() {
            let _ = tx.try_send(line.clone());
        }
        inner.subs.push(Sub {
            tx,
            lagged: Arc::clone(&lagged),
        });
        Subscription { rx, lagged }
    }

    /// Publish one line to every subscriber, non-blocking.
    ///
    /// A subscriber whose queue is full is flagged lagged and dropped (its
    /// channel closes, so its consumer stops after draining what it has). A
    /// subscriber whose consumer already went away is simply removed. Both keep
    /// memory bounded and the producer un-blocked.
    pub fn publish(&self, line: &str) {
        let mut inner = self.lock();
        Self::publish_locked(&mut inner, line);
    }

    /// Publish a **session-state change** (§13.1): atomically update the sticky
    /// slot to `sticky` (the value replayed to future subscribers — `None`
    /// clears it) and broadcast `line` to every current subscriber. Doing both
    /// under one lock is what makes the on-subscribe replay race-free: a
    /// subscribe running concurrently either observes the pre-update slot and
    /// then receives this `line` as a live tail event, or observes the updated
    /// slot and skips the (now-redundant) live event — never both, never
    /// reordered.
    pub fn publish_state(&self, slot: StateSlot, sticky: Option<String>, line: &str) {
        let mut inner = self.lock();
        match slot {
            StateSlot::Connection => inner.sticky.connection = sticky,
            StateSlot::Pause => inner.sticky.pause = sticky,
        }
        Self::publish_locked(&mut inner, line);
    }

    /// Deliver one line to every subscriber under an already-held lock (the
    /// shared body of [`publish`](Self::publish) and
    /// [`publish_state`](Self::publish_state)).
    fn publish_locked(inner: &mut Inner, line: &str) {
        inner
            .subs
            .retain(|sub| match sub.tx.try_send(line.to_owned()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    sub.lagged.store(true, Ordering::SeqCst);
                    false
                }
                Err(TrySendError::Disconnected(_)) => false,
            });
    }

    /// The number of currently registered subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.lock().subs.len()
    }

    /// Drop every subscriber (used at session shutdown): closes each queue so
    /// the blocked consumer threads observe end-of-stream and exit.
    pub fn close_all(&self) {
        self.lock().subs.clear();
    }

    /// Lock the inner state, recovering a poisoned mutex rather than panicking
    /// (a producer/consumer that paniced must not wedge the whole channel).
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Subscription {
    /// Block for the next line, or `None` when the broadcaster has closed this
    /// subscription (channel dropped).
    #[must_use]
    pub fn recv(&self) -> Option<String> {
        self.rx.recv().ok()
    }

    /// Whether this subscription was dropped for falling behind (its consumer
    /// should emit a final `lagged` line before closing).
    #[must_use]
    pub fn lagged(&self) -> bool {
        self.lagged.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn publish_delivers_to_a_subscriber() {
        let b = Broadcaster::new();
        let sub = b.subscribe();
        b.publish("hello");
        assert_eq!(sub.recv().as_deref(), Some("hello"));
        assert!(!sub.lagged());
    }

    #[test]
    fn each_subscriber_gets_its_own_copy() {
        let b = Broadcaster::new();
        let a = b.subscribe();
        let c = b.subscribe();
        assert_eq!(b.subscriber_count(), 2);
        b.publish("x");
        assert_eq!(a.recv().as_deref(), Some("x"));
        assert_eq!(c.recv().as_deref(), Some("x"));
    }

    #[test]
    fn a_lagging_subscriber_is_dropped_and_flagged() {
        let b = Broadcaster::new();
        let sub = b.subscribe();
        // Fill the queue exactly to capacity: still buffered, still subscribed.
        for _ in 0..SUBSCRIBER_CAP {
            b.publish("line");
        }
        assert_eq!(b.subscriber_count(), 1);
        // One more overflows the bounded queue → the subscriber is dropped.
        b.publish("overflow");
        assert_eq!(b.subscriber_count(), 0);
        // The consumer can still drain the buffered lines, then sees the close
        // and its lagged flag.
        let mut drained = 0;
        while let Some(_line) = sub.recv() {
            drained += 1;
        }
        assert_eq!(drained, SUBSCRIBER_CAP);
        assert!(
            sub.lagged(),
            "an overflowed subscriber must be flagged lagged"
        );
    }

    #[test]
    fn a_disconnected_consumer_is_removed_on_next_publish() {
        let b = Broadcaster::new();
        let sub = b.subscribe();
        assert_eq!(b.subscriber_count(), 1);
        drop(sub); // consumer went away
        b.publish("noone-home");
        assert_eq!(b.subscriber_count(), 0);
    }

    #[test]
    fn a_late_subscriber_replays_current_sticky_state() {
        // A state change happens, then some ordinary traffic, then a late
        // subscriber attaches. It must receive the CURRENT sticky state first —
        // not the ordinary events that predate it (those it never saw).
        let b = Broadcaster::new();
        b.publish_state(StateSlot::Connection, Some("conn".to_owned()), "conn");
        b.publish("synced-before-subscribe");
        let late = b.subscribe();
        // The first thing the late subscriber sees is the replayed connection
        // state, NOT the pre-subscribe ordinary event.
        assert_eq!(late.recv().as_deref(), Some("conn"));
        // A subsequent live event tails the replay in order.
        b.publish("synced-after-subscribe");
        assert_eq!(late.recv().as_deref(), Some("synced-after-subscribe"));
    }

    #[test]
    fn sticky_replay_orders_connection_then_pause() {
        let b = Broadcaster::new();
        b.publish_state(StateSlot::Connection, Some("conn".to_owned()), "conn");
        b.publish_state(StateSlot::Pause, Some("paused".to_owned()), "paused");
        let late = b.subscribe();
        assert_eq!(late.recv().as_deref(), Some("conn"));
        assert_eq!(late.recv().as_deref(), Some("paused"));
    }

    #[test]
    fn a_state_change_replaces_its_slot_not_appends() {
        // disconnected replaces connected in the connection slot; a late
        // subscriber sees only the latest, exactly once.
        let b = Broadcaster::new();
        b.publish_state(StateSlot::Connection, Some("conn".to_owned()), "conn");
        b.publish_state(StateSlot::Connection, Some("disc".to_owned()), "disc");
        let late = b.subscribe();
        assert_eq!(late.recv().as_deref(), Some("disc"));
        // No stale "conn" lingers behind it — the next line is fresh live traffic.
        b.publish("tail");
        assert_eq!(late.recv().as_deref(), Some("tail"));
    }

    #[test]
    fn resume_clears_the_pause_slot() {
        let b = Broadcaster::new();
        b.publish_state(StateSlot::Connection, Some("conn".to_owned()), "conn");
        b.publish_state(StateSlot::Pause, Some("paused".to_owned()), "paused");
        // Resume clears the pause slot (sticky = None) while still broadcasting.
        b.publish_state(StateSlot::Pause, None, "resumed");
        let late = b.subscribe();
        // Only the connection state replays; no stale "paused".
        assert_eq!(late.recv().as_deref(), Some("conn"));
        b.publish("tail");
        assert_eq!(late.recv().as_deref(), Some("tail"));
    }

    #[test]
    fn a_state_change_after_subscribe_serializes_after_the_snapshot() {
        // The race-freedom property: a subscriber that snapshots the OLD state
        // then sees a subsequent change as a live tail event — never dropped,
        // never reordered ahead of the snapshot.
        let b = Broadcaster::new();
        b.publish_state(
            StateSlot::Connection,
            Some("conn-old".to_owned()),
            "conn-old",
        );
        let sub = b.subscribe();
        // Change AFTER subscribe: the existing subscriber gets it live.
        b.publish_state(
            StateSlot::Connection,
            Some("conn-new".to_owned()),
            "conn-new",
        );
        assert_eq!(sub.recv().as_deref(), Some("conn-old")); // snapshot first
        assert_eq!(sub.recv().as_deref(), Some("conn-new")); // then the live change
                                                             // A brand-new subscriber now snapshots the newest state.
        let late = b.subscribe();
        assert_eq!(late.recv().as_deref(), Some("conn-new"));
    }

    #[test]
    fn a_fresh_subscriber_with_no_state_replays_nothing() {
        // Before any handshake there is no sticky state; a subscriber sees only
        // live traffic (the empty-stream case is expected, not the bug).
        let b = Broadcaster::new();
        let sub = b.subscribe();
        b.publish("first-live");
        assert_eq!(sub.recv().as_deref(), Some("first-live"));
    }

    #[test]
    fn close_all_ends_every_subscription() {
        let b = Broadcaster::new();
        let sub = b.subscribe();
        b.publish("one");
        b.close_all();
        // The buffered line still drains, then the closed channel ends the loop
        // with no lag flag (a clean shutdown, not a lag).
        assert_eq!(sub.recv().as_deref(), Some("one"));
        assert_eq!(sub.recv(), None);
        assert!(!sub.lagged());
    }
}
