//! Crawl state in SQLite: frontier, contracts, doc ids, link graph, blocklist.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use rusqlite_migration::{M, Migrations};

use crate::extract::{Alias, AppCode, Discovered};

static MIGRATIONS: LazyLock<Migrations<'static>> = LazyLock::new(|| {
    Migrations::new(vec![
        M::up(
            "CREATE TABLE contracts (
            id TEXT PRIMARY KEY NOT NULL,
            code_hash TEXT,
            kind TEXT,
            state_hash TEXT,
            fetched_at INTEGER,
            next_fetch INTEGER,
            depth INTEGER NOT NULL,
            found_via TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'candidate', 'ok', 'failed', 'dropped')),
            seed INTEGER NOT NULL DEFAULT 0,
            failures INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX contracts_frontier ON contracts (status, next_fetch);

        CREATE TABLE docs (
            doc_id INTEGER PRIMARY KEY AUTOINCREMENT,
            contract_id TEXT NOT NULL REFERENCES contracts (id),
            item_key TEXT NOT NULL,
            kind TEXT NOT NULL,
            hash TEXT NOT NULL,
            UNIQUE (contract_id, item_key)
        );

        CREATE TABLE edges (
            src_contract TEXT NOT NULL REFERENCES contracts (id),
            dst_contract TEXT NOT NULL REFERENCES contracts (id),
            PRIMARY KEY (src_contract, dst_contract)
        ) WITHOUT ROWID;

        CREATE TABLE blocklist (
            contract_id TEXT,
            author TEXT,
            reason TEXT NOT NULL,
            CHECK ((contract_id IS NULL) != (author IS NULL))
        );
        CREATE UNIQUE INDEX blocklist_contract ON blocklist (contract_id);
        CREATE UNIQUE INDEX blocklist_author ON blocklist (author);",
        ),
        // Raw blobs (blobs.rs), app map, aliases, code links, FreeNames zone personas.
        M::up(
            "ALTER TABLE contracts ADD COLUMN state_blob TEXT;
        ALTER TABLE contracts ADD COLUMN code_blob TEXT;
        ALTER TABLE contracts ADD COLUMN title TEXT;
        CREATE INDEX contracts_state_blob ON contracts (state_blob);
        CREATE INDEX contracts_code_blob ON contracts (code_blob);
        CREATE INDEX contracts_code_hash ON contracts (code_hash);

        CREATE TABLE app_code (
            code_hash TEXT NOT NULL,
            site_id TEXT NOT NULL REFERENCES contracts (id),
            file TEXT NOT NULL,
            confidence TEXT NOT NULL CHECK (confidence IN ('high', 'low')),
            PRIMARY KEY (code_hash, site_id, file)
        ) WITHOUT ROWID;
        CREATE INDEX app_code_site ON app_code (site_id);

        CREATE TABLE aliases (
            target TEXT NOT NULL,
            name TEXT NOT NULL,
            source_contract TEXT NOT NULL REFERENCES contracts (id),
            PRIMARY KEY (target, name, source_contract)
        ) WITHOUT ROWID;
        CREATE INDEX aliases_source ON aliases (source_contract);

        CREATE TABLE code_links (
            contract_id TEXT NOT NULL REFERENCES contracts (id),
            url TEXT NOT NULL,
            PRIMARY KEY (contract_id, url)
        ) WITHOUT ROWID;

        CREATE TABLE freenames_zones (
            zone_id TEXT PRIMARY KEY NOT NULL,
            persona TEXT NOT NULL
        );",
        ),
        // Freebird feed/inbox authors, River room owners, pointer anti-rollback floors,
        // source repos and the GitHub code search cache.
        M::up(
            "CREATE TABLE freebird_authors (
            contract_id TEXT PRIMARY KEY NOT NULL,
            author TEXT NOT NULL
        );

        CREATE TABLE river_rooms (
            room_id TEXT PRIMARY KEY NOT NULL,
            owner_vk TEXT NOT NULL
        );
        CREATE INDEX river_rooms_owner ON river_rooms (owner_vk);

        CREATE TABLE pointer_floors (
            pointer_id TEXT PRIMARY KEY NOT NULL,
            version INTEGER NOT NULL,
            code_hash TEXT NOT NULL
        );

        CREATE TABLE sources (
            contract_id TEXT NOT NULL,
            repo_url TEXT NOT NULL,
            method TEXT NOT NULL
                CHECK (method IN ('known', 'code-search', 'atlas', 'site-links')),
            confidence TEXT NOT NULL CHECK (confidence IN ('high', 'medium', 'low')),
            PRIMARY KEY (contract_id, repo_url, method)
        ) WITHOUT ROWID;
        CREATE INDEX sources_method ON sources (method);

        CREATE TABLE code_search (
            contract_id TEXT PRIMARY KEY NOT NULL,
            searched_at INTEGER NOT NULL,
            result_json TEXT NOT NULL
        );",
        ),
    ])
});

