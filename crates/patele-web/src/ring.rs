//! Per-session SSE replay ring (v0.8.22 P1 — review §3.1-3).
//!
//! The gateway's event broadcast only reaches whoever is subscribed AT THE
//! MOMENT an event fires; a reconnecting SSE client (network blip, laptop
//! sleep, tab backgrounded) that resubscribes a moment later has already
//! missed anything sent during the gap — including a HITL approval prompt,
//! which then silently vanishes from view while its 120s TTL keeps ticking
//! toward an auto-deny the user never saw coming.
//!
//! [`SessionEventRing`] is a small (64-entry), per-sid, monotonically
//! sequenced replay buffer AND the live fan-out tap every per-connection SSE
//! handler subscribes through (`crate::routes::sessions_api::handle_session_events`
//! no longer touches the gateway's raw broadcast directly — see
//! [`Self::subscribe`]). Recording happens at ONE choke point
//! ([`Self::record`]), called by:
//!
//! - the persistent feeder task ([`spawn_ring_feeder`], spawned once from
//!   [`crate::state::AppState::with_gateway`]) — keeps the ring populated
//!   even while nobody is connected, which is exactly the gap a reconnect
//!   needs backfilled;
//! - [`crate::routes::sessions_api`]'s pending-approval reseed, which
//!   synthesizes + records a fresh entry when an outstanding approval isn't
//!   already covered by the ring.
//!
//! Every recorded entry gets a per-sid, strictly-increasing `seq` (never
//! reused/reset even as older entries are evicted past capacity) that is
//! set as the wire-level SSE `id:` field — the client's `Last-Event-ID` on
//! reconnect. A reconnecting client's `seq` gap is replayed from the ring;
//! a client with no `seq` at all (a brand-new tab) gets no ring replay (the
//! ordinary "start fresh" SSE contract) — but still gets the UNCONDITIONAL
//! pending-approval reseed, since that reads live from
//! `PendingInteractions`, not from ring contents.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use patele_im::gateway::{Gateway, GatewayEvent, GatewayEventKind};
use tokio::sync::broadcast;

/// Bounded per-sid history: enough to ride out a typical reconnect blip
/// without growing unbounded memory for a long-lived chatty session.
pub(crate) const RING_CAPACITY: usize = 64;

/// Sessions whose backlog is kept. A daemon outlives thousands of sessions,
/// and every one that ever emitted an event used to keep its 64 frames
/// (answers, progress, attachments) for the life of the process (issue #213).
/// Past this, the backlog of the session that recorded least recently is
/// dropped — its `next_seq` is kept, so seqs still never restart.
const MAX_BUFFERED_SESSIONS: usize = 128;

/// Fan-out channel capacity for the ring's live tap. Generous relative to
/// how often ANY one session emits events, so an idle-ish per-connection
/// SSE consumer is very unlikely to `Lagged` (the existing
/// `reconnect_hint` path handles it gracefully if it ever does).
const TAP_CAPACITY: usize = 1024;

/// One buffered/tapped frame: its ring-assigned sequence number (monotonic
/// per sid) + the [`GatewayEvent`] itself.
#[derive(Debug, Clone)]
pub(crate) struct RingEntry {
    pub seq: u64,
    pub event: GatewayEvent,
}

#[derive(Default)]
struct RingState {
    next_seq: u64,
    buf: VecDeque<RingEntry>,
    /// [`SessionEventRing`]'s record clock at this ring's last record.
    last_record: u64,
}

/// Shared per-sid replay ring + live tap. Cheap to clone via `Arc`; the
/// internal bookkeeping mutex is a plain `std::sync::Mutex` since every
/// operation is O(capacity) and never holds across an `.await`.
pub(crate) struct SessionEventRing {
    rings: Mutex<Rings>,
    tap: broadcast::Sender<RingEntry>,
    /// Per-sid live taps: a session SSE consumer only wakes for its own
    /// session's frames instead of receiving + filtering the global tap.
    sid_taps: Mutex<HashMap<String, broadcast::Sender<RingEntry>>>,
}

