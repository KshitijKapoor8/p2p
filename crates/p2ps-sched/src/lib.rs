//! Chunk schedulers (DESIGN §7). Trait FROZEN at interface-freeze commit.

use p2ps_proto::{PeerId, Seq};
use std::collections::HashMap;

/// A missing chunk that at least one neighbor holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub seq: Seq,
    /// Playback deadline (CLOCK_MONOTONIC ns): `pub(seq) + delta`.
    pub deadline_ns: u64,
    /// Neighbors currently advertising this seq (sorted ascending).
    pub holders: Vec<PeerId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchedKind {
    Random,
    RarestFirst,
    Edf,
    /// EDF for the `urgent` most-urgent candidates, rarest-first for the rest.
    Hybrid { urgent: usize },
}

pub trait Scheduler: Send {
    /// Reorder `cands` in place, most-wanted first. Must be deterministic given the RNG state.
    fn order(&mut self, now_ns: u64, cands: &mut Vec<Candidate>);
}

/// Construct a scheduler with its own seeded RNG.
pub fn make(kind: SchedKind, seed: u64) -> Box<dyn Scheduler> {
    let _ = (kind, seed);
    todo!("rust-implementer: sched")
}

/// Shared (scheduler-independent) neighbor assignment: walk `ordered`, give each candidate to the
/// holder with the fewest in-flight requests that is below `cap`; ties broken by `tiebreak`
/// (seeded RNG supplied by the caller). Updates `inflight`. Returns `(seq, neighbor)` pairs.
pub fn assign(
    ordered: &[Candidate],
    inflight: &mut HashMap<PeerId, usize>,
    cap: usize,
    tiebreak: &mut dyn FnMut(usize) -> usize,
) -> Vec<(Seq, PeerId)> {
    let _ = (ordered, inflight, cap, tiebreak);
    todo!("rust-implementer: sched")
}
