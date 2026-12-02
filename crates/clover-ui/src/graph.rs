//! The link graph page's layout (DESIGN §6 "Link graph"): a contract in the middle, the
//! contracts it links to on the right, those linking to it on the left.

use clover_index::{GraphNode, LinkGraph};

/// Neighbours drawn per side; the lists below the drawing hold them all.
pub const DRAWN_PER_SIDE: usize = 14;

/// The drawing's size (SVG user units).
pub const WIDTH: f32 = 860.0;
pub const HEIGHT: f32 = 480.0;

/// A neighbour as drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub node: u32,
    pub x: f32,
    pub y: f32,
    /// On the right (linked to), else on the left (linking here).
    pub right: bool,
    /// Links both ways.
    pub mutual: bool,
}

/// What links to and from `centre`, each list best ranked first.
#[derive(Debug, Clone, PartialEq)]
pub struct Neighbourhood {
    pub links_to: Vec<u32>,
    pub linked_from: Vec<u32>,
}

pub fn neighbourhood(g: &LinkGraph, centre: u32) -> Neighbourhood {
    let (mut links_to, mut linked_from) = g.neighbours(centre);
    let by_rank = |a: &u32, b: &u32| {
        g.nodes[*b as usize]
            .rank
            .total_cmp(&g.nodes[*a as usize].rank)
            .then(a.cmp(b))
    };
    links_to.sort_by(by_rank);
    linked_from.sort_by(by_rank);
    Neighbourhood {
        links_to,
        linked_from,
    }
}

/// The drawn neighbours: the [`DRAWN_PER_SIDE`] best of each list on a half ellipse
/// around the middle. A contract linking both ways is drawn once, on the right.
pub fn layout(n: &Neighbourhood) -> Vec<Placed> {
    let right: Vec<u32> = n.links_to.iter().copied().take(DRAWN_PER_SIDE).collect();
    let left: Vec<u32> = n
        .linked_from
        .iter()
        .copied()
        .filter(|id| !right.contains(id))
        .take(DRAWN_PER_SIDE)
        .collect();
    let (cx, cy) = (WIDTH / 2.0, HEIGHT / 2.0);
    let (rx, ry) = (WIDTH * 0.25, HEIGHT * 0.4);
    let mut out = Vec::new();
    for (side, ids) in [(true, &right), (false, &left)] {
        let k = ids.len();
        for (i, &id) in ids.iter().enumerate() {
            // Spread over -75°..75° from the horizontal; one sits level with the middle.
            let t = if k == 1 {
                0.0
            } else {
                -75.0 + 150.0 * i as f32 / (k - 1) as f32
            };
            let a = t.to_radians();
            let x = if side {
                cx + rx * a.cos()
            } else {
                cx - rx * a.cos()
            };
            out.push(Placed {
                node: id,
                x,
                y: cy + ry * a.sin(),
                right: side,
                mutual: n.links_to.contains(&id) && n.linked_from.contains(&id),
            });
        }
    }
    out
}

/// A contract's name: its title, else its kind and the start of its id.
pub fn label(n: &GraphNode) -> String {
    let title = n.title.trim();
    if title.is_empty() {
        format!("{} {}", kind_label(&n.kind), &n.id[..n.id.len().min(6)])
    } else {
        title.to_owned()
    }
}

/// `river-room` → `River room`.
pub fn kind_label(kind: &str) -> String {
    let words = kind.replace('-', " ");
    let mut c = words.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// `s` cut to `max` chars, with an ellipsis.
pub fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// The most linked-to contracts, best first: where to start.
pub fn top(g: &LinkGraph, n: usize) -> Vec<u32> {
    let mut ids: Vec<u32> = (0..g.nodes.len() as u32).collect();
    ids.sort_by(|a, b| {
        g.nodes[*b as usize]
            .rank
            .total_cmp(&g.nodes[*a as usize].rank)
            .then(a.cmp(b))
    });
    ids.truncate(n);
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph() -> LinkGraph {
        let node = |id: &str, rank: f32| GraphNode {
            id: id.into(),
            title: String::new(),
            kind: "river-room".into(),
            rank,
        };
        LinkGraph {
            nodes: vec![
                node("Aaaaaaaa", 0.9),
                node("B", 0.1),
                node("C", 0.5),
                node("D", 0.3),
            ],
            // A → B, A → C, C → A, D → A
            edges: vec![(0, 1), (0, 2), (2, 0), (3, 0)],
        }
    }

    #[test]
    fn sides_and_order() {
        let g = graph();
        let n = neighbourhood(&g, 0);
        assert_eq!(n.links_to, [2, 1], "C ranks above B");
        assert_eq!(n.linked_from, [2, 3]);
        let placed = layout(&n);
        let drawn: Vec<(u32, bool, bool)> =
            placed.iter().map(|p| (p.node, p.right, p.mutual)).collect();
        // C links both ways: drawn once, on the right.
        assert_eq!(
            drawn,
            [(2, true, true), (1, true, false), (3, false, false)]
        );
        let d = &placed[2];
        assert!(d.x < WIDTH / 2.0 && (d.y - HEIGHT / 2.0).abs() < 0.01);
        assert_eq!(top(&g, 2), [0, 2]);
    }

    #[test]
    fn labels() {
        let g = graph();
        assert_eq!(label(&g.nodes[0]), "River room Aaaaaa");
        assert_eq!(kind_label("website"), "Website");
        assert_eq!(short("abcdef", 4), "abc…");
        assert_eq!(short("abc", 4), "abc");
    }
}
