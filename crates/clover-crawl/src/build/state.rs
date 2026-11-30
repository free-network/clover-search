//! Build and publish state, in its own SQLite file next to the crawl store: the last
//! generation and its shard counts (counts never shrink), the content hash and
//! generation of every shard of the last build (so an unchanged shard keeps its
//! generation and bytes), and the payload hash and version of every shard as last
//! published.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result};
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
    ])
});

/// Shard counts of one build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub term: u32,
    pub factor: u32,
    pub doc: u32,
    pub prefix: u32,
}

/// One shard of a build: the hash of its content (everything but the generation
/// field) and the generation in which that content last changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardContent {
    pub content_hash: String,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastBuild {
    pub generation: u64,
    pub counts: Counts,
}

/// A shard as last published under one publisher key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub payload_hash: String,
    pub version: u64,
    /// Unix milliseconds.
    pub published_at: u64,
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
        MIGRATIONS
            .to_latest(&mut conn)
            .context("migrating the build state")?;
        Ok(Self { conn })
    }

    pub fn last_build(&self) -> Result<Option<LastBuild>> {
        Ok(self
            .conn
            .query_row(
                "SELECT generation, n_term_shards, n_factor_shards, n_doc_shards, n_prefix_shards
                 FROM builds
                 ORDER BY generation DESC LIMIT 1",
                [],
                |r| {
                    Ok(LastBuild {
                        generation: r.get::<_, i64>(0)? as u64,
                        counts: Counts {
                            term: r.get(1)?,
                            factor: r.get(2)?,
                            doc: r.get(3)?,
                            prefix: r.get(4)?,
                        },
                    })
                },
            )
            .optional()?)
    }

    /// Shard contents of the last recorded build, by shard name. Empty before the first
    /// build that recorded them.
    pub fn shard_contents(&self) -> Result<HashMap<String, ShardContent>> {
        let mut stmt = self
            .conn
            .prepare("SELECT shard, content_hash, generation FROM shard_contents")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ShardContent {
                    content_hash: r.get(1)?,
                    generation: r.get::<_, i64>(2)? as u64,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record a build and replace the stored shard contents with `contents` (every
    /// shard of this build), in one transaction.
    pub fn record_build(
        &self,
        generation: u64,
        built_at: u64,
        counts: Counts,
        n_docs: u64,
        out_dir: &Path,
        contents: &[(String, ShardContent)],
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO builds (generation, built_at, n_term_shards, n_factor_shards,
                n_doc_shards, n_docs, out_dir, n_prefix_shards)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                generation as i64,
                built_at as i64,
                counts.term,
                counts.factor,
                counts.doc,
                n_docs as i64,
                out_dir.display().to_string(),
                counts.prefix
            ],
        )?;
        tx.execute("DELETE FROM shard_contents", [])?;
        let mut insert = tx.prepare("INSERT INTO shard_contents VALUES (?1, ?2, ?3)")?;
        for (shard, c) in contents {
            insert.execute(params![shard, c.content_hash, c.generation as i64])?;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_valid() {
        MIGRATIONS.validate().unwrap();
    }

    #[test]
    fn builds_and_publishes_roundtrip() {
        let s = BuildState::open_in_memory().unwrap();
        assert_eq!(s.last_build().unwrap(), None);
        let counts = Counts {
            term: 4,
            factor: 1,
            doc: 2,
            prefix: 1,
        };
        let content = |h: &str, g| ShardContent {
            content_hash: h.into(),
            generation: g,
        };
        assert!(s.shard_contents().unwrap().is_empty());
        let first = [
            ("t/0".to_string(), content("a", 1)),
            ("t/1".to_string(), content("b", 1)),
        ];
        s.record_build(1, 10, counts, 5, Path::new("out"), &first)
            .unwrap();
        assert_eq!(s.shard_contents().unwrap()["t/1"], content("b", 1));
        let second = [("t/0".to_string(), content("c", 2))];
        s.record_build(
            2,
            20,
            Counts { term: 8, ..counts },
            5,
            Path::new("out"),
            &second,
        )
        .unwrap();
        assert_eq!(s.last_build().unwrap().unwrap().generation, 2);
        assert_eq!(s.last_build().unwrap().unwrap().counts.term, 8);
        // Replaced, not merged.
        assert_eq!(
            s.shard_contents().unwrap(),
            HashMap::from([("t/0".to_string(), content("c", 2))])
        );
        // A failed record (duplicate generation) leaves the contents alone.
        assert!(
            s.record_build(2, 30, counts, 5, Path::new("out"), &first)
                .is_err()
        );
        assert_eq!(s.shard_contents().unwrap().len(), 1);

        assert_eq!(s.published("vk", "t/0").unwrap(), None);
        let p = Published {
            payload_hash: "h".into(),
            version: 20,
            published_at: 30,
        };
        s.record_published("vk", "t/0", &p).unwrap();
        s.record_published(
            "vk",
            "t/0",
            &Published {
                version: 21,
                ..p.clone()
            },
        )
        .unwrap();
        assert_eq!(s.published("vk", "t/0").unwrap().unwrap().version, 21);
        assert_eq!(s.published("other", "t/0").unwrap(), None);
    }
}