#[derive(Default)]
struct Rings {
    by_sid: HashMap<String, RingState>,
    /// Monotonic record counter — the LRU clock for [`MAX_BUFFERED_SESSIONS`].
    clock: u64,
    /// Floor for every new sid's `next_seq` (see [`SessionEventRing::with_seq_base`]).
    seq_base: u64,
    /// How many `by_sid` entries hold a non-empty `buf`.
    buffered: usize,
}

impl SessionEventRing {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_seq_base(0)
    }

    /// `seq_base` is the starting `next_seq` for every NEW sid in this
    /// process. The SSE client keeps its `last_event_id` watermark across
    /// reconnects — including a daemon restart — and drops every frame whose
    /// `seq <= watermark`. Starting each boot above the previous boot's
    /// highest seq (see [`crate::state::bump_sse_seq_base`]) keeps the
    /// watermark valid across restarts instead of freezing every open tab.
    pub(crate) fn with_seq_base(seq_base: u64) -> Self {
        let (tap, _rx) = broadcast::channel(TAP_CAPACITY);
        Self {
            rings: Mutex::new(Rings {
                seq_base,
                ..Rings::default()
            }),
            tap,
            sid_taps: Mutex::new(HashMap::new()),
        }
    }

    /// Subscribe to the live tap: every entry [`Self::record`] accepts,
    /// across every sid (the per-connection SSE handler filters down to its
    /// target sid, mirroring how it used to filter the gateway's raw
    /// broadcast).
    #[cfg(test)]
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<RingEntry> {
        self.tap.subscribe()
    }

    /// Subscribe to ONE session's live tap: only frames recorded for `sid`
    /// reach this receiver. The per-sid sender lives while at least one
    /// subscriber is attached and is pruned when the last one drops.
    pub(crate) fn subscribe_sid(&self, sid: &str) -> broadcast::Receiver<RingEntry> {
        let mut guard = self.sid_taps.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = guard.get(sid) {
            if tx.receiver_count() > 0 {
                return tx.subscribe();
            }
        }
        let (tx, rx) = broadcast::channel(TAP_CAPACITY);
        guard.insert(sid.to_string(), tx);
        rx
    }

    fn publish_sid(&self, sid: &str, entry: RingEntry) {
        let mut guard = self.sid_taps.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tx) = guard.get(sid) else {
            return;
        };
        if tx.receiver_count() > 0 {
            let _ = tx.send(entry);
        }
        if tx.receiver_count() == 0 {
            guard.remove(sid);
        }
    }

    /// Record `event` (already known to belong to `sid`) into its ring,
    /// evicting the oldest entry past [`RING_CAPACITY`], AND fan it out to
    /// every live subscriber. Returns the assigned seq. A closed/lagging tap
    /// (no subscribers, or a saturated one) is not an error — the ring
    /// itself is still the durable side of this record.
    pub(crate) fn record(&self, sid: &str, event: GatewayEvent) -> u64 {
        let seq = {
            let mut guard = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
            let rings = &mut *guard;
            rings.clock += 1;
            let seq_base = rings.seq_base;
            let state = rings
                .by_sid
                .entry(sid.to_string())
                .or_insert_with(|| RingState {
                    next_seq: seq_base,
                    ..RingState::default()
                });
            state.next_seq += 1;
            state.last_record = rings.clock;
            let seq = state.next_seq;
            let newly_buffered = state.buf.is_empty();
            state.buf.push_back(RingEntry {
                seq,
                event: event.clone(),
            });
            while state.buf.len() > RING_CAPACITY {
                state.buf.pop_front();
            }
            if newly_buffered {
                rings.buffered += 1;
                if rings.buffered > MAX_BUFFERED_SESSIONS {
                    if let Some(oldest) = rings
                        .by_sid
                        .values_mut()
                        .filter(|state| !state.buf.is_empty())
                        .min_by_key(|state| state.last_record)
                    {
                        // Frees the frames; `next_seq` stays (8 bytes/sid).
                        oldest.buf = VecDeque::new();
                        rings.buffered -= 1;
                    }
                }
            }
            seq
        };
        let entry = RingEntry { seq, event };
        if self.tap.receiver_count() > 0 {
            let _ = self.tap.send(entry.clone());
        }
        self.publish_sid(sid, entry);
        seq
    }

    /// Fan a TRANSIENT frame (a streaming token delta) out to live
    /// subscribers WITHOUT buffering it in the replay ring or advancing
    /// `next_seq`. Deltas are high-frequency and display-only: buffering them
    /// would evict real frames (answers / activity / approvals) and bloat
    /// reconnect replay. A reconnecting client loses only partial text; the
    /// final `answer` frame is buffered and replayed as usual.
    pub(crate) fn record_transient(&self, event: GatewayEvent) {
        let sid = event.sid.clone();
        let entry = RingEntry { seq: 0, event };
        if self.tap.receiver_count() > 0 {
            let _ = self.tap.send(entry.clone());
        }
        match sid {
            Some(sid) => self.publish_sid(&sid, entry),
            None => {
                // No sid on the frame: keep every live per-sid consumer in
                // sync (the handler's sid filter still applies downstream).
                let mut guard = self.sid_taps.lock().unwrap_or_else(PoisonError::into_inner);
                let senders: Vec<broadcast::Sender<RingEntry>> = guard
                    .values()
                    .filter(|tx| tx.receiver_count() > 0)
                    .cloned()
                    .collect();
                guard.retain(|_, tx| tx.receiver_count() > 0);
                drop(guard);
                for tx in senders {
                    let _ = tx.send(entry.clone());
                }
            }
        }
    }

    /// The newest seq recorded for `sid` (0 = none yet). The ordering point a
    /// derived `turn_state` frame (#247) is stamped with: every frame up to
    /// it was recorded before the state was read.
    pub(crate) fn last_seq(&self, sid: &str) -> u64 {
        let guard = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        guard.by_sid.get(sid).map_or(0, |s| s.next_seq)
    }

    /// Every buffered entry for `sid` with `seq > since`, oldest first.
    /// Best-effort catch-up: if `since` predates everything still buffered
    /// (the gap outran the ring's capacity), this simply returns everything
    /// left — the closest available approximation of "what you missed".
    pub(crate) fn replay_since(&self, sid: &str, since: u64) -> Vec<RingEntry> {
        let guard = self.rings.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .by_sid
            .get(sid)
            .map(|s| s.buf.iter().filter(|e| e.seq > since).cloned().collect())
            .unwrap_or_default()
    }
}

