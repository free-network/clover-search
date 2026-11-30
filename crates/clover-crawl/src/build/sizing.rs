//! Chunk sizes (DESIGN §5, §12) and the bucket count: a power of two, chosen so the
//! p95 compressed head chunk is at most [`P95_LIMIT`] and the largest at most
//! [`MAX_CHUNK_BYTES`], never smaller than the previous build's count.

use anyhow::{Result, bail};

/// Target for the 95th-percentile compressed head chunk size (chunks aim at 64–256 KB).
pub const P95_LIMIT: usize = 256 * 1024;

/// Hard maximum for any chunk (and the manifest), well under the ~1 MB above which
/// Freenet writes were seen to fail.
pub const MAX_CHUNK_BYTES: usize = 512 * 1024;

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
/// as produced by `encode(n)` and measured by `size`, have p95 size ≤ `limit` and none
/// larger than [`MAX_CHUNK_BYTES`]. Returns `n` and those shards.
pub fn choose_count<T>(
    prev: u32,
    limit: usize,
    mut encode: impl FnMut(u32) -> Result<Vec<T>>,
    size: impl Fn(&T) -> usize,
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
        let sizes: Vec<usize> = shards.iter().map(&size).collect();
        let max = sizes.iter().copied().max().unwrap_or(0);
        if p95(&sizes) <= limit && max <= MAX_CHUNK_BYTES {
            return Ok((n, shards));
        }
        if n >= MAX_SHARDS {
            bail!(
                "p95 shard size {} > {limit} or largest {max} > {MAX_CHUNK_BYTES} bytes \
                 even with {n} shards",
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
        assert_eq!(choose_count(0, 100, even(50), Vec::len).unwrap().0, 1);
        assert_eq!(choose_count(0, 100, even(100), Vec::len).unwrap().0, 1);
        assert_eq!(choose_count(0, 100, even(101), Vec::len).unwrap().0, 2);
        assert_eq!(choose_count(0, 100, even(1000), Vec::len).unwrap().0, 16);
        let (n, shards) = choose_count(0, 100, even(300), Vec::len).unwrap();
        assert_eq!((n, shards.len()), (4, 4));
    }

    #[test]
    fn never_shrinks() {
        // A count of 8 stays 8 even though 1 shard would do.
        assert_eq!(choose_count(8, 100, even(10), Vec::len).unwrap().0, 8);
        // And it still grows when needed.
        assert_eq!(choose_count(8, 100, even(1000), Vec::len).unwrap().0, 16);
        assert!(choose_count(6, 100, even(10), Vec::len).is_err());
    }

    #[test]
    fn largest_shard_is_bounded() {
        // One outlier shard: from 32 shards on p95 ignores it, but it stays above the
        // hard maximum until there are 128.
        let skewed = |n: u32| -> Result<Vec<Vec<u8>>> {
            let big = MAX_CHUNK_BYTES * 64 / n as usize;
            Ok((0..n)
                .map(|i| vec![0; if i == 0 { big + 1 } else { 1 }])
                .collect())
        };
        assert_eq!(choose_count(0, P95_LIMIT, skewed, Vec::len).unwrap().0, 128);
    }

    #[test]
    fn gives_up_on_one_huge_shard() {
        let huge = |n: u32| -> Result<Vec<Vec<u8>>> { Ok((0..n).map(|_| vec![0; 1]).collect()) };
        assert!(choose_count(MAX_SHARDS / 2, 0, huge, Vec::len).is_err());
    }
}
