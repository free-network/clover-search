//! Build and publish state, in its own SQLite file next to the crawl store:
//!
//! * the builds (generation, bucket count — counts never shrink);
//! * the passage dictionary and the passage block boundaries, kept across incremental
//!   builds so unchanged blocks keep their bytes (and addresses);
//! * every chunk published, and whether the newest published snapshot still lists it
//!   (`superseded_at`), which `clover-search seed` turns into subscriptions;
//! * the manifest as last published under each publisher key.

use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use clover_index::{ChunkHash, ChunkKind};
use rusqlite::{Connection, OptionalExtension, params};
use rusqlite_migration::{M, Migrations};

static MIGRATIONS: LazyLock<Migrations<'static>> = LazyLock::new(|| {
    Migrations::new(vec![
        M::up(
            "CREATE TABLE builds (
            generation INTEGER PRIMARY KEY NOT NULL,
            built_at INTEGER NOT NULL,
            n_term_shards INTEGER NOT NULL,
            n_factor_shards INTEGER NOT NULL,
            n_doc_shards INTEGER NOT NULL,
            n_docs INTEGER NOT NULL,
            out_dir TEXT NOT NULL
        );

        CREATE TABLE published (
            publisher TEXT NOT NULL,
            shard TEXT NOT NULL,
            payload_hash TEXT NOT NULL,
            version INTEGER NOT NULL,
            published_at INTEGER NOT NULL,
            PRIMARY KEY (publisher, shard)
        ) WITHOUT ROWID;",
        ),
        // Append-only: add new migrations below, never edit the ones above.
        M::up(
            "CREATE TABLE shard_contents (
            shard TEXT PRIMARY KEY NOT NULL,
            content_hash TEXT NOT NULL,
            generation INTEGER NOT NULL
        ) WITHOUT ROWID;",
        ),
        // Format v3: prefix shards. 0 for builds before them (no previous count).
        M::up("ALTER TABLE builds ADD COLUMN n_prefix_shards INTEGER NOT NULL DEFAULT 0;"),
        // Format v6: term buckets, the passage dictionary and block boundaries, chunks
        // and published snapshots. The v5 shard tables stay unused.
        M::up(
            "ALTER TABLE builds ADD COLUMN n_buckets INTEGER NOT NULL DEFAULT 0;

        CREATE TABLE dictionary (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            bytes BLOB NOT NULL,
            trained_at INTEGER NOT NULL
        );

        CREATE TABLE passage_bounds (
            seq INTEGER PRIMARY KEY NOT NULL,
            doc INTEGER NOT NULL,
            passage INTEGER NOT NULL
        );

        CREATE TABLE chunks (
            hash TEXT PRIMARY KEY NOT NULL,
            kind INTEGER NOT NULL,
            published_at INTEGER NOT NULL,
            superseded_at INTEGER
        ) WITHOUT ROWID;

        CREATE TABLE snapshots (
            publisher TEXT NOT NULL,
            generation INTEGER NOT NULL,
            published_at INTEGER NOT NULL,
            PRIMARY KEY (publisher, generation)
        ) WITHOUT ROWID;",
        ),
    ])
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastBuild {
    pub generation: u64,
    /// 0 for builds before format v6.
    pub n_buckets: u32,
}

/// The manifest as last published under one publisher key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub payload_hash: String,
    pub version: u64,
    /// Unix milliseconds.
    pub published_at: u64,
}

/// What a build keeps for the next one.
pub struct Recorded<'a> {
    pub generation: u64,
    pub built_at: u64,
    pub n_buckets: u32,
    pub n_docs: u64,
    pub out_dir: &'a Path,
    /// The dictionary, when this build trained a new one.
    pub new_dictionary: Option<&'a [u8]>,
    pub passage_bounds: &'a [(u32, u32)],
}

pub struct BuildState {
    conn: Connection,
}

