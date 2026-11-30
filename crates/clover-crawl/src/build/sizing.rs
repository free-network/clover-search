//! Shard counts (DESIGN §5): powers of two, chosen so the p95 compressed shard size
//! is at most [`P95_LIMIT`], never smaller than the previous build's count.

use anyhow::{Result, bail};

/// Target for the 95th-percentile compressed shard size.
pub const P95_LIMIT: usize = 512 * 1024;

/// Refuse to grow past this many shards of one kind; reaching it means a single shard
/// can't get under the limit (or a bug), not a big corpus.
pub const MAX_SHARDS: u32 = 1 << 20;

/// 95th percentile (nearest rank) of `sizes`; 0 when empty.
pub fn p95(sizes: &[usize]) -> usize {
    if sizes.is_empty() {
        return 0;
    }
    let mut s = sizes.to_vec();
    s.sort_unstable();
    let rank = (s.len() * 95).div_ceil(100);
    s[rank.max(1) - 1]
}

/// Smallest power of two `n >= prev` (`prev` 0 means no previous build) whose shards,
/// as produced by `encode(n)`, have p95 size ≤ `limit`. Returns `n` and those shards.
pub fn choose_count<T: AsRef<[u8]>>(
    prev: u32,
    limit: usize,
    mut encode: impl FnMut(u32) -> Result<Vec<T>>,
) -> Result<(u32, Vec<T>)> {
    if prev != 0 && !prev.is_power_of_two() {
        bail!("previous shard count {prev} is not a power of two");
    }
    let mut n = prev.max(1);
    loop {
        let shards = encode(n)?;
        if shards.len() != n as usize {
            bail!("encoder produced {} shards for count {n}", shards.len());
        }
        let sizes: Vec<usize> = shards.iter().map(|s| s.as_ref().len()).collect();
        if p95(&sizes) <= limit {
            return Ok((n, shards));
        }
        if n >= MAX_SHARDS {
            bail!(
                "p95 shard size {} > {limit} bytes even with {n} shards",
                p95(&sizes)
            );
        }
        n *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `total` bytes spread evenly over `n` shards.
    fn even(total: usize) -> impl FnMut(u32) -> Result<Vec<Vec<u8>>> {
        move |n| Ok((0..n).map(|_| vec![0; total / n as usize]).collect())
    }

    #[test]
    fn percentile() {
        assert_eq!(p95(&[]), 0);
        assert_eq!(p95(&[7]), 7);
        let v: Vec<usize> = (1..=100).collect();
        assert_eq!(p95(&v), 95);
        // Nearest rank: of 20 sizes the 19th counts, of 10 the 10th.
        let mut v = vec![1; 19];
        v.push(100);
        assert_eq!(p95(&v), 1);
        assert_eq!(p95(&v[10..]), 100);
    }

    #[test]
    fn picks_power_of_two() {
        assert_eq!(choose_count(0, 100, even(50)).unwrap().0, 1);
        assert_eq!(choose_count(0, 100, even(100)).unwrap().0, 1);
        assert_eq!(choose_count(0, 100, even(101)).unwrap().0, 2);
        assert_eq!(choose_count(0, 100, even(1000)).unwrap().0, 16);
        let (n, shards) = choose_count(0, 100, even(300)).unwrap();
        assert_eq!((n, shards.len()), (4, 4));
    }

    #[test]
    fn never_shrinks() {
        // A count of 8 stays 8 even though 1 shard would do.
        assert_eq!(choose_count(8, 100, even(10)).unwrap().0, 8);
        // And it still grows when needed.
        assert_eq!(choose_count(8, 100, even(1000)).unwrap().0, 16);
        assert!(choose_count(6, 100, even(10)).is_err());
    }

    #[test]
    fn gives_up_on_one_huge_shard() {
        let huge = |n: u32| -> Result<Vec<Vec<u8>>> { Ok((0..n).map(|_| vec![0; 1]).collect()) };
        assert!(choose_count(MAX_SHARDS / 2, 0, huge).is_err());
    }
}