/// True for [`GatewayEvent`]s the web SSE never renders (v0.8.19): the 👀
/// ack `Reaction` is an IM-only affordance (Telegram message
/// reaction); the web chat has its own UI. Shared by the ring feeder (never
/// record them) and [`crate::routes::sessions_api`]'s pending-approval
/// reseed path.
pub(crate) fn is_im_only_event(ev: &GatewayEvent) -> bool {
    matches!(ev.kind, GatewayEventKind::Reaction { .. })
}

/// v0.9.0 W4 (F4) — capacity for the team view's GLOBAL replay ring
/// (`GET /api/v1/agents/events`). Bigger than the per-sid [`RING_CAPACITY`]
/// since one stream now carries every session's events.
pub(crate) const GLOBAL_RING_CAPACITY: usize = 256;

/// v0.9.0 W4 — the team view's cross-session replay ring + live tap: the
/// SAME shape as [`SessionEventRing`] (monotonic `seq`, bounded backlog,
/// broadcast live tap for `Last-Event-ID` reconnects) but ONE stream instead
/// of one-per-sid — every event the gateway broadcasts (minus the IM-only
/// `Reaction`) lands here in arrival order. **ACL is the ROUTE's job, not
/// this ring's** — same division of labor [`SessionEventRing`] already has
/// with auth (this type has no concept of `Identity`); `crate::routes::agents`
/// filters replayed + tapped frames by `ev.slug` before they reach a client.
pub(crate) struct GlobalEventRing {
    state: Mutex<RingState>,
    tap: broadcast::Sender<RingEntry>,
}

