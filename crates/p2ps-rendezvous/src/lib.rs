//! Rendezvous (DESIGN §3). M75 scope: seeded overlay graph. Punching/reflection/relay in M100.

use serde::{Deserialize, Serialize};

/// Undirected overlay graph over nodes 0..n (node 0 = source).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Graph {
    pub n: usize,
    pub adj: Vec<Vec<usize>>,
}

/// Seeded random graph: every node targets degree `k`, the source is capped at `k_src`, and the
/// result is connected. Same (n, k, k_src, seed) -> same graph.
pub fn build_graph(n: usize, k: usize, k_src: usize, seed: u64) -> Graph {
    let _ = (n, k, k_src, seed);
    todo!("rust-implementer: rendezvous")
}
