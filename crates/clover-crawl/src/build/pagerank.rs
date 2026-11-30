//! PageRank over the contract link graph (DESIGN §4).

use std::collections::HashMap;

pub const ITERATIONS: usize = 20;
pub const DAMPING: f64 = 0.85;

/// PageRank of every node in `nodes` (plus any edge endpoint not listed), normalized so
/// the highest-ranked node gets 1.0. [`ITERATIONS`] rounds of power iteration with
/// damping [`DAMPING`]; a node without out-links spreads its rank evenly over all nodes.
/// Duplicate edges count once; self-links are ignored.
pub fn pagerank<'a>(
    nodes: impl IntoIterator<Item = &'a str>,
    edges: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> HashMap<String, f32> {
    let mut index: HashMap<&'a str, usize> = HashMap::new();
    let mut names: Vec<&'a str> = Vec::new();
    let mut id = |n: &'a str| {
        *index.entry(n).or_insert_with(|| {
            names.push(n);
            names.len() - 1
        })
    };
    for n in nodes {
        id(n);
    }
    let mut pairs = Vec::new();
    for (src, dst) in edges {
        let (s, d) = (id(src), id(dst));
        if s != d {
            pairs.push((s, d));
        }
    }
    let n = names.len();
    if n == 0 {
        return HashMap::new();
    }
    pairs.sort_unstable();
    pairs.dedup();
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (s, d) in pairs {
        out[s].push(d);
    }

    let nf = n as f64;
    let mut rank = vec![1.0 / nf; n];
    for _ in 0..ITERATIONS {
        let dangling: f64 = (0..n).filter(|&i| out[i].is_empty()).map(|i| rank[i]).sum();
        let base = (1.0 - DAMPING) / nf + DAMPING * dangling / nf;
        let mut next = vec![base; n];
        for (s, targets) in out.iter().enumerate() {
            if targets.is_empty() {
                continue;
            }
            let share = DAMPING * rank[s] / targets.len() as f64;
            for &d in targets {
                next[d] += share;
            }
        }
        rank = next;
    }
    let max = rank.iter().copied().fold(0.0, f64::max);
    names
        .into_iter()
        .zip(rank)
        .map(|(name, r)| (name.to_string(), (r / max) as f32))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_graph() {
        // A and B both link to C; C links back to A; D is isolated.
        let pr = pagerank(
            ["A", "B", "C", "D"],
            [("A", "C"), ("B", "C"), ("C", "A"), ("A", "C"), ("B", "B")],
        );
        assert_eq!(pr.len(), 4);
        assert_eq!(pr["C"], 1.0);
        assert!(pr["A"] < pr["C"] && pr["A"] > pr["B"], "{pr:?}");
        // B and D have no in-links: the same base rank.
        assert!((pr["B"] - pr["D"]).abs() < 1e-6, "{pr:?}");
        assert!(pr["B"] > 0.0);
    }

    #[test]
    fn no_edges_is_uniform() {
        let pr = pagerank(["A", "B"], []);
        assert_eq!(pr["A"], 1.0);
        assert_eq!(pr["B"], 1.0);
        assert!(pagerank([], []).is_empty());
    }

    #[test]
    fn edge_endpoints_become_nodes() {
        let pr = pagerank([], [("X", "Y")]);
        assert_eq!(pr["Y"], 1.0);
        assert!(pr["X"] < 1.0);
    }
}
