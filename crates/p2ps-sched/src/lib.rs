//! Chunk schedulers (DESIGN §7). Trait FROZEN at interface-freeze commit.

use p2ps_proto::{PeerId, Seq};
use rand::seq::SliceRandom;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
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
    Hybrid {
        urgent: usize,
    },
}

pub trait Scheduler: Send {
    /// Reorder `cands` in place, most-wanted first. Must be deterministic given the RNG state.
    fn order(&mut self, now_ns: u64, cands: &mut Vec<Candidate>);
}

struct Sched {
    kind: SchedKind,
    rng: ChaCha8Rng,
}

/// Seeded shuffle followed by a stable sort on holder count: rarest first, ties random but
/// deterministic given the RNG state.
fn rarest_first(rng: &mut ChaCha8Rng, cands: &mut [Candidate]) {
    cands.shuffle(rng);
    cands.sort_by_key(|c| c.holders.len());
}

fn edf(cands: &mut [Candidate]) {
    cands.sort_by_key(|c| (c.deadline_ns, c.seq));
}

impl Scheduler for Sched {
    fn order(&mut self, _now_ns: u64, cands: &mut Vec<Candidate>) {
        match self.kind {
            SchedKind::Random => cands.shuffle(&mut self.rng),
            SchedKind::RarestFirst => rarest_first(&mut self.rng, cands),
            SchedKind::Edf => edf(cands),
            SchedKind::Hybrid { urgent } => {
                edf(cands);
                let split = urgent.min(cands.len());
                rarest_first(&mut self.rng, &mut cands[split..]);
            }
        }
    }
}

/// Construct a scheduler with its own seeded RNG.
pub fn make(kind: SchedKind, seed: u64) -> Box<dyn Scheduler> {
    Box::new(Sched {
        kind,
        rng: ChaCha8Rng::seed_from_u64(seed),
    })
}

