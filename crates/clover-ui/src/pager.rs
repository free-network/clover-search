//! The page numbers under the results (DESIGN §6 "Paging").

/// How many pages either side of the current one are listed.
const AROUND: usize = 2;

/// The page links for page `current` of `last` (both 1-based): the first and
/// last pages, the current one and [`AROUND`] either side of it, in order,
/// with `None` for an ellipsis where pages are left out. A gap of a single
/// page shows that page instead of an ellipsis. Empty when there is only one
/// page (no pager).
pub fn page_items(current: usize, last: usize) -> Vec<Option<usize>> {
    if last <= 1 {
        return vec![];
    }
    let current = current.clamp(1, last);
    let shown = |p: usize| p == 1 || p == last || p.abs_diff(current) <= AROUND;
    let mut out: Vec<Option<usize>> = vec![];
    let mut prev = 0;
    for p in (1..=last).filter(|&p| shown(p)) {
        match p - prev {
            1 => {}
            2 => out.push(Some(p - 1)),
            _ => out.push(None),
        }
        out.push(Some(p));
        prev = p;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `0` stands for an ellipsis.
    fn items(current: usize, last: usize) -> Vec<usize> {
        page_items(current, last)
            .into_iter()
            .map(|i| i.unwrap_or(0))
            .collect()
    }

    #[test]
    fn short_ranges_list_every_page() {
        assert!(items(1, 1).is_empty());
        assert!(items(1, 0).is_empty());
        assert_eq!(items(1, 2), [1, 2]);
        assert_eq!(items(3, 7), [1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn long_ranges_have_ellipses() {
        assert_eq!(items(1, 20), [1, 2, 3, 0, 20]);
        assert_eq!(items(10, 20), [1, 0, 8, 9, 10, 11, 12, 0, 20]);
        assert_eq!(items(20, 20), [1, 0, 18, 19, 20]);
        // A gap of one page shows the page, not an ellipsis.
        assert_eq!(items(5, 20), [1, 2, 3, 4, 5, 6, 7, 0, 20]);
        assert_eq!(items(16, 20), [1, 0, 14, 15, 16, 17, 18, 19, 20]);
        // Out of range: clamped.
        assert_eq!(items(99, 20), items(20, 20));
        assert_eq!(items(0, 20), items(1, 20));
    }
}