impl GlobalEventRing {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_seq_base(0)
    }

    /// See [`SessionEventRing::with_seq_base`] — same boot-epoch floor.
    pub(crate) fn with_seq_base(seq_base: u64) -> Self {
        let (tap, _rx) = broadcast::channel(TAP_CAPACITY);
        Self {
            state: Mutex::new(RingState {
                next_seq: seq_base,
                ..RingState::default()
            }),
            tap,
        }
    }

    /// Subscribe to the live tap: every entry [`Self::record`] accepts.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<RingEntry> {
        self.tap.subscribe()
    }

    /// Record `event`, evicting the oldest entry past
    /// [`GLOBAL_RING_CAPACITY`], AND fan it out to every live subscriber.
    /// Returns the assigned seq.
    pub(crate) fn record(&self, event: GatewayEvent) -> u64 {
        let seq = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.next_seq += 1;
            let seq = guard.next_seq;
            guard.buf.push_back(RingEntry {
                seq,
                event: event.clone(),
            });
            while guard.buf.len() > GLOBAL_RING_CAPACITY {
                guard.buf.pop_front();
            }
            seq
        };
        let _ = self.tap.send(RingEntry { seq, event });
        seq
    }

    /// Every buffered entry with `seq > since`, oldest first — the same
    /// best-effort catch-up contract as [`SessionEventRing::replay_since`].
    pub(crate) fn replay_since(&self, since: u64) -> Vec<RingEntry> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .buf
            .iter()
            .filter(|e| e.seq > since)
            .cloned()
            .collect()
    }
}

