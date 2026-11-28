//! Rendezvous (DESIGN §3).
//!
//! - [`build_graph`]: seeded overlay graph, computed offline by the harness (transport experiments).
//! - [`server`] / [`client`] / [`punch`]: online rendezvous for the NAT experiments (H4, M10):
//!   JSON-lines signalling ([`signal`]), reflexive-address discovery over the data transport, and
//!   coordinated punching generic over `Transport`, and relay fallback ([`relay`], M100).

pub mod client;
pub mod punch;
pub mod relay;
pub mod server;
pub mod signal;

use rand::seq::SliceRandom;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};

/// Undirected overlay graph over nodes 0..n (node 0 = source).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Graph {
    pub n: usize,
    pub adj: Vec<Vec<usize>>,
}

const MAX_ATTEMPTS: u64 = 1000;

/// One randomized greedy fill: nodes in random order, each links to uniformly chosen non-adjacent
/// nodes with spare capacity until it is full or no such node exists.
fn attempt(n: usize, caps: &[usize], seed: u64) -> Vec<Vec<usize>> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut order: Vec<usize> = (0..n).collect();
    order.shuffle(&mut rng);
    for &u in &order {
        while adj[u].len() < caps[u] {
            let options: Vec<usize> = (0..n)
                .filter(|&v| v != u && adj[v].len() < caps[v] && !adj[u].contains(&v))
                .collect();
            let Some(&v) = options.choose(&mut rng) else {
                break;
            };
            adj[u].push(v);
            adj[v].push(u);
        }
    }
    for l in &mut adj {
        l.sort_unstable();
    }
    adj
}

fn connected(adj: &[Vec<usize>]) -> bool {
    let mut seen = vec![false; adj.len()];
    let mut stack = vec![0];
    seen[0] = true;
    while let Some(u) = stack.pop() {
        for &v in &adj[u] {
            if !seen[v] {
                seen[v] = true;
                stack.push(v);
            }
        }
    }
    seen.into_iter().all(|s| s)
}

/// Seeded random graph: every node targets degree `k`, the source is capped at `k_src`, and the
/// result is connected. Same (n, k, k_src, seed) -> same graph.
pub fn build_graph(n: usize, k: usize, k_src: usize, seed: u64) -> Graph {
    if n < 2 {
        return Graph {
            n,
            adj: vec![Vec::new(); n],
        };
    }
    let caps: Vec<usize> = (0..n).map(|i| if i == 0 { k_src } else { k }).collect();
    for a in 0..MAX_ATTEMPTS {
        let adj = attempt(n, &caps, seed.wrapping_add(a));
        if !adj[0].is_empty() && connected(&adj) {
            return Graph { n, adj };
        }
    }
    panic!(
        "build_graph: no connected graph found for n={n}, k={k}, k_src={k_src}, seed={seed} \
         after {MAX_ATTEMPTS} attempts"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARAMS: [(usize, usize, usize); 4] = [(11, 4, 4), (21, 4, 4), (51, 6, 4), (5, 2, 1)];

    fn check(g: &Graph, n: usize, k: usize, k_src: usize) {
        assert_eq!(g.n, n);
        assert_eq!(g.adj.len(), n);
        for (u, l) in g.adj.iter().enumerate() {
            let cap = if u == 0 { k_src } else { k };
            assert!(l.len() <= cap, "node {u} degree {} > {cap}", l.len());
            assert!(l.windows(2).all(|w| w[0] < w[1]), "unsorted/dup {l:?}");
            for &v in l {
                assert_ne!(u, v, "self loop");
                assert!(g.adj[v].contains(&u), "asymmetric {u}-{v}");
            }
        }
        assert!(!g.adj[0].is_empty());
        assert!(connected(&g.adj));
    }

    #[test]
    fn properties_hold() {
        for (n, k, k_src) in PARAMS {
            for seed in 0..20 {
                let g = build_graph(n, k, k_src, seed);
                check(&g, n, k, k_src);
            }
        }
    }

    #[test]
    fn deterministic() {
        for (n, k, k_src) in PARAMS {
            assert_eq!(build_graph(n, k, k_src, 9), build_graph(n, k, k_src, 9));
        }
    }

    #[test]
    fn seeds_differ() {
        let base = build_graph(21, 4, 4, 0);
        let distinct = (1..10)
            .filter(|&s| build_graph(21, 4, 4, s) != base)
            .count();
        assert!(distinct >= 8, "only {distinct} of 9 seeds differ");
    }

    #[test]
    fn tiny_graphs() {
        assert_eq!(build_graph(0, 4, 4, 1).adj, Vec::<Vec<usize>>::new());
        assert_eq!(build_graph(1, 4, 4, 1).adj, vec![Vec::<usize>::new()]);
        assert_eq!(build_graph(2, 4, 4, 1).adj, vec![vec![1], vec![0]]);
    }

    #[test]
    #[should_panic(expected = "no connected graph")]
    fn impossible_panics() {
        build_graph(5, 1, 1, 0);
    }
}