impl BuildState {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        MIGRATIONS
            .to_latest(&mut conn)
            .context("migrating the build state")?;
        Ok(Self { conn })
    }

    pub fn last_build(&self) -> Result<Option<LastBuild>> {
        Ok(self
            .conn
            .query_row(
                "SELECT generation, n_buckets FROM builds ORDER BY generation DESC LIMIT 1",
                [],
                |r| {
                    Ok(LastBuild {
                        generation: r.get::<_, i64>(0)? as u64,
                        n_buckets: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// The passage dictionary kept from the last full build.
    pub fn dictionary(&self) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT bytes FROM dictionary WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Passage block boundaries of the last build, ascending.
    pub fn passage_bounds(&self) -> Result<Vec<(u32, u32)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT doc, passage FROM passage_bounds ORDER BY seq")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record a build, in one transaction.
    pub fn record_build(&self, b: &Recorded) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO builds (generation, built_at, n_term_shards, n_factor_shards,
                n_doc_shards, n_docs, out_dir, n_prefix_shards, n_buckets)
             VALUES (?1, ?2, 0, 0, 0, ?3, ?4, 0, ?5)",
            params![
                b.generation as i64,
                b.built_at as i64,
                b.n_docs as i64,
                b.out_dir.display().to_string(),
                b.n_buckets
            ],
        )?;
        if let Some(d) = b.new_dictionary {
            tx.execute(
                "INSERT INTO dictionary VALUES (1, ?1, ?2)
                 ON CONFLICT (id) DO UPDATE SET bytes = excluded.bytes, trained_at = excluded.trained_at",
                params![d, b.built_at as i64],
            )?;
        }
        tx.execute("DELETE FROM passage_bounds", [])?;
        let mut insert = tx.prepare("INSERT INTO passage_bounds VALUES (?1, ?2, ?3)")?;
        for (i, (doc, passage)) in b.passage_bounds.iter().enumerate() {
            insert.execute(params![i as i64, doc, passage])?;
        }
        drop(insert);
        tx.commit()?;
        Ok(())
    }

    pub fn published(&self, publisher: &str, shard: &str) -> Result<Option<Published>> {
        Ok(self
            .conn
            .query_row(
                "SELECT payload_hash, version, published_at FROM published
                 WHERE publisher = ?1 AND shard = ?2",
                params![publisher, shard],
                |r| {
                    Ok(Published {
                        payload_hash: r.get(0)?,
                        version: r.get::<_, i64>(1)? as u64,
                        published_at: r.get::<_, i64>(2)? as u64,
                    })
                },
            )
            .optional()?)
    }

    pub fn record_published(&self, publisher: &str, shard: &str, p: &Published) -> Result<()> {
        self.conn.execute(
            "INSERT INTO published VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (publisher, shard) DO UPDATE SET
                payload_hash = excluded.payload_hash,
                version = excluded.version,
                published_at = excluded.published_at",
            params![
                publisher,
                shard,
                p.payload_hash,
                p.version as i64,
                p.published_at as i64
            ],
        )?;
        Ok(())
    }

    /// Every publisher key a manifest was published under (base58).
    pub fn manifest_publishers(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT publisher FROM published WHERE shard = 'manifest' ORDER BY publisher",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// When chunk `hash` was last PUT, if ever.
    pub fn chunk_published_at(&self, hash: &ChunkHash) -> Result<Option<u64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT published_at FROM chunks WHERE hash = ?1",
                [hash.hex()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(|t| t as u64))
    }

    /// Chunk `hash` was PUT at `now`. A new chunk counts as live until a published
    /// snapshot leaves it out.
    pub fn record_chunk(&self, hash: &ChunkHash, kind: ChunkKind, now: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO chunks VALUES (?1, ?2, ?3, NULL)
             ON CONFLICT (hash) DO UPDATE SET published_at = excluded.published_at",
            params![hash.hex(), kind.byte(), now as i64],
        )?;
        Ok(())
    }

    /// A snapshot listing `chunks` was published at `now`: they are live, every other
    /// live chunk is superseded from `now` on.
    pub fn record_snapshot(
        &self,
        publisher: &str,
        generation: u64,
        chunks: &[ChunkHash],
        now: u64,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS listed (hash TEXT PRIMARY KEY);
             DELETE FROM listed;",
        )?;
        {
            let mut insert = tx.prepare("INSERT OR IGNORE INTO listed VALUES (?1)")?;
            for c in chunks {
                insert.execute([c.hex()])?;
            }
            let missing: i64 = tx.query_row(
                "SELECT count(*) FROM listed WHERE hash NOT IN (SELECT hash FROM chunks)",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                missing == 0,
                "{missing} chunks of snapshot {generation} were never published"
            );
        }
        tx.execute(
            "UPDATE chunks SET superseded_at = ?1
             WHERE superseded_at IS NULL AND hash NOT IN (SELECT hash FROM listed)",
            [now as i64],
        )?;
        tx.execute(
            "UPDATE chunks SET superseded_at = NULL WHERE hash IN (SELECT hash FROM listed)",
            [],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO snapshots VALUES (?1, ?2, ?3)",
            params![publisher, generation as i64, now as i64],
        )?;
        tx.execute("DELETE FROM listed", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Chunks to keep hosted at `now`: live ones, and superseded ones within `grace_ms`
    /// of being superseded.
    pub fn hosted_chunks(&self, now: u64, grace_ms: u64) -> Result<Vec<(ChunkHash, ChunkKind)>> {
        let mut stmt = self.conn.prepare(
            "SELECT hash, kind FROM chunks
             WHERE superseded_at IS NULL OR superseded_at > ?1 ORDER BY hash",
        )?;
        let rows = stmt.query_map([now.saturating_sub(grace_ms) as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u8>(1)?))
        })?;
        let mut out = vec![];
        for row in rows {
            let (h, k) = row?;
            out.push((
                ChunkHash::from_hex(&h).with_context(|| format!("chunk hash {h:?}"))?,
                ChunkKind::from_byte(k).with_context(|| format!("chunk {h}: kind {k}"))?,
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: u8) -> ChunkHash {
        ChunkHash([n; 32])
    }

    #[test]
    fn migrations_are_valid() {
        MIGRATIONS.validate().unwrap();
    }

    #[test]
    fn builds_roundtrip() {
        let s = BuildState::open_in_memory().unwrap();
        assert_eq!(s.last_build().unwrap(), None);
        assert_eq!(s.dictionary().unwrap(), None);
        let rec = |g, dict: Option<&'static [u8]>, bounds: &'static [(u32, u32)]| Recorded {
            generation: g,
            built_at: 10 * g,
            n_buckets: 4,
            n_docs: 3,
            out_dir: Path::new("out"),
            new_dictionary: dict,
            passage_bounds: bounds,
        };
        s.record_build(&rec(1, Some(b"dict"), &[(0, 0), (9, 2)]))
            .unwrap();
        assert_eq!(s.dictionary().unwrap().unwrap(), b"dict");
        assert_eq!(s.passage_bounds().unwrap(), [(0, 0), (9, 2)]);
        s.record_build(&rec(2, None, &[(0, 0)])).unwrap();
        assert_eq!(s.dictionary().unwrap().unwrap(), b"dict", "kept");
        assert_eq!(s.passage_bounds().unwrap(), [(0, 0)]);
        assert_eq!(
            s.last_build().unwrap(),
            Some(LastBuild {
                generation: 2,
                n_buckets: 4
            })
        );
        // A failed record (duplicate generation) changes nothing.
        assert!(s.record_build(&rec(2, Some(b"other"), &[])).is_err());
        assert_eq!(s.dictionary().unwrap().unwrap(), b"dict");
        assert_eq!(s.passage_bounds().unwrap(), [(0, 0)]);
    }

    #[test]
    fn snapshots_supersede_chunks_after_grace() {
        let s = BuildState::open_in_memory().unwrap();
        for n in 1..=3 {
            s.record_chunk(&h(n), ChunkKind::Head, 100).unwrap();
        }
        assert_eq!(s.chunk_published_at(&h(1)).unwrap(), Some(100));
        assert_eq!(s.chunk_published_at(&h(9)).unwrap(), None);
        s.record_snapshot("vk", 1, &[h(1), h(2)], 100).unwrap();
        // h(3) was never listed: superseded with the first snapshot.
        let hosted = |now| -> Vec<ChunkHash> {
            s.hosted_chunks(now, 50)
                .unwrap()
                .into_iter()
                .map(|c| c.0)
                .collect()
        };
        assert_eq!(hosted(120), [h(1), h(2), h(3)], "within the grace period");
        assert_eq!(hosted(151), [h(1), h(2)]);
        s.record_chunk(&h(4), ChunkKind::Tier, 200).unwrap();
        s.record_snapshot("vk", 2, &[h(2), h(4)], 200).unwrap();
        assert_eq!(hosted(240), [h(1), h(2), h(4)]);
        assert_eq!(hosted(260), [h(2), h(4)]);
        // A chunk listed again is live again.
        s.record_snapshot("vk", 3, &[h(1), h(2), h(4)], 300)
            .unwrap();
        assert_eq!(hosted(1000), [h(1), h(2), h(4)]);
        // A snapshot can't list a chunk that was never put.
        assert!(s.record_snapshot("vk", 4, &[h(9)], 400).is_err());
        assert_eq!(hosted(1000), [h(1), h(2), h(4)], "unchanged by the failure");
    }

    #[test]
    fn manifests_roundtrip() {
        let s = BuildState::open_in_memory().unwrap();
        assert_eq!(s.published("vk", "manifest").unwrap(), None);
        let p = Published {
            payload_hash: "h".into(),
            version: 20,
            published_at: 30,
        };
        s.record_published("vk", "manifest", &p).unwrap();
        assert_eq!(s.published("vk", "manifest").unwrap(), Some(p));
        assert_eq!(s.manifest_publishers().unwrap(), ["vk"]);
    }
}