fn load(inflight: &HashMap<PeerId, usize>, p: PeerId) -> usize {
    inflight.get(&p).copied().unwrap_or(0)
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
    let mut out = Vec::new();
    for c in ordered {
        let Some(min) = c
            .holders
            .iter()
            .map(|&p| load(inflight, p))
            .filter(|&l| l < cap)
            .min()
        else {
            continue;
        };
        let mut ties: Vec<PeerId> = c
            .holders
            .iter()
            .copied()
            .filter(|&p| load(inflight, p) == min)
            .collect();
        ties.sort_unstable();
        ties.dedup();
        let pick = if ties.len() == 1 {
            ties[0]
        } else {
            ties[tiebreak(ties.len()) % ties.len()]
        };
        *inflight.entry(pick).or_insert(0) += 1;
        out.push((c.seq, pick));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(seq: Seq, deadline_ns: u64, holders: &[PeerId]) -> Candidate {
        Candidate {
            seq,
            deadline_ns,
            holders: holders.to_vec(),
        }
    }

    fn sample() -> Vec<Candidate> {
        vec![
            cand(0, 500, &[1, 2, 3]),
            cand(1, 100, &[1]),
            cand(2, 300, &[1, 2]),
            cand(3, 200, &[1, 2, 3, 4]),
            cand(4, 400, &[2]),
            cand(5, 100, &[3, 4]),
        ]
    }

    fn run(kind: SchedKind, seed: u64) -> Vec<Seq> {
        let mut s = make(kind, seed);
        let mut c = sample();
        s.order(0, &mut c);
        c.iter().map(|c| c.seq).collect()
    }

    fn holder_count(seq: Seq) -> usize {
        sample()[seq as usize].holders.len()
    }

    #[test]
    fn random_is_permutation_and_deterministic() {
        let a = run(SchedKind::Random, 7);
        assert_eq!(a, run(SchedKind::Random, 7));
        let mut sorted = a.clone();
        sorted.sort();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5]);
        assert!((0..20).any(|s| run(SchedKind::Random, s) != a));
    }

    #[test]
    fn rarest_first_orders_by_holder_count() {
        for seed in 0..20 {
            let lens: Vec<usize> = run(SchedKind::RarestFirst, seed)
                .into_iter()
                .map(holder_count)
                .collect();
            assert!(lens.windows(2).all(|w| w[0] <= w[1]), "{lens:?}");
        }
        // Seqs 1 and 4 both have one holder; the tie is broken differently across seeds.
        let firsts: std::collections::HashSet<Seq> =
            (0..20).map(|s| run(SchedKind::RarestFirst, s)[0]).collect();
        assert_eq!(firsts.len(), 2);
    }

    #[test]
    fn edf_orders_by_deadline_then_seq() {
        assert_eq!(run(SchedKind::Edf, 1), vec![1, 5, 3, 2, 4, 0]);
        assert_eq!(run(SchedKind::Edf, 99), vec![1, 5, 3, 2, 4, 0]);
    }

    #[test]
    fn hybrid_boundary() {
        for seed in 0..20 {
            let o = run(SchedKind::Hybrid { urgent: 3 }, seed);
            assert_eq!(&o[..3], &[1, 5, 3]);
            // Rest {0 (3 holders), 2 (2), 4 (1)} rarest-first.
            assert_eq!(&o[3..], &[4, 2, 0]);
        }
        assert_eq!(
            run(SchedKind::Hybrid { urgent: 100 }, 3),
            run(SchedKind::Edf, 3)
        );
        let lens: Vec<usize> = run(SchedKind::Hybrid { urgent: 0 }, 3)
            .into_iter()
            .map(holder_count)
            .collect();
        assert!(lens.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn same_seed_same_sequence_of_orders() {
        let mut a = make(SchedKind::Hybrid { urgent: 1 }, 42);
        let mut b = make(SchedKind::Hybrid { urgent: 1 }, 42);
        for _ in 0..10 {
            let mut ca = sample();
            let mut cb = sample();
            a.order(0, &mut ca);
            b.order(0, &mut cb);
            assert_eq!(ca, cb);
        }
    }

    #[test]
    fn assign_respects_cap_and_skips() {
        let cands = vec![
            cand(0, 0, &[1]),
            cand(1, 0, &[1]),
            cand(2, 0, &[1]),
            cand(3, 0, &[1, 2]),
        ];
        let mut inf = HashMap::from([(2, 2usize)]);
        let out = assign(&cands, &mut inf, 2, &mut |_| 0);
        // Peer 1 takes seqs 0 and 1 then is full; peer 2 is already at cap.
        assert_eq!(out, vec![(0, 1), (1, 1)]);
        assert_eq!(inf[&1], 2);
        assert_eq!(inf[&2], 2);
    }

    #[test]
    fn assign_prefers_least_loaded() {
        let cands = vec![cand(0, 0, &[1, 2, 3])];
        let mut inf = HashMap::from([(1, 3usize), (2, 1), (3, 2)]);
        let out = assign(&cands, &mut inf, 4, &mut |_| panic!("no tie expected"));
        assert_eq!(out, vec![(0, 2)]);
        assert_eq!(inf[&2], 2);

        // A holder missing from the map counts as 0 in flight.
        let cands = vec![cand(5, 0, &[1, 2, 3])];
        let mut inf = HashMap::from([(1, 3usize), (2, 1)]);
        let out = assign(&cands, &mut inf, 4, &mut |_| panic!("no tie expected"));
        assert_eq!(out, vec![(5, 3)]);
        assert_eq!(inf[&3], 1);
    }

    #[test]
    fn assign_tiebreak_indexes_ascending_peer_ids() {
        let cands = vec![cand(0, 0, &[9, 4, 7])];
        for (idx, want) in [(0, 4), (1, 7), (2, 9)] {
            let mut inf = HashMap::new();
            let mut seen = 0;
            let out = assign(&cands, &mut inf, 4, &mut |n| {
                seen = n;
                idx
            });
            assert_eq!(seen, 3);
            assert_eq!(out, vec![(0, want)]);
        }
    }
}
