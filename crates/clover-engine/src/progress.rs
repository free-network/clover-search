//! The progress bar of a search (user request 2026-11-30): how many of the GETs the
//! engines have planned so far are done, over every index of the trust list, and a
//! short label of the current step.
//!
//! Each index's engine announces a round trip with the number of GETs in it
//! ([`Stage`]) and reports each GET as it completes ([`Stage::Fetched`]). A wave is
//! only known once the one before it is done, so the plan grows as the search goes
//! on: the bar shows `done / planned` of what is known, and is indeterminate while an
//! index is still fetching its manifest (nothing after it can be planned yet).
//! Answers from the session cache announce nothing, so a fully cached search shows
//! no bar at all.

use crate::engine::Stage;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Index {
    planned: usize,
    done: usize,
    /// The round trip under way and its (done, planned) GETs.
    current: Option<(Stage, usize, usize)>,
}

/// The progress of one search over `n` indexes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bar {
    indexes: Vec<Index>,
}

impl Bar {
    pub fn new(n: usize) -> Self {
        Self {
            indexes: vec![Index::default(); n],
        }
    }

    /// Index `i` reported `stage`.
    pub fn event(&mut self, i: usize, stage: Stage) {
        let Some(ix) = self.indexes.get_mut(i) else {
            return;
        };
        let planned = match stage {
            Stage::Fetched => {
                ix.done = (ix.done + 1).min(ix.planned);
                if let Some((_, d, p)) = &mut ix.current {
                    *d = (*d + 1).min(*p);
                }
                return;
            }
            Stage::Manifest | Stage::TopSites | Stage::Graph => 1,
            Stage::Ranges(n) | Stage::Heads(n) | Stage::Tiers(n) | Stage::Passages(n) => n,
        };
        ix.planned += planned;
        ix.current = Some((stage, 0, planned));
    }

    /// Whether there is anything to show: some GET was planned.
    pub fn visible(&self) -> bool {
        self.indexes.iter().any(|i| i.planned > 0)
    }

    /// `(done, planned)` over every index, or `None` while some index is still
    /// fetching its manifest (the plan is unknown).
    pub fn value(&self) -> Option<(usize, usize)> {
        let unknown = self
            .indexes
            .iter()
            .any(|i| matches!(i.current, Some((Stage::Manifest, 0, _))));
        if unknown {
            return None;
        }
        let planned = self.indexes.iter().map(|i| i.planned).sum();
        let done = self.indexes.iter().map(|i| i.done).sum();
        Some((done, planned))
    }

    /// What is being fetched: the step of the first index still working, with its
    /// GETs (`names[i]` is index `i`'s name, shown when there are several).
    pub fn label(&self, names: &[String]) -> String {
        let working = self
            .indexes
            .iter()
            .enumerate()
            .find(|(_, ix)| matches!(ix.current, Some((_, d, p)) if d < p));
        let Some((i, ix)) = working else {
            return "Ranking…".into();
        };
        let (stage, done, planned) = ix.current.expect("working");
        let text = match stage {
            Stage::Manifest => "Loading the index…".to_owned(),
            Stage::Ranges(_) => "Completing your last word…".to_owned(),
            Stage::Heads(_) => format!("Fetching {} of {planned} term chunks…", done + 1),
            Stage::Tiers(_) => format!(
                "Fetching {} of {planned} more term chunks to rank this page…",
                done + 1
            ),
            Stage::Passages(_) => format!("Loading snippets {}/{planned}…", done + 1),
            Stage::TopSites => "Loading the top sites…".to_owned(),
            Stage::Graph => "Loading the link graph…".to_owned(),
            Stage::Fetched => unreachable!("never the current step"),
        };
        match names.get(i) {
            Some(name) if names.len() > 1 => format!("{name}: {text}"),
            _ => text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec!["a".into(), "b".into()]
    }

    #[test]
    fn accounts_planned_and_done_across_waves() {
        let mut bar = Bar::new(1);
        assert!(
            !bar.visible(),
            "nothing planned: a cached search shows no bar"
        );
        bar.event(0, Stage::Manifest);
        assert!(bar.visible());
        assert_eq!(bar.value(), None, "indeterminate until the manifest is in");
        assert_eq!(bar.label(&[]), "Loading the index…");
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.value(), Some((1, 1)));
        bar.event(0, Stage::Heads(3));
        assert_eq!(bar.value(), Some((1, 4)));
        assert_eq!(bar.label(&[]), "Fetching 1 of 3 term chunks…");
        bar.event(0, Stage::Fetched);
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.label(&[]), "Fetching 3 of 3 term chunks…");
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.value(), Some((4, 4)));
        bar.event(0, Stage::Tiers(2));
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.value(), Some((5, 6)));
        bar.event(0, Stage::Fetched);
        bar.event(0, Stage::Passages(4));
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.label(&[]), "Loading snippets 2/4…");
        for _ in 0..3 {
            bar.event(0, Stage::Fetched);
        }
        assert_eq!(bar.value(), Some((10, 10)));
        // A stray completion never runs past the plan.
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.value(), Some((10, 10)));
        assert_eq!(bar.label(&[]), "Ranking…");
    }

    #[test]
    fn sums_over_indexes() {
        let mut bar = Bar::new(2);
        bar.event(0, Stage::Manifest);
        bar.event(1, Stage::Manifest);
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.value(), None, "index b's plan is still unknown");
        bar.event(1, Stage::Fetched);
        bar.event(0, Stage::Heads(2));
        // Index b's manifest was cached by an earlier search: its heads come at once.
        bar.event(1, Stage::Heads(1));
        assert_eq!(bar.value(), Some((2, 5)));
        assert_eq!(bar.label(&names()), "a: Fetching 1 of 2 term chunks…");
        bar.event(0, Stage::Fetched);
        bar.event(0, Stage::Fetched);
        assert_eq!(bar.label(&names()), "b: Fetching 1 of 1 term chunks…");
        bar.event(1, Stage::Fetched);
        assert_eq!(bar.value(), Some((5, 5)));
        // Events of an index out of range are ignored.
        bar.event(5, Stage::Heads(9));
        assert_eq!(bar.value(), Some((5, 5)));
    }

    #[test]
    fn cached_indexes_add_nothing() {
        let mut bar = Bar::new(2);
        bar.event(1, Stage::Passages(2));
        assert_eq!(bar.value(), Some((0, 2)));
        assert_eq!(bar.label(&names()), "b: Loading snippets 1/2…");
    }
}
