//! #7 (M7): the official frontend's receipt report, used as backpressure.
//!
//! `selkies-core` sends `CLIENT_FRAME_ACK <fid> <held_ms>` every 50 ms — the
//! id of the newest frame it has decoded plus how long that frame sat in its
//! queue. Upstream's comment is explicit about why the *held* number matters:
//! "the server subtracts it, so the round trip it reports stays the path's
//! rather than this timer's". Before this module we parsed neither, so the
//! only backpressure in the server was `try_send` on the fanout: by the time
//! that fired the frame had already been encoded and paid for, and a client
//! that was merely busy decoding still had every still frame pushed at it.
//!
//! What the pipeline does with it: on a still screen it stops sending the
//! still frame while the client is holding frames it has not acknowledged yet
//! (`since_ack > ACK_WINDOW`). The cadence stays (the deadline keeps
//! advancing, so the next real frame lands on a clean beat), the reference
//! chain stays valid (a *missing* frame is invisible, a mismatched one is
//! corruption), and a slow decoder stops being fed frames it will only drop.
//!
//! ## Per downlink, not per process
//!
//! A session is a *browser tab*: two tabs watching the same desktop are two
//! downlinks with two independent queues and two independent decode rates.
//! A single process-wide "newest ack" would let the fast tab's receipt
//! vouch for the slow one (and the slow one's silence would stop the fast
//! one's still frames), so the bookkeeping is keyed by session id. The
//! pipeline's verdict is then "every viewer that speaks this verb is behind":
//!
//! * a viewer that never acked is **absent**, never a veto — it may be a
//!   bundle without this verb, or a tab that just connected; it keeps getting
//!   frames (today's behaviour, unchanged);
//! * a viewer whose last ack is older than `ACK_STALE_MS` is dropped from
//!   the set (a closed tab cannot make the remaining viewers starve);
//! * when the set is empty the rule does not apply at all — which is the
//!   "the acking client went away, resume sending" recovery, without a
//!   timeout having to expire on a separate flag.
//!
//! Silence is not a verdict: until the first report no slot exists, so the
//! rule never fires for a client that does not speak this verb.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Instant;

/// A client that has not acked for this long is no longer counted: it either
/// left or stopped reporting. 3 s is ~30 reports of silence at the frontend's
/// 50 ms cadence, and comfortably above a stalled-but-alive decoder.
pub const ACK_STALE_MS: u64 = 3000;

/// How many frame sends a client may fall behind before the still stream
/// pauses for it. Four is one drain of the 4-deep fanout queue plus one in
/// flight: below that the pause would chase normal jitter.
pub const ACK_WINDOW: u32 = 4;

/// Session id used for reports that carry no downlink context (the WebRTC
/// control channel). It behaves like one more viewer in the set.
const DEFAULT_SESSION: u64 = u64::MAX;

static T0: OnceLock<Instant> = OnceLock::new();

fn t0() -> &'static Instant {
    T0.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    t0().elapsed().as_millis() as u64
}

#[derive(Clone, Copy)]
struct Slot {
    /// Newest acknowledged frame id.
    fid: u32,
    /// Queue time the client reported for it.
    held_ms: u32,
    /// Monotonic per-slot ack counter; a change means "an ack arrived".
    epoch: u64,
    /// When the newest ack arrived, in ms since `t0`.
    at_ms: u64,
    /// Frame sends since that ack.
    since_ack: u32,
}

/// Aggregate view, kept for the log line and for callers that want the
/// numbers without caring which downlink produced them.
#[derive(Clone, Copy, Debug, Default)]
pub struct AckState {
    /// Newest acknowledged frame id across all live slots.
    pub fid: u32,
    /// Largest queue time reported by any live slot.
    pub held_ms: u32,
    /// Sum of per-slot ack counters; a change means "an ack arrived".
    pub epoch: u64,
    /// False until at least one slot has ever spoken.
    pub ever: bool,
    /// Age of the newest ack; `u64::MAX` until the first one.
    pub age_ms: u64,
    /// Largest `since_ack` among live slots: how far the slowest viewer is
    /// behind. This is what the log prints as `ackgap`.
    pub since_ack: u32,
    /// Number of live (fresh) slots.
    pub slots: u32,
}