/// Insert or revive a discovered contract: `?1` id, `?2` depth, `?3` found via, `?4` status.
const ENQUEUE: &str = "INSERT INTO contracts (id, depth, found_via, status) VALUES (?1, ?2, ?3, ?4)
     ON CONFLICT (id) DO UPDATE SET
        depth = min(depth, excluded.depth),
        status = CASE WHEN excluded.status = 'pending' AND status IN ('candidate', 'dropped')
                      THEN 'pending' ELSE status END,
        next_fetch = CASE WHEN excluded.status = 'pending' AND status = 'dropped'
                          THEN NULL ELSE next_fetch END";

/// How many contracts point at a blob, as state or as code.
const BLOB_REFS: &str = "SELECT (SELECT count(*) FROM contracts WHERE state_blob = ?1)
     + (SELECT count(*) FROM contracts WHERE code_blob = ?1)";

const DUE_COLUMNS: &str = "id, code_hash, state_hash, kind, depth, status, failures, state_blob";

fn due_row(r: &rusqlite::Row) -> rusqlite::Result<Result<Due>> {
    let status: String = r.get(5)?;
    let due = Due {
        id: r.get(0)?,
        code_hash: r.get(1)?,
        state_hash: r.get(2)?,
        kind: r.get(3)?,
        depth: r.get(4)?,
        status: Status::Pending,
        failures: r.get(6)?,
        state_blob: r.get(7)?,
    };
    Ok(Status::parse(&status).map(|status| Due { status, ..due }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Known to be linked (or a seed); not fetched successfully yet.
    Pending,
    /// Bare base58 match; one GET confirms or drops it.
    Candidate,
    Ok,
    Failed,
    /// A candidate the node could not find.
    Dropped,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Candidate => "candidate",
            Status::Ok => "ok",
            Status::Failed => "failed",
            Status::Dropped => "dropped",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "pending" => Status::Pending,
            "candidate" => Status::Candidate,
            "ok" => Status::Ok,
            "failed" => Status::Failed,
            "dropped" => Status::Dropped,
            other => bail!("unknown contract status {other:?}"),
        })
    }
}

/// A frontier entry that is due for fetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub id: String,
    pub code_hash: Option<String>,
    pub state_hash: Option<String>,
    pub state_blob: Option<String>,
    pub kind: Option<String>,
    pub depth: u32,
    pub status: Status,
    pub failures: u32,
}

/// A doc as tracked for change detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocRow {
    pub doc_id: u64,
    pub item_key: String,
    pub kind: String,
    pub hash: String,
}

/// Everything learnt from one successful fetch, written in one transaction.
#[derive(Debug)]
pub struct FetchOutcome<'a> {
    pub id: &'a str,
    pub code_hash: &'a str,
    pub kind: &'a str,
    pub state_hash: &'a str,
    pub now: i64,
    pub next_fetch: i64,
    /// `(item_key, kind, hash)` of every indexed doc now in the contract.
    pub docs: &'a [(String, String, String)],
    pub discovered: &'a [Discovered],
    /// Title of the contract's main doc, used to label its app.
    pub title: Option<&'a str>,
    pub aliases: &'a [Alias],
    pub code_links: &'a [String],
    pub app_code: &'a [AppCode],
}

/// How a source repo was found; declaration order is the preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Method {
    /// `[[source]]` in `seeds.toml`.
    Known,
    /// GitHub code search for the contract id.
    CodeSearch,
    /// An Atlas entry's code-host URL.
    Atlas,
    /// Code-host links on the site itself.
    SiteLinks,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Known => "known",
            Method::CodeSearch => "code-search",
            Method::Atlas => "atlas",
            Method::SiteLinks => "site-links",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "known" => Method::Known,
            "code-search" => Method::CodeSearch,
            "atlas" => Method::Atlas,
            "site-links" => Method::SiteLinks,
            other => bail!("unknown source method {other:?}"),
        })
    }
}