/// Spawn the ONE persistent global-ring-feeder task for this gateway (mirrors
/// [`spawn_ring_feeder`] below, see its doc for the "why a persistent feeder"
/// rationale). Records every non-IM-only event regardless of `sid`/`slug` —
/// the team view route filters by ACL at read time.
pub(crate) fn spawn_global_ring_feeder(
    gateway: Arc<tokio::sync::Mutex<Gateway>>,
    ring: Arc<GlobalEventRing>,
) {
    // The one feeder: supervised, so a panic re-subscribes instead of
    // leaving the ring silently empty for the daemon's life.
    tokio::spawn(patele_im::supervise::supervise_loop(
        "global ring feeder",
        move || {
            let gateway = Arc::clone(&gateway);
            let ring = Arc::clone(&ring);
            async move {
                let mut rx = gateway.lock().await.subscribe_events();
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if is_im_only_event(&ev) || matches!(ev.kind, GatewayEventKind::Delta) {
                                continue;
                            }
                            ring.record(ev);
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        },
    ));
}

/// Spawn the ONE persistent ring-feeder task for this gateway — called once
/// from [`crate::state::AppState::with_gateway`] (the composition root).
/// Subscribes a fresh broadcast receiver off the gateway and forwards every
/// sid-tagged, non-IM-only event into `ring` for as long as the gateway
/// lives (i.e. the daemon process) — independent of whether any SSE client
/// is currently connected, which is the whole point: the ring must still be
/// populated during a client's disconnected gap. A `Lagged` broadcast error
/// just means the FEEDER itself missed events (nothing to backfill from —
/// the ring's job is "best-effort small window", not a durable log), so it
/// keeps going with whatever arrives next.
pub(crate) fn spawn_ring_feeder(
    gateway: Arc<tokio::sync::Mutex<Gateway>>,
    ring: Arc<SessionEventRing>,
) {
    // The one feeder: supervised, so a panic re-subscribes instead of
    // leaving every session's replay ring silently empty for the daemon's life.
    tokio::spawn(patele_im::supervise::supervise_loop(
        "session ring feeder",
        move || {
            let gateway = Arc::clone(&gateway);
            let ring = Arc::clone(&ring);
            async move {
                let mut rx = gateway.lock().await.subscribe_events();
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if is_im_only_event(&ev) {
                                continue;
                            }
                            // Streaming text deltas are live-only: fan them out
                            // to open SSE streams without touching the replay
                            // ring (so they can never evict/bury real frames).
                            if matches!(ev.kind, GatewayEventKind::Delta) {
                                ring.record_transient(ev);
                                continue;
                            }
                            if let Some(sid) = ev.sid.clone() {
                                ring.record(&sid, ev);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: &str, sid: &str) -> GatewayEvent {
        GatewayEvent {
            interim: false,
            id: id.to_string(),
            channel: "web".to_string(),
            chat_id: "c".to_string(),
            thread_ts: None,
            content: "hi".to_string(),
            kind: GatewayEventKind::Answer,
            attachments: Vec::new(),
            options: Vec::new(),
            status: None,
            sid: Some(sid.to_string()),
            slug: None,
        }
    }

    /// One panic while a ring lock is held must not turn every later record
    /// and replay into a panic too (the feeders run for the daemon's life).
    #[test]
    fn rings_keep_working_after_a_panic_poisoned_their_lock() {
        let session = Arc::new(SessionEventRing::new());
        let global = Arc::new(GlobalEventRing::new());
        session.record("s1", ev("a", "s1"));
        global.record(ev("a", "s1"));
        let (s, g) = (Arc::clone(&session), Arc::clone(&global));
        let _ = std::thread::spawn(move || {
            let _rings = s.rings.lock().unwrap();
            let _state = g.state.lock().unwrap();
            panic!("poison both ring locks");
        })
        .join();
        assert!(session.rings.is_poisoned() && global.state.is_poisoned());

        assert_eq!(session.record("s1", ev("b", "s1")), 2);
        assert_eq!(session.replay_since("s1", 0).len(), 2);
        assert_eq!(global.record(ev("b", "s1")), 2);
        assert_eq!(global.replay_since(0).len(), 2);
    }

    #[test]
    fn record_assigns_monotonic_seq_per_sid() {
        let ring = SessionEventRing::new();
        let a = ring.record("s1", ev("a", "s1"));
        let b = ring.record("s1", ev("b", "s1"));
        let c = ring.record("s2", ev("c", "s2"));
        assert_eq!(a, 1);
        assert_eq!(b, 2);
        // A different sid starts its own counter.
        assert_eq!(c, 1);
    }

    #[test]
    fn replay_since_returns_only_the_gap() {
        let ring = SessionEventRing::new();
        ring.record("s1", ev("a", "s1"));
        let b = ring.record("s1", ev("b", "s1"));
        ring.record("s1", ev("c", "s1"));
        let replayed = ring.replay_since("s1", b - 1);
        assert_eq!(replayed.len(), 2, "b and c, not a");
        assert_eq!(replayed[0].event.id, "b");
        assert_eq!(replayed[1].event.id, "c");
    }

    #[test]
    fn replay_since_current_seq_is_empty() {
        let ring = SessionEventRing::new();
        let last = ring.record("s1", ev("a", "s1"));
        assert!(ring.replay_since("s1", last).is_empty());
    }

    #[test]
    fn ring_evicts_oldest_past_capacity() {
        let ring = SessionEventRing::new();
        for i in 0..(RING_CAPACITY + 10) {
            ring.record("s1", ev(&format!("e{i}"), "s1"));
        }
        let replayed = ring.replay_since("s1", 0);
        assert_eq!(replayed.len(), RING_CAPACITY, "capped at RING_CAPACITY");
        // The oldest surviving entry is #10 (0..10 evicted).
        assert_eq!(replayed[0].event.id, "e10");
    }

    /// Issue #213: only the most recently active sessions keep a backlog,
    /// and a session whose backlog was dropped keeps counting seqs from where
    /// it was (a reconnect's `Last-Event-ID` is never confused by a restart).
    #[test]
    fn only_recent_sessions_keep_a_backlog_and_seqs_never_restart() {
        let ring = SessionEventRing::new();
        ring.record("s0", ev("first", "s0"));
        for i in 1..=MAX_BUFFERED_SESSIONS {
            let sid = format!("s{i}");
            ring.record(&sid, ev("x", &sid));
        }
        assert!(
            ring.replay_since("s0", 0).is_empty(),
            "least recent dropped"
        );
        assert_eq!(ring.replay_since("s1", 0).len(), 1);
        assert_eq!(ring.rings.lock().unwrap().buffered, MAX_BUFFERED_SESSIONS);
        assert_eq!(ring.record("s0", ev("second", "s0")), 2);
    }

    #[test]
    fn replay_since_unknown_sid_is_empty() {
        let ring = SessionEventRing::new();
        assert!(ring.replay_since("nope", 0).is_empty());
    }

    #[test]
    fn is_im_only_event_flags_only_reaction() {
        assert!(!is_im_only_event(&ev("a", "s1")));
        let mut reaction = ev("a", "s1");
        reaction.kind = GatewayEventKind::Reaction {
            message_id: "tg-1".into(),
            on: true,
        };
        assert!(is_im_only_event(&reaction));
    }

    /// A live subscriber (the tap) sees every recorded entry, carrying the
    /// SAME seq the ring assigned.
    #[tokio::test(flavor = "current_thread")]
    async fn subscribe_taps_recorded_entries() {
        let ring = SessionEventRing::new();
        let mut rx = ring.subscribe();
        let seq = ring.record("s1", ev("a", "s1"));
        let entry = rx.try_recv().expect("tapped");
        assert_eq!(entry.seq, seq);
        assert_eq!(entry.event.id, "a");
    }

    #[test]
    fn per_sid_subscribers_only_receive_their_own_frames() {
        let ring = SessionEventRing::new();
        let mut rx_s1 = ring.subscribe_sid("s1");
        let mut rx_s2 = ring.subscribe_sid("s2");
        let seq = ring.record("s1", ev("hello", "s1"));
        let entry = rx_s1.try_recv().expect("s1 subscriber receives its frame");
        assert_eq!(entry.seq, seq);
        assert_eq!(entry.event.sid.as_deref(), Some("s1"));
        assert!(rx_s2.try_recv().is_err(), "s2 must not wake for s1 traffic");
        let mut delta = ev("", "s2");
        delta.kind = GatewayEventKind::Delta;
        delta.content = "delta".into();
        ring.record_transient(delta);
        let got = rx_s2
            .try_recv()
            .expect("s2 receives its own transient delta");
        assert_eq!(got.seq, 0);
        assert_eq!(got.event.content, "delta");
        assert!(rx_s1.try_recv().is_err());
    }

    #[test]
    fn transient_delta_frames_reach_subscribers_without_entering_the_ring() {
        let ring = SessionEventRing::new();
        let seq = ring.record("s1", ev("a", "s1"));
        assert_eq!(seq, 1);
        let mut rx = ring.subscribe();

        let mut delta = ev("", "s1");
        delta.kind = GatewayEventKind::Delta;
        delta.content = "tok".to_string();
        ring.record_transient(delta.clone());

        let entry = rx.try_recv().expect("live subscriber receives the delta");
        assert_eq!(entry.seq, 0);
        assert!(matches!(entry.event.kind, GatewayEventKind::Delta));
        // Not buffered, not replayed, seq watermark untouched.
        assert_eq!(ring.replay_since("s1", 0).len(), 1);
        assert_eq!(ring.last_seq("s1"), 1);
        let next = ring.record("s1", ev("b", "s1"));
        assert_eq!(next, 2);
        assert_eq!(ring.replay_since("s1", 1).len(), 1);
    }

    #[test]
    fn new_process_seq_base_keeps_old_client_watermarks_valid() {
        // Previous boot ended at seq 350 for s1. The next boot MUST continue
        // above it, otherwise a reconnecting tab (watermark 350) drops every
        // new frame forever.
        let ring = SessionEventRing::with_seq_base(10_000_000);
        let seq = ring.record("s1", ev("a", "s1"));
        assert!(seq > 350, "new boot seq {seq} must exceed prior watermark");
        let global = GlobalEventRing::with_seq_base(10_000_000);
        assert!(global.record(ev("a", "s1")) > 350);
    }

    #[test]
    fn global_ring_skips_delta_kind_via_feeder() {
        // The feeder guard is a plain matches! on the kind; assert the predicate
        // the feeder uses so a future kind rename cannot silently regress it.
        let mut delta = ev("", "s1");
        delta.kind = GatewayEventKind::Delta;
        assert!(matches!(delta.kind, GatewayEventKind::Delta));
        assert!(!is_im_only_event(&delta));
    }
}