static SLOTS: Mutex<Option<HashMap<u64, Slot>>> = Mutex::new(None);

fn with_slots<R>(f: impl FnOnce(&mut HashMap<u64, Slot>) -> R) -> R {
    let mut guard = match SLOTS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    f(guard.get_or_insert_with(HashMap::new))
}

/// Drop slots that stopped reporting, so a closed tab cannot hold the
/// "everyone is behind" verdict forever.
fn prune(map: &mut HashMap<u64, Slot>) {
    let now = now_ms();
    map.retain(|_, slot| now.saturating_sub(slot.at_ms) < ACK_STALE_MS);
}

/// One `CLIENT_FRAME_ACK` line, attributed to the downlink that sent it.
pub fn record_for(session: u64, fid: u32, held_ms: u32) {
    let first = with_slots(|map| {
        prune(map);
        let now = now_ms();
        match map.get_mut(&session) {
            Some(slot) => {
                slot.fid = fid;
                slot.held_ms = held_ms;
                slot.epoch += 1;
                slot.at_ms = now;
                slot.since_ack = 0;
                false
            }
            None => {
                map.insert(
                    session,
                    Slot { fid, held_ms, epoch: 1, at_ms: now, since_ack: 0 },
                );
                true
            }
        }
    });
    if first {
        log::info!(
            "client frame ack: first report from downlink {session} fid={fid} held={held_ms}ms (backpressure armed)"
        );
    }
}

/// Report with no downlink context (WebRTC control channel).
pub fn record(fid: u32, held_ms: u32) {
    record_for(DEFAULT_SESSION, fid, held_ms);
}

/// Called once per still frame *attempt*: every live slot falls one further
/// frame behind until it speaks again.
pub fn note_frame() {
    with_slots(|map| {
        prune(map);
        for slot in map.values_mut() {
            slot.since_ack = slot.since_ack.saturating_add(1);
        }
    });
}

/// Should the still stream pause? Only when there is at least one live
/// acking viewer **and every** live acking viewer is behind.
pub fn behind() -> bool {
    with_slots(|map| {
        prune(map);
        !map.is_empty() && map.values().all(|slot| slot.since_ack > ACK_WINDOW)
    })
}

/// Aggregate over live slots. Cheap enough for the 5 s log line.
pub fn snapshot() -> AckState {
    with_slots(|map| {
        prune(map);
        let now = now_ms();
        let mut out = AckState { age_ms: u64::MAX, ..AckState::default() };
        out.slots = map.len() as u32;
        for slot in map.values() {
            out.ever = true;
            out.fid = out.fid.max(slot.fid);
            out.held_ms = out.held_ms.max(slot.held_ms);
            out.epoch += slot.epoch;
            out.since_ack = out.since_ack.max(slot.since_ack);
            out.age_ms = out.age_ms.min(now.saturating_sub(slot.at_ms));
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests share one registry, so each uses its own session ids.
    #[test]
    fn a_late_report_updates_state_and_arms_it() {
        let before = snapshot();
        record(17, 12);
        let after = snapshot();
        assert!(after.fid >= 17);
        assert!(after.held_ms >= 12);
        assert!(after.epoch > before.epoch);
        assert!(after.ever);
        assert_eq!(after.since_ack, 0, "a report resets the caller's gap");
    }

    #[test]
    fn one_behind_viewer_does_not_pause_another() {
        let fast = 9001;
        let slow = 9002;
        record_for(fast, 1, 0);
        record_for(slow, 1, 0);
        for _ in 0..10 {
            note_frame();
        }
        // The fast viewer catches up, the slow one never reports again.
        record_for(fast, 11, 0);
        assert!(
            !behind(),
            "a caught-up viewer must keep the still stream alive"
        );
        // Now the fast one falls behind as well: everyone live is behind.
        for _ in 0..10 {
            note_frame();
        }
        assert!(behind());
    }

    #[test]
    fn a_viewer_that_never_acked_is_not_a_veto() {
        // 9003 never reports: it is absent from the set, not a veto.
        record_for(9004, 1, 0);
        for _ in 0..10 {
            note_frame();
        }
        assert!(behind(), "absence is not a veto");
    }
}