/// Declaration order is the preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
            Confidence::Low => "low",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "high" => Confidence::High,
            "medium" => Confidence::Medium,
            "low" => Confidence::Low,
            other => bail!("unknown source confidence {other:?}"),
        })
    }
}

/// A source repo of a contract (`sources` table).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Source {
    pub contract_id: String,
    /// Normalized by `links::normalize_code_url`: `https://<host>/<owner>/<repo>`.
    pub repo_url: String,
    pub method: Method,
    pub confidence: Confidence,
}

/// The app a code hash is attributed to (see `app_code`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub site_id: String,
    pub label: String,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        MIGRATIONS
            .to_latest(&mut conn)
            .context("migrating the store")?;
        Ok(Self { conn })
    }

    /// Add a seed (depth 0, fetched before anything else). Revives a dropped contract.
    pub fn add_seed(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO contracts (id, depth, status, seed) VALUES (?1, 0, 'pending', 1)
             ON CONFLICT (id) DO UPDATE SET
                seed = 1,
                depth = 0,
                status = CASE WHEN status IN ('candidate', 'dropped') THEN 'pending' ELSE status END,
                next_fetch = CASE WHEN status = 'dropped' THEN NULL ELSE next_fetch END",
            [id],
        )?;
        Ok(())
    }

    /// Enqueue a contract our node hosts: depth 0 at normal priority (not a seed, not a
    /// candidate). Revives a candidate or a dropped contract. Returns whether it was new.
    pub fn add_hosted(&self, id: &str) -> Result<bool> {
        let known = self.status(id)?.is_some();
        self.conn.execute(
            "INSERT INTO contracts (id, depth, found_via, status) VALUES (?1, 0, 'node-cache', 'pending')
             ON CONFLICT (id) DO UPDATE SET
                depth = 0,
                status = CASE WHEN status IN ('candidate', 'dropped') THEN 'pending' ELSE status END,
                next_fetch = CASE WHEN status = 'dropped' THEN NULL ELSE next_fetch END",
            [id],
        )?;
        Ok(!known)
    }

    /// Contracts due at `now`, best first: seeds, then linked before candidates, then shallow first.
    pub fn due(&self, now: i64, limit: usize) -> Result<Vec<Due>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DUE_COLUMNS} FROM contracts
             WHERE status != 'dropped'
               AND (next_fetch IS NULL OR next_fetch <= ?1)
               AND id NOT IN (SELECT contract_id FROM blocklist WHERE contract_id IS NOT NULL)
             ORDER BY seed DESC, status = 'candidate', depth, next_fetch NULLS FIRST
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![now, limit as i64], due_row)?;
        rows.map(|row| row?).collect()
    }

    /// The frontier entry of one contract, due or not.
    pub fn due_entry(&self, id: &str) -> Result<Option<Due>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DUE_COLUMNS} FROM contracts WHERE id = ?1"
        ))?;
        stmt.query_row([id], due_row).optional()?.transpose()
    }

    /// Earliest scheduled fetch among contracts that are not due yet (blocklisted ones excluded).
    pub fn next_due_at(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT min(next_fetch) FROM contracts
             WHERE status != 'dropped'
               AND id NOT IN (SELECT contract_id FROM blocklist WHERE contract_id IS NOT NULL)",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn status(&self, id: &str) -> Result<Option<Status>> {
        let status: Option<String> = self
            .conn
            .query_row("SELECT status FROM contracts WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        status.as_deref().map(Status::parse).transpose()
    }

    /// The state hash matched the last fetch: only reschedule.
    pub fn record_unchanged(&self, id: &str, now: i64, next_fetch: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE contracts SET fetched_at = ?2, next_fetch = ?3, status = 'ok', failures = 0
             WHERE id = ?1",
            params![id, now, next_fetch],
        )?;
        Ok(())
    }

    /// A fetch failed; the caller computed the back-off from the previous failure count.
    pub fn record_failure(&self, id: &str, next_fetch: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE contracts SET next_fetch = ?2, failures = failures + 1,
                status = CASE WHEN status = 'candidate' THEN 'candidate' ELSE 'failed' END
             WHERE id = ?1",
            params![id, next_fetch],
        )?;
        Ok(())
    }

    pub fn drop_candidate(&self, id: &str) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE contracts SET status = 'dropped' WHERE id = ?1 AND status = 'candidate'",
            [id],
        )?;
        if n != 1 {
            bail!("{id} is not a candidate");
        }
        Ok(())
    }

    pub fn block_contract(&self, id: &str, reason: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO blocklist (contract_id, reason) VALUES (?1, ?2)",
            params![id, reason],
        )?;
        Ok(())
    }

    pub fn docs_of(&self, contract_id: &str) -> Result<Vec<DocRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT doc_id, item_key, kind, hash FROM docs WHERE contract_id = ?1 ORDER BY doc_id",
        )?;
        let rows = stmt.query_map([contract_id], |r| {
            Ok(DocRow {
                doc_id: r.get::<_, i64>(0)? as u64,
                item_key: r.get(1)?,
                kind: r.get(2)?,
                hash: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Stable doc id for each item key, allocating new ids as needed. A newly allocated doc
    /// gets an empty hash, so it counts as changed until [`Store::record_fetch`] stores its
    /// real hash.
    pub fn assign_doc_ids(
        &mut self,
        contract_id: &str,
        items: &[(String, String)],
    ) -> Result<Vec<u64>> {
        let tx = self.conn.transaction()?;
        let ids = {
            // Look up before inserting: an upsert would advance the AUTOINCREMENT counter
            // even when it hits an existing row, leaving holes in the id space.
            let mut find = tx.prepare_cached(
                "SELECT doc_id FROM docs WHERE contract_id = ?1 AND item_key = ?2",
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO docs (contract_id, item_key, kind, hash) VALUES (?1, ?2, ?3, '')
                 RETURNING doc_id",
            )?;
            let mut ids = Vec::with_capacity(items.len());
            for (item_key, kind) in items {
                let id: i64 = match find
                    .query_row(params![contract_id, item_key], |r| r.get(0))
                    .optional()?
                {
                    Some(id) => id,
                    None => insert.query_row(params![contract_id, item_key, kind], |r| r.get(0))?,
                };
                ids.push(id as u64);
            }
            ids
        };
        tx.commit()?;
        Ok(ids)
    }

    /// Store a successful fetch: contract row, doc hashes (docs not listed are deleted),
    /// outgoing edges (replaced), newly discovered contracts, and the aliases, code links
    /// and app code the contract gives (all replaced). Returns how many `unknown` contracts
    /// were made due for re-classification because their code now belongs to this app.
    pub fn record_fetch(&mut self, f: &FetchOutcome) -> Result<usize> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE contracts SET code_hash = ?2, kind = ?3, state_hash = ?4, fetched_at = ?5,
                next_fetch = ?6, status = 'ok', failures = 0
             WHERE id = ?1",
            params![f.id, f.code_hash, f.kind, f.state_hash, f.now, f.next_fetch],
        )?;

        tx.execute(
            "CREATE TEMP TABLE IF NOT EXISTS current_keys (item_key TEXT PRIMARY KEY)",
            [],
        )?;
        tx.execute("DELETE FROM current_keys", [])?;
        {
            let mut keep = tx.prepare_cached("INSERT INTO current_keys VALUES (?1)")?;
            let mut upd = tx.prepare_cached(
                "UPDATE docs SET kind = ?3, hash = ?4 WHERE contract_id = ?1 AND item_key = ?2",
            )?;
            for (item_key, kind, hash) in f.docs {
                keep.execute([item_key])?;
                if upd.execute(params![f.id, item_key, kind, hash])? != 1 {
                    bail!("doc {item_key:?} of {} has no doc id", f.id);
                }
            }
        }
        tx.execute(
            "DELETE FROM docs WHERE contract_id = ?1
             AND item_key NOT IN (SELECT item_key FROM current_keys)",
            [f.id],
        )?;

        tx.execute("DELETE FROM edges WHERE src_contract = ?1", [f.id])?;
        let depth: u32 =
            tx.query_row("SELECT depth FROM contracts WHERE id = ?1", [f.id], |r| {
                r.get(0)
            })?;
        {
            let mut enqueue = tx.prepare_cached(ENQUEUE)?;
            let mut edge = tx.prepare_cached("INSERT OR IGNORE INTO edges VALUES (?1, ?2)")?;
            for d in f.discovered {
                if d.id == f.id {
                    continue;
                }
                let status = if d.candidate {
                    Status::Candidate
                } else {
                    Status::Pending
                };
                enqueue.execute(params![d.id, depth + 1, f.id, status.as_str()])?;
                edge.execute(params![f.id, d.id])?;
            }
        }

        tx.execute(
            "UPDATE contracts SET title = ?2 WHERE id = ?1",
            params![f.id, f.title],
        )?;
        tx.execute("DELETE FROM aliases WHERE source_contract = ?1", [f.id])?;
        {
            let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO aliases VALUES (?1, ?2, ?3)")?;
            for a in f.aliases {
                ins.execute(params![a.target, a.name, f.id])?;
            }
        }
        tx.execute("DELETE FROM code_links WHERE contract_id = ?1", [f.id])?;
        {
            let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO code_links VALUES (?1, ?2)")?;
            for url in f.code_links {
                ins.execute(params![f.id, url])?;
            }
        }
        tx.execute("DELETE FROM app_code WHERE site_id = ?1", [f.id])?;
        {
            let mut ins =
                tx.prepare_cached("INSERT OR IGNORE INTO app_code VALUES (?1, ?2, ?3, 'high')")?;
            for c in f.app_code {
                ins.execute(params![c.code_hash, f.id, c.file])?;
            }
        }
        // Contracts already classified `unknown` whose code now belongs to an app: forget
        // their state hash so the next fetch re-extracts them, and make them due now.
        let reclassified = tx.execute(
            "UPDATE contracts SET next_fetch = ?2, state_hash = NULL
             WHERE kind = 'unknown'
               AND code_hash IN (SELECT code_hash FROM app_code WHERE site_id = ?1)",
            params![f.id, f.now],
        )?;
        tx.commit()?;
        Ok(reclassified)
    }

    /// Point a contract at its latest raw blobs (before extraction, so the bytes are kept
    /// even when extraction fails). `code` is `(code_hash, code_blob)` when the code was
    /// fetched. Returns the blobs that nothing references any more; the caller deletes them.
    pub fn record_blobs(
        &mut self,
        id: &str,
        state_blob: &str,
        code: Option<(&str, &str)>,
    ) -> Result<Vec<String>> {
        let tx = self.conn.transaction()?;
        let (old_state, old_code): (Option<String>, Option<String>) = tx.query_row(
            "SELECT state_blob, code_blob FROM contracts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "UPDATE contracts SET state_blob = ?2 WHERE id = ?1",
            params![id, state_blob],
        )?;
        if let Some((code_hash, code_blob)) = code {
            tx.execute(
                "UPDATE contracts SET code_hash = ?2, code_blob = ?3 WHERE id = ?1",
                params![id, code_hash, code_blob],
            )?;
        }
        let mut orphans = Vec::new();
        for old in [old_state, old_code].into_iter().flatten() {
            if orphans.contains(&old) {
                continue;
            }
            let refs: i64 = tx.query_row(BLOB_REFS, [&old], |r| r.get(0))?;
            if refs == 0 {
                orphans.push(old);
            }
        }
        tx.commit()?;
        Ok(orphans)
    }

    /// `(state_blob, code_blob)` of a contract.
    pub fn blobs_of(&self, id: &str) -> Result<Option<(Option<String>, Option<String>)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT state_blob, code_blob FROM contracts WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Enqueue contracts one level below `src` without recording edges from it: ids found in
    /// its code (shared by every instance, not a link made by this contract) or derived from
    /// it (River rooms under a new room code hash).
    pub fn enqueue_unlinked(&mut self, src: &str, found: &[Discovered]) -> Result<()> {
        let tx = self.conn.transaction()?;
        let depth: u32 = tx.query_row("SELECT depth FROM contracts WHERE id = ?1", [src], |r| {
            r.get(0)
        })?;
        {
            let mut enqueue = tx.prepare_cached(ENQUEUE)?;
            for d in found.iter().filter(|d| d.id != src) {
                let status = if d.candidate {
                    Status::Candidate
                } else {
                    Status::Pending
                };
                enqueue.execute(params![d.id, depth + 1, src, status.as_str()])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The app that ships this code hash: the first site by confidence, then id. Its label
    /// is the site's best alias (shortest, then alphabetical), else its title, else its
    /// short id.
    pub fn app_for_code(&self, code_hash: &str) -> Result<Option<App>> {
        let site: Option<String> = self
            .conn
            .query_row(
                "SELECT site_id FROM app_code WHERE code_hash = ?1
                 ORDER BY confidence = 'high' DESC, site_id LIMIT 1",
                [code_hash],
                |r| r.get(0),
            )
            .optional()?;
        let Some(site_id) = site else {
            return Ok(None);
        };
        let alias: Option<String> = self
            .conn
            .query_row(
                "SELECT name FROM aliases WHERE target = ?1 ORDER BY length(name), name LIMIT 1",
                [&site_id],
                |r| r.get(0),
            )
            .optional()?;
        let title: Option<String> = self.conn.query_row(
            "SELECT title FROM contracts WHERE id = ?1",
            [&site_id],
            |r| r.get(0),
        )?;
        let label = alias
            .or(title.filter(|t| !t.trim().is_empty()))
            .unwrap_or_else(|| site_id.chars().take(8).collect());
        Ok(Some(App { site_id, label }))
    }

    /// Alias names of `target`, leaving out those given by `except_source`.
    pub fn aliases_of(&self, target: &str, except_source: Option<&str>) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT name FROM aliases
             WHERE target = ?1 AND source_contract IS NOT ?2 ORDER BY name",
        )?;
        let rows = stmt.query_map(params![target, except_source], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Targets of the aliases a contract gives.
    pub fn alias_targets_of(&self, source: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT target FROM aliases WHERE source_contract = ?1 ORDER BY target",
        )?;
        let rows = stmt.query_map([source], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn zone_persona(&self, zone_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT persona FROM freenames_zones WHERE zone_id = ?1",
                [zone_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_zone_persona(&self, zone_id: &str, persona: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO freenames_zones VALUES (?1, ?2)
             ON CONFLICT (zone_id) DO UPDATE SET persona = excluded.persona",
            params![zone_id, persona],
        )?;
        Ok(())
    }

    /// Make every fetched contract of `kind` re-extract on a fetch due now.
    pub fn redo_kind(&self, kind: &str, now: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE contracts SET next_fetch = ?2, state_hash = NULL WHERE kind = ?1",
            params![kind, now],
        )?)
    }

    /// Pending contract (not a seed) for a pointer record, fetched at the start of every run.
    pub fn add_pointer(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO contracts (id, depth, found_via, status) VALUES (?1, 0, 'pointer', 'pending')
             ON CONFLICT (id) DO UPDATE SET
                depth = 0,
                status = CASE WHEN status IN ('candidate', 'dropped') THEN 'pending' ELSE status END",
            [id],
        )?;
        Ok(())
    }

    /// The author (hex) of a Freebird feed or inbox, as learnt from a directory, inbox, feed
    /// or the contract's parameters.
    pub fn freebird_author(&self, contract_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT author FROM freebird_authors WHERE contract_id = ?1",
                [contract_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// `(contract_id, author hex)` pairs. The id is derived from the author, so an existing
    /// row is never changed.
    pub fn add_freebird_authors(&mut self, rows: &[(String, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut ins = tx.prepare_cached(
                "INSERT INTO freebird_authors VALUES (?1, ?2)
                 ON CONFLICT (contract_id) DO NOTHING",
            )?;
            for (id, author) in rows {
                ins.execute(params![id, author])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Owner verifying key (base58) of a River room.
    pub fn river_room_owner(&self, room_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT owner_vk FROM river_rooms WHERE room_id = ?1",
                [room_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// `(room_id, owner_vk base58)` pairs.
    pub fn add_river_rooms(&mut self, rows: &[(String, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut ins = tx.prepare_cached(
                "INSERT INTO river_rooms VALUES (?1, ?2) ON CONFLICT (room_id) DO NOTHING",
            )?;
            for (room, owner) in rows {
                ins.execute(params![room, owner])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Every known River room owner (base58), sorted.
    pub fn river_owners(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT owner_vk FROM river_rooms ORDER BY owner_vk")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `(version, code_hash)` of the last record a pointer resolved to.
    pub fn pointer_floor(&self, pointer_id: &str) -> Result<Option<(u32, [u8; 32])>> {
        let row: Option<(u32, String)> = self
            .conn
            .query_row(
                "SELECT version, code_hash FROM pointer_floors WHERE pointer_id = ?1",
                [pointer_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(v, h)| {
            let hash: [u8; 32] = hex::decode(&h)
                .ok()
                .and_then(|b| b.try_into().ok())
                .with_context(|| format!("pointer floor of {pointer_id}: bad code hash {h:?}"))?;
            Ok((v, hash))
        })
        .transpose()
    }

    /// Raise a pointer's anti-rollback floor. Lowering it is refused: the resolver never
    /// accepts a record below the floor, so a lower version here is a bug.
    pub fn set_pointer_floor(
        &self,
        pointer_id: &str,
        version: u32,
        code_hash: &[u8; 32],
    ) -> Result<()> {
        if let Some((old, _)) = self.pointer_floor(pointer_id)?
            && old > version
        {
            bail!("pointer {pointer_id}: floor would go back from version {old} to {version}");
        }
        self.conn.execute(
            "INSERT INTO pointer_floors VALUES (?1, ?2, ?3)
             ON CONFLICT (pointer_id) DO UPDATE SET
                version = excluded.version, code_hash = excluded.code_hash",
            params![pointer_id, version, hex::encode(code_hash)],
        )?;
        Ok(())
    }

    /// Replace the sources found by `method`: for one contract when `contract_id` is given,
    /// else every source of that method. Returns the contracts whose rows were touched
    /// (before or after), so the caller can re-index the ones whose best source changed.
    pub fn replace_sources(
        &mut self,
        method: Method,
        contract_id: Option<&str>,
        rows: &[Source],
    ) -> Result<BTreeSet<String>> {
        let tx = self.conn.transaction()?;
        let mut touched = BTreeSet::new();
        {
            let mut old = tx.prepare_cached(
                "SELECT DISTINCT contract_id FROM sources
                 WHERE method = ?1 AND (?2 IS NULL OR contract_id = ?2)",
            )?;
            for id in old.query_map(params![method.as_str(), contract_id], |r| r.get(0))? {
                touched.insert(id?);
            }
        }
        tx.execute(
            "DELETE FROM sources WHERE method = ?1 AND (?2 IS NULL OR contract_id = ?2)",
            params![method.as_str(), contract_id],
        )?;
        {
            let mut ins =
                tx.prepare_cached("INSERT OR IGNORE INTO sources VALUES (?1, ?2, ?3, ?4)")?;
            for r in rows {
                if r.method != method || contract_id.is_some_and(|c| c != r.contract_id) {
                    bail!("source {r:?} does not belong to this replacement");
                }
                ins.execute(params![
                    r.contract_id,
                    r.repo_url,
                    r.method.as_str(),
                    r.confidence.as_str()
                ])?;
                touched.insert(r.contract_id.clone());
            }
        }
        tx.commit()?;
        Ok(touched)
    }

    /// Sources of one contract (or of all), best first per contract.
    pub fn sources(&self, contract_id: Option<&str>) -> Result<Vec<Source>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT contract_id, repo_url, method, confidence FROM sources
             WHERE ?1 IS NULL OR contract_id = ?1
             ORDER BY contract_id,
                CASE confidence WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END,
                CASE method WHEN 'known' THEN 0 WHEN 'code-search' THEN 1
                            WHEN 'atlas' THEN 2 ELSE 3 END,
                repo_url",
        )?;
        let rows = stmt.query_map([contract_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (contract_id, repo_url, method, confidence) = row?;
            Ok(Source {
                contract_id,
                repo_url,
                method: Method::parse(&method)?,
                confidence: Confidence::parse(&confidence)?,
            })
        })
        .collect()
    }

    /// Highest confidence, then method order known > code-search > atlas > site-links.
    pub fn best_source(&self, contract_id: &str) -> Result<Option<Source>> {
        Ok(self.sources(Some(contract_id))?.into_iter().next())
    }

    /// Website contracts (sites and app sites) with no code search since `searched_before`:
    /// never searched first, then seeds and shallow ones.
    pub fn code_search_due(&self, searched_before: i64, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT c.id FROM contracts c LEFT JOIN code_search s ON s.contract_id = c.id
             WHERE c.kind = 'website' AND c.status = 'ok'
               AND (s.searched_at IS NULL OR s.searched_at < ?1)
             ORDER BY s.searched_at NULLS FIRST, c.seed DESC, c.depth, c.id
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![searched_before, limit as i64], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn record_code_search(&self, contract_id: &str, now: i64, result_json: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO code_search VALUES (?1, ?2, ?3)
             ON CONFLICT (contract_id) DO UPDATE SET
                searched_at = excluded.searched_at, result_json = excluded.result_json",
            params![contract_id, now, result_json],
        )?;
        Ok(())
    }

    /// Every cached code search as `(contract_id, result_json)`, by contract id.
    pub fn code_search_results(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT contract_id, result_json FROM code_search ORDER BY contract_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The code links recorded at a contract's last fetch.
    pub fn code_links_of(&self, contract_id: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT url FROM code_links WHERE contract_id = ?1 ORDER BY url")?;
        let rows = stmt.query_map([contract_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    #[cfg(test)]
    pub fn code_search_result(&self, contract_id: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT searched_at, result_json FROM code_search WHERE contract_id = ?1",
                [contract_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    #[cfg(test)]
    pub fn kind(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT kind FROM contracts WHERE id = ?1", [id], |r| {
                r.get(0)
            })?)
    }

    #[cfg(test)]
    pub fn reschedule_all(&self, at: i64) -> Result<()> {
        self.conn
            .execute("UPDATE contracts SET next_fetch = ?1", [at])?;
        Ok(())
    }

    pub fn edges_from(&self, src: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT dst_contract FROM edges WHERE src_contract = ?1 ORDER BY dst_contract",
        )?;
        let rows = stmt.query_map([src], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn depth(&self, id: &str) -> Result<Option<u32>> {
        Ok(self
            .conn
            .query_row("SELECT depth FROM contracts WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered(id: &str, candidate: bool) -> Discovered {
        Discovered {
            id: id.into(),
            candidate,
        }
    }

    #[test]
    fn hosted_contracts_rank_after_seeds() {
        let s = Store::open_in_memory().unwrap();
        assert!(s.add_hosted("H").unwrap());
        s.add_seed("S").unwrap();
        assert!(!s.add_hosted("H").unwrap());
        let due: Vec<_> = s.due(0, 10).unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(due, vec!["S", "H"]);
        assert_eq!(s.depth("H").unwrap(), Some(0));
    }

    #[test]
    fn migrations_are_valid() {
        MIGRATIONS.validate().unwrap();
    }

    #[test]
    fn doc_ids_are_stable_and_dense() {
        let mut s = Store::open_in_memory().unwrap();
        s.add_seed("A").unwrap();
        let items = |keys: &[&str]| -> Vec<(String, String)> {
            keys.iter()
                .map(|k| (k.to_string(), "page".into()))
                .collect()
        };
        let first = s.assign_doc_ids("A", &items(&["/a", "/b"])).unwrap();
        assert_eq!(first, vec![1, 2]);
        // Re-upsert in another order, plus one new key.
        let again = s.assign_doc_ids("A", &items(&["/c", "/b", "/a"])).unwrap();
        assert_eq!(again, vec![3, 2, 1]);

        let docs = [("/a".to_string(), "page".to_string(), "h1".to_string())];
        s.record_fetch(&FetchOutcome {
            id: "A",
            code_hash: "C",
            kind: "website",
            state_hash: "S",
            now: 10,
            next_fetch: 20,
            docs: &docs,
            discovered: &[],
            title: None,
            aliases: &[],
            code_links: &[],
            app_code: &[],
        })
        .unwrap();
        let rows = s.docs_of("A").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].doc_id, rows[0].hash.as_str()), (1, "h1"));
        // Freed ids are not reused.
        assert_eq!(s.assign_doc_ids("A", &items(&["/d"])).unwrap(), vec![4]);
    }

    #[test]
    fn frontier_order_and_discovery() {
        let mut s = Store::open_in_memory().unwrap();
        s.add_seed("A").unwrap();
        s.assign_doc_ids("A", &[]).unwrap();
        s.record_fetch(&FetchOutcome {
            id: "A",
            code_hash: "C",
            kind: "unknown",
            state_hash: "S",
            now: 0,
            next_fetch: 100,
            docs: &[],
            discovered: &[discovered("Z", true), discovered("B", false)],
            title: None,
            aliases: &[],
            code_links: &[],
            app_code: &[],
        })
        .unwrap();
        let due: Vec<_> = s.due(0, 10).unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(due, vec!["B", "Z"]);
        assert_eq!(s.depth("B").unwrap(), Some(1));
        assert_eq!(s.edges_from("A").unwrap(), vec!["B", "Z"]);
        assert_eq!(s.status("Z").unwrap(), Some(Status::Candidate));

        s.drop_candidate("Z").unwrap();
        assert_eq!(s.due(0, 10).unwrap().len(), 1);
        // A real link revives a dropped candidate.
        s.record_fetch(&FetchOutcome {
            id: "A",
            code_hash: "C",
            kind: "unknown",
            state_hash: "S2",
            now: 0,
            next_fetch: 100,
            docs: &[],
            discovered: &[discovered("Z", false)],
            title: None,
            aliases: &[],
            code_links: &[],
            app_code: &[],
        })
        .unwrap();
        assert_eq!(s.status("Z").unwrap(), Some(Status::Pending));
        assert_eq!(s.edges_from("A").unwrap(), vec!["Z"]);

        s.block_contract("B", "test").unwrap();
        let due: Vec<_> = s.due(0, 10).unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(due, vec!["Z"]);
        assert_eq!(s.due(100, 10).unwrap()[0].id, "A");
    }
}
