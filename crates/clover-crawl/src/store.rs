//! The two SQLite databases (DESIGN.md §3, "Crawled vs processed data"):
//!
//! * `crawl.sqlite` holds the **original** data: the frontier and schedule, fetch status
//!   and back-off, code hashes, blob references and contract parameters, the doc id
//!   registry, the blocklist, pointer floors and cached GitHub code searches.
//! * `processed.sqlite` holds everything **derived** by classification and extraction:
//!   kinds, docs, edges, aliases, code links, the app map, sources, Freebird authors,
//!   River rooms and FreeNames zone personas. It can be deleted and rebuilt with
//!   `clover-search reprocess`.
//!
//! One connection opens `crawl.sqlite` and attaches `processed.sqlite` as `processed_db`.
//! Table names are distinct across the two, so queries name tables without a schema.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use rusqlite_migration::{M, Migrations};

use crate::extract::{Alias, AppCode, AuthorName, Discovered};

/// [`Store::llm_due`] first takes this many docs of every contract, then the rest.
pub const LLM_FIRST_PER_CONTRACT: i64 = 3;
/// Contract PageRank for [`Store::llm_due`]; connection-local, so no migration.
const LLM_RANK_TABLE: &str =
    "CREATE TEMP TABLE IF NOT EXISTS llm_rank (contract_id TEXT PRIMARY KEY, rank REAL NOT NULL)";

static CRAWL_MIGRATIONS: LazyLock<Migrations<'static>> = LazyLock::new(|| {
    Migrations::new(vec![
        M::up(
            "CREATE TABLE contracts (
            id TEXT PRIMARY KEY NOT NULL,
            code_hash TEXT,
            fetched_at INTEGER,
            next_fetch INTEGER,
            depth INTEGER NOT NULL,
            found_via TEXT,
            status TEXT NOT NULL
                CHECK (status IN ('pending', 'candidate', 'ok', 'failed', 'dropped')),
            seed INTEGER NOT NULL DEFAULT 0,
            failures INTEGER NOT NULL DEFAULT 0,
            -- Latest fetched state and the code (blob hashes, see blobs.rs).
            state_blob TEXT,
            code_blob TEXT,
            -- The instance's parameters, from the GET that returned the code.
            params BLOB
        );
        CREATE INDEX contracts_frontier ON contracts (status, next_fetch);
        CREATE INDEX contracts_state_blob ON contracts (state_blob);
        CREATE INDEX contracts_code_blob ON contracts (code_blob);
        CREATE INDEX contracts_code_hash ON contracts (code_hash);

        -- Doc id registry: ids are allocated once per (contract, item key) and never
        -- reused, so they survive rebuilding the processed data.
        CREATE TABLE doc_ids (
            doc_id INTEGER PRIMARY KEY AUTOINCREMENT,
            contract_id TEXT NOT NULL,
            item_key TEXT NOT NULL,
            UNIQUE (contract_id, item_key)
        );

        CREATE TABLE blocklist (
            contract_id TEXT,
            author TEXT,
            reason TEXT NOT NULL,
            CHECK ((contract_id IS NULL) != (author IS NULL))
        );
        CREATE UNIQUE INDEX blocklist_contract ON blocklist (contract_id);
        CREATE UNIQUE INDEX blocklist_author ON blocklist (author);

        CREATE TABLE pointer_floors (
            pointer_id TEXT PRIMARY KEY NOT NULL,
            version INTEGER NOT NULL,
            code_hash TEXT NOT NULL
        );

        CREATE TABLE code_search (
            contract_id TEXT PRIMARY KEY NOT NULL,
            searched_at INTEGER NOT NULL,
            result_json TEXT NOT NULL
        );

        -- Copied by `migrate-layout` from a single-database data dir, where contract
        -- parameters were not kept: what the old crawl learnt from them (and from
        -- directories, invites, seeds). Loaded into the processed tables on every run.
        CREATE TABLE migrated_freebird_authors (
            contract_id TEXT PRIMARY KEY NOT NULL,
            author TEXT NOT NULL
        );
        CREATE TABLE migrated_river_rooms (
            room_id TEXT PRIMARY KEY NOT NULL,
            owner_vk TEXT NOT NULL
        );
        CREATE TABLE migrated_freenames_zones (
            zone_id TEXT PRIMARY KEY NOT NULL,
            persona TEXT NOT NULL
        );",
        ),
        // Headless renders of websites (DESIGN.md §13): crawl data, written by `render`.
        M::up(
            "CREATE TABLE renders (
            contract_id TEXT PRIMARY KEY NOT NULL,
            -- Latest good render (zstd JSON `clover_render::Render` blob), kept on failures.
            blob TEXT,
            -- The site's state blob that render saw.
            state_blob TEXT,
            rendered_at INTEGER,
            next_render INTEGER NOT NULL DEFAULT 0,
            failures INTEGER NOT NULL DEFAULT 0
        ) WITHOUT ROWID;
        CREATE INDEX renders_blob ON renders (blob);",
        ),
        // LLM judgments (DESIGN.md §3 "LLM judgments"): crawl data, the model's answers.
        M::up(
            "CREATE TABLE llm (
            -- Content hash of the judged doc (processed `docs.hash`).
            hash TEXT PRIMARY KEY NOT NULL,
            -- `llm::LLM_VERSION` of the stored answer (of the failing request, without one).
            version INTEGER NOT NULL,
            judged_at INTEGER,
            -- The model's answer (`llm::Judgment` JSON); kept when a re-judgment fails.
            result TEXT,
            failures INTEGER NOT NULL DEFAULT 0,
            next_try INTEGER NOT NULL DEFAULT 0
        ) WITHOUT ROWID;",
        ),
        // What LLM requests cost, for the hourly spend limit (`crawl::Judging`).
        M::up(
            "CREATE TABLE llm_spend (
            at INTEGER NOT NULL,
            usd REAL NOT NULL
        );
        CREATE INDEX llm_spend_at ON llm_spend (at);",
        ),
        // Content reports (DESIGN.md §14): what searchers reported and what was decided.
        M::up(
            "CREATE TABLE reports (
            -- BLAKE3 (hex) of the sealed report as it sat in the inbox.
            id TEXT PRIMARY KEY NOT NULL,
            received_at INTEGER NOT NULL,
            -- `nsfw` or `csam`; NULL when the report could not be read.
            kind TEXT,
            target_contract TEXT,
            -- A doc's item key; NULL: the whole contract.
            target_item TEXT,
            url TEXT,
            note TEXT NOT NULL DEFAULT '',
            -- `viso:<persona>` or `anon:<key>` (base58).
            reporter TEXT,
            -- 1: a Viso credential that checked out.
            verified INTEGER NOT NULL DEFAULT 0,
            -- `pending`, `accepted` or `rejected`.
            status TEXT NOT NULL DEFAULT 'pending',
            decided_at INTEGER,
            -- `admin`, `llm`, or `check` (refused when received: `reason` says why).
            decided_by TEXT,
            reason TEXT,
            -- The LLM moderation answer (JSON), when there was one.
            llm TEXT
        ) WITHOUT ROWID;
        CREATE INDEX reports_status ON reports (status, verified DESC, received_at);
        CREATE INDEX reports_target ON reports (target_contract, target_item);
        -- What accepted reports do to a contract (item_key NULL) or one doc.
        CREATE VIEW report_state AS
            SELECT target_contract AS contract_id, target_item AS item_key,
                   MAX(kind = 'csam') AS blacklisted, MAX(kind = 'nsfw') AS forced_nsfw
            FROM reports WHERE status = 'accepted'
            GROUP BY target_contract, target_item;
        -- Small operator settings (e.g. `llm_moderation`).
        CREATE TABLE settings (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL) WITHOUT ROWID;",
        ),
    ])
});

static PROCESSED_MIGRATIONS: LazyLock<Migrations<'static>> = LazyLock::new(|| {
    Migrations::new(vec![
        M::up(
            "-- Classification of each contract and the state it was last processed at.
        CREATE TABLE processed (
            contract_id TEXT PRIMARY KEY NOT NULL,
            kind TEXT NOT NULL,
            -- NULL: due for re-processing (e.g. its code now belongs to a known app).
            state_hash TEXT,
            -- Title of the contract's main doc, used to label its app.
            title TEXT
        );
        CREATE INDEX processed_kind ON processed (kind);

        CREATE TABLE docs (
            doc_id INTEGER PRIMARY KEY NOT NULL,
            contract_id TEXT NOT NULL,
            item_key TEXT NOT NULL,
            kind TEXT NOT NULL,
            hash TEXT NOT NULL,
            UNIQUE (contract_id, item_key)
        );

        CREATE TABLE edges (
            src_contract TEXT NOT NULL,
            dst_contract TEXT NOT NULL,
            PRIMARY KEY (src_contract, dst_contract)
        ) WITHOUT ROWID;

        CREATE TABLE app_code (
            code_hash TEXT NOT NULL,
            site_id TEXT NOT NULL,
            file TEXT NOT NULL,
            confidence TEXT NOT NULL CHECK (confidence IN ('high', 'low')),
            PRIMARY KEY (code_hash, site_id, file)
        ) WITHOUT ROWID;
        CREATE INDEX app_code_site ON app_code (site_id);

        CREATE TABLE aliases (
            target TEXT NOT NULL,
            name TEXT NOT NULL,
            source_contract TEXT NOT NULL,
            PRIMARY KEY (target, name, source_contract)
        ) WITHOUT ROWID;
        CREATE INDEX aliases_source ON aliases (source_contract);

        CREATE TABLE code_links (
            contract_id TEXT NOT NULL,
            url TEXT NOT NULL,
            PRIMARY KEY (contract_id, url)
        ) WITHOUT ROWID;

        CREATE TABLE freenames_zones (
            zone_id TEXT PRIMARY KEY NOT NULL,
            persona TEXT NOT NULL
        );

        CREATE TABLE freebird_authors (
            contract_id TEXT PRIMARY KEY NOT NULL,
            author TEXT NOT NULL
        );

        CREATE TABLE river_rooms (
            room_id TEXT PRIMARY KEY NOT NULL,
            owner_vk TEXT NOT NULL
        );
        CREATE INDEX river_rooms_owner ON river_rooms (owner_vk);

        CREATE TABLE sources (
            contract_id TEXT NOT NULL,
            repo_url TEXT NOT NULL,
            method TEXT NOT NULL
                CHECK (method IN ('known', 'code-search', 'atlas', 'site-links')),
            confidence TEXT NOT NULL CHECK (confidence IN ('high', 'medium', 'low')),
            PRIMARY KEY (contract_id, repo_url, method)
        ) WITHOUT ROWID;
        CREATE INDEX sources_method ON sources (method);",
        ),
        // Processor versions (DESIGN.md §3): what classified and extracted each contract.
        // Rows from before this migration get 0, so they are all re-done once.
        M::up(
            "ALTER TABLE processed ADD COLUMN classify_version INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE processed ADD COLUMN extractor_version INTEGER NOT NULL DEFAULT 0;",
        ),
        // Renders (DESIGN.md §13): the render a website was last extracted with, and the
        // contracts each site's app read while rendered (app attribution).
        M::up(
            "ALTER TABLE processed ADD COLUMN render_blob TEXT;
             CREATE TABLE app_reads (
                contract_id TEXT NOT NULL,
                site_id TEXT NOT NULL,
                PRIMARY KEY (contract_id, site_id)
             ) WITHOUT ROWID;
             CREATE INDEX app_reads_site ON app_reads (site_id);",
        ),
        // NSFW docs (DESIGN.md §6 "NSFW"): flagged by their source.
        M::up("ALTER TABLE docs ADD COLUMN nsfw INTEGER NOT NULL DEFAULT 0;"),
        // Media (DESIGN.md §6 "Media"): what file a contract's state is, and the contract
        // a doc previews.
        M::up(
            "CREATE TABLE media (
                contract_id TEXT PRIMARY KEY NOT NULL,
                mime TEXT NOT NULL,
                width INTEGER NOT NULL,
                height INTEGER NOT NULL,
                blurhash TEXT NOT NULL,
                file TEXT
             ) WITHOUT ROWID;
             ALTER TABLE docs ADD COLUMN preview TEXT;",
        ),
        // What a doc is when no previewed file says it (`Doc::media`, a `Media` name).
        M::up("ALTER TABLE docs ADD COLUMN media TEXT;"),
        // Authors' display names as each contract gives them (DESIGN.md §6 "Author names").
        M::up(
            "CREATE TABLE author_names (
                contract_id TEXT NOT NULL,
                author TEXT NOT NULL,
                name TEXT NOT NULL,
                PRIMARY KEY (contract_id, author)
             ) WITHOUT ROWID;",
        ),
    ])
});

/// Schema name `processed.sqlite` is attached under.
const PROCESSED_SCHEMA: &str = "processed_db";

/// The last schema version of the single-database layout (`data/clover.sqlite`).
const OLD_LAYOUT_VERSION: i64 = 3;

/// Insert or revive a discovered contract: `?1` id, `?2` depth, `?3` found via, `?4` status.
const ENQUEUE: &str = "INSERT INTO contracts (id, depth, found_via, status) VALUES (?1, ?2, ?3, ?4)
     ON CONFLICT (id) DO UPDATE SET
        depth = min(depth, excluded.depth),
        status = CASE WHEN excluded.status = 'pending' AND status IN ('candidate', 'dropped')
                      THEN 'pending' ELSE status END,
        next_fetch = CASE WHEN excluded.status = 'pending' AND status = 'dropped'
                          THEN NULL ELSE next_fetch END";

/// [`ENQUEUE`] for ids rediscovered by reprocessing stored content: a dropped candidate
/// found again, even only as a candidate, becomes a candidate due now (the crawl revives
/// dropped ones on real links only, so repeated literals don't churn).
const ENQUEUE_REDISCOVERED: &str = "INSERT INTO contracts (id, depth, found_via, status)
     VALUES (?1, ?2, ?3, ?4)
     ON CONFLICT (id) DO UPDATE SET
        depth = min(depth, excluded.depth),
        status = CASE WHEN excluded.status = 'pending' AND status IN ('candidate', 'dropped')
                      THEN 'pending'
                      WHEN status = 'dropped' THEN 'candidate'
                      ELSE status END,
        next_fetch = CASE WHEN status = 'dropped' THEN NULL ELSE next_fetch END";

/// How [`Store::enqueue_unlinked`] treats ids already in the frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revive {
    /// The crawl: only a real link revives a dropped candidate.
    OnLinks,
    /// Reprocessing: any rediscovery revives a dropped candidate.
    Always,
}

/// What an [`Store::enqueue_unlinked`] call did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Enqueued {
    /// Ids not in the frontier before.
    pub added: usize,
    /// Dropped candidates made due again.
    pub revived: usize,
}

/// How many contracts point at a blob, as state or as code.
const BLOB_REFS: &str = "SELECT (SELECT count(*) FROM contracts WHERE state_blob = ?1)
     + (SELECT count(*) FROM contracts WHERE code_blob = ?1)
     + (SELECT count(*) FROM renders WHERE blob = ?1)";

/// `processed` gives the kind and the state hash last processed.
const DUE_SELECT: &str = "SELECT c.id, c.code_hash, p.state_hash, p.kind, c.depth, c.status,
        c.failures, c.state_blob, p.classify_version, p.extractor_version
     FROM contracts c LEFT JOIN processed p ON p.contract_id = c.id";

fn due_row(r: &rusqlite::Row) -> rusqlite::Result<Result<Due>> {
    let status: String = r.get(5)?;
    let kind: Option<String> = r.get(3)?;
    let versions = match &kind {
        Some(_) => Some((r.get(8)?, r.get(9)?)),
        None => None,
    };
    let due = Due {
        id: r.get(0)?,
        code_hash: r.get(1)?,
        state_hash: r.get(2)?,
        kind,
        versions,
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
    /// The state hash the processed data was derived from (`None`: not processed, or due
    /// for re-processing).
    pub state_hash: Option<String>,
    pub state_blob: Option<String>,
    /// As classified when last processed.
    pub kind: Option<String>,
    /// `(classify, extractor)` versions it was last processed with (with `kind`).
    pub versions: Option<(u32, u32)>,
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
    pub nsfw: bool,
    pub preview: Option<String>,
    /// `Doc::media`, by name.
    pub media: Option<String>,
}

/// Everything derived from one contract's state, written to the processed database in one
/// transaction.
#[derive(Debug)]
pub struct ProcessedOutcome<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub state_hash: &'a str,
    pub now: i64,
    /// Every indexed doc now in the contract.
    pub docs: &'a [DocRow],
    /// Links to other contracts (the edges of the link graph).
    pub links: &'a [Discovered],
    /// Title of the contract's main doc, used to label its app.
    pub title: Option<&'a str>,
    pub aliases: &'a [Alias],
    pub code_links: &'a [String],
    /// Authors' display names the contract gives.
    pub names: &'a [AuthorName],
    pub app_code: &'a [AppCode],
    /// Contracts this site's app read while rendered (websites only).
    pub app_reads: &'a [String],
    /// The render blob the docs were extracted with (websites only).
    pub render_blob: Option<&'a str>,
    /// The media file the state is, if any.
    pub media: Option<&'a crate::media::MediaInfo>,
    /// `(classify, extractor)` processor versions (`classify::Versions`).
    pub versions: (u32, u32),
}

/// Original data of a fetched contract, as reprocessing reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub id: String,
    pub code_hash: Option<String>,
    pub state_blob: String,
    pub params: Option<Vec<u8>>,
    /// Latest good render (websites, DESIGN.md §13).
    pub render_blob: Option<String>,
}

/// A website due for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderDue {
    pub id: String,
    pub state_blob: String,
    /// Consecutive failed renders.
    pub failures: u32,
}

/// What `migrate-layout` copied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Migrated {
    pub contracts: usize,
    pub doc_ids: usize,
    pub code_searches: usize,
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

pub use clover_extract::classify::App;

pub struct Store {
    conn: Connection,
    #[cfg(test)]
    _dir: Option<tempfile::TempDir>,
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not valid UTF-8", path.display()))
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    Ok(())
}

/// Open (creating) a database file and bring it to its latest schema.
/// See [`Store::write_tx`].
enum WriteTx<'a> {
    Top(rusqlite::Transaction<'a>),
    Nested(rusqlite::Savepoint<'a>),
}

impl WriteTx<'_> {
    fn commit(self) -> rusqlite::Result<()> {
        match self {
            Self::Top(t) => t.commit(),
            Self::Nested(s) => s.commit(),
        }
    }
}

impl std::ops::Deref for WriteTx<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        match self {
            Self::Top(t) => t,
            Self::Nested(s) => s,
        }
    }
}

fn open_migrated(path: &Path, migrations: &Migrations, what: &str) -> Result<Connection> {
    create_parent(path)?;
    let mut conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    // Wait for the other process's lock instead of failing at once (SQLite's default is 0);
    // the renderer raises it further (see `set_busy_timeout`).
    conn.busy_timeout(std::time::Duration::from_secs(60))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // The crawler and the renderer open the same databases; when both start at once, one
    // may migrate between the other reading the schema version and applying it. Its retry
    // reads the new version and has nothing left to do.
    let mut attempt = 0;
    loop {
        match migrations.to_latest(&mut conn) {
            Ok(()) => return Ok(conn),
            Err(e) if attempt < 3 => {
                attempt += 1;
                tracing::warn!(what, error = %e, "migration failed; retrying (another process may be migrating)");
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("migrating the {what} database {}", path.display()));
            }
        }
    }
}

impl Store {
    /// Open the crawl database with the processed database attached (both created when
    /// missing).
    pub fn open(crawl_db: &Path, processed_db: &Path) -> Result<Self> {
        drop(open_migrated(
            processed_db,
            &PROCESSED_MIGRATIONS,
            "processed",
        )?);
        let conn = open_migrated(crawl_db, &CRAWL_MIGRATIONS, "crawl")?;
        conn.execute(
            &format!("ATTACH DATABASE ?1 AS {PROCESSED_SCHEMA}"),
            [path_str(processed_db)?],
        )?;
        Ok(Self::new(conn))
    }

    /// Only the crawl database, for commands that need nothing derived (seeds, blobs).
    /// Methods that touch processed tables fail.
    pub fn open_crawl(crawl_db: &Path) -> Result<Self> {
        Ok(Self::new(open_migrated(
            crawl_db,
            &CRAWL_MIGRATIONS,
            "crawl",
        )?))
    }

    fn new(conn: Connection) -> Self {
        Self {
            conn,
            #[cfg(test)]
            _dir: None,
        }
    }

    /// Start a transaction around many writes (the per-call ones become savepoints in it),
    /// so a batch of contracts costs one commit. Ended by [`Store::commit_batch`]; dropping
    /// the store first rolls it back.
    pub fn begin_batch(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN")?;
        Ok(())
    }

    pub fn commit_batch(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    /// `synchronous = NORMAL` on the processed database: in WAL mode a crash can lose the
    /// last commits but not corrupt it. Only for rebuilding processed data, which is
    /// derived and re-done when lost.
    pub fn relax_processed_sync(&self) -> Result<()> {
        self.conn
            .execute_batch(&format!("PRAGMA {PROCESSED_SCHEMA}.synchronous = NORMAL"))?;
        Ok(())
    }

    /// Both databases in a temporary directory, removed when the store is dropped.
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let mut s = Self::open(
            &dir.path().join("crawl.sqlite"),
            &dir.path().join("processed.sqlite"),
        )?;
        s._dir = Some(dir);
        Ok(s)
    }

    /// Copy the original data of a single-database data dir (`clover.sqlite`, schema
    /// version 3) into a new crawl database: contracts (frontier, schedule, status, blob
    /// references), doc ids, the blocklist, pointer floors and cached code searches, plus
    /// the Freebird authors, River room owners and FreeNames zone personas the old crawl
    /// learnt (contract parameters were not kept then). Derived data is not copied:
    /// `reprocess` rebuilds it.
    pub fn migrate_layout(old_db: &Path, crawl_db: &Path) -> Result<Migrated> {
        if !old_db.is_file() {
            bail!("{} does not exist", old_db.display());
        }
        if crawl_db.exists() {
            bail!("{} already exists; nothing migrated", crawl_db.display());
        }
        let old =
            Connection::open(old_db).with_context(|| format!("opening {}", old_db.display()))?;
        let version: i64 = old.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != OLD_LAYOUT_VERSION {
            bail!(
                "{} has schema version {version}, expected {OLD_LAYOUT_VERSION} \
                 (the last single-database layout)",
                old_db.display()
            );
        }
        drop(old);
        let mut s = Self::open_crawl(crawl_db)?;
        s.conn
            .execute("ATTACH DATABASE ?1 AS old", [path_str(old_db)?])?;
        let tx = s.conn.transaction()?;
        let contracts = tx.execute(
            "INSERT INTO contracts (id, code_hash, fetched_at, next_fetch, depth, found_via,
                status, seed, failures, state_blob, code_blob, params)
             SELECT id, code_hash, fetched_at, next_fetch, depth, found_via,
                status, seed, failures, state_blob, code_blob, NULL
             FROM old.contracts",
            [],
        )?;
        let doc_ids = tx.execute(
            "INSERT INTO doc_ids (doc_id, contract_id, item_key)
             SELECT doc_id, contract_id, item_key FROM old.docs",
            [],
        )?;
        // Ids of docs deleted before the migration stay unused.
        tx.execute_batch(
            "INSERT INTO sqlite_sequence (name, seq)
             SELECT 'doc_ids', 0 WHERE NOT EXISTS
                (SELECT 1 FROM sqlite_sequence WHERE name = 'doc_ids');
             UPDATE sqlite_sequence SET seq = max(seq,
                coalesce((SELECT seq FROM old.sqlite_sequence WHERE name = 'docs'), 0))
             WHERE name = 'doc_ids';
             INSERT INTO blocklist (contract_id, author, reason)
                SELECT contract_id, author, reason FROM old.blocklist;
             INSERT INTO pointer_floors SELECT pointer_id, version, code_hash
                FROM old.pointer_floors;
             INSERT INTO migrated_freebird_authors SELECT contract_id, author
                FROM old.freebird_authors;
             INSERT INTO migrated_river_rooms SELECT room_id, owner_vk FROM old.river_rooms;
             INSERT INTO migrated_freenames_zones SELECT zone_id, persona
                FROM old.freenames_zones;",
        )?;
        let code_searches = tx.execute(
            "INSERT INTO code_search SELECT contract_id, searched_at, result_json
             FROM old.code_search",
            [],
        )?;
        tx.commit()?;
        s.conn.execute("DETACH DATABASE old", [])?;
        Ok(Migrated {
            contracts,
            doc_ids,
            code_searches,
        })
    }

    /// Load what `migrate-layout` carried over from the old layout into the processed
    /// tables (rows already there win). A no-op for data crawled with this layout.
    pub fn restore_migrated(&self) -> Result<()> {
        self.conn.execute_batch(
            "INSERT OR IGNORE INTO freebird_authors SELECT * FROM migrated_freebird_authors;
             INSERT OR IGNORE INTO river_rooms SELECT * FROM migrated_river_rooms;
             INSERT OR IGNORE INTO freenames_zones SELECT * FROM migrated_freenames_zones;",
        )?;
        Ok(())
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

    /// Contracts due at `now`, best first: seeds, then linked before candidates, dropped
    /// candidates (weekly retries) last, then shallow first.
    pub fn due(&self, now: i64, limit: usize) -> Result<Vec<Due>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "{DUE_SELECT}
             WHERE (c.next_fetch IS NULL OR c.next_fetch <= ?1)
               AND c.id NOT IN (SELECT contract_id FROM blocklist WHERE contract_id IS NOT NULL)
             ORDER BY c.seed DESC, c.status IN ('candidate', 'dropped'), c.status = 'dropped',
                      c.depth, c.next_fetch NULLS FIRST
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![now, limit as i64], due_row)?;
        rows.map(|row| row?).collect()
    }

    /// The frontier entry of one contract, due or not.
    pub fn due_entry(&self, id: &str) -> Result<Option<Due>> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("{DUE_SELECT} WHERE c.id = ?1"))?;
        stmt.query_row([id], due_row).optional()?.transpose()
    }

    /// Earliest scheduled fetch among contracts that are not due yet (blocklisted ones excluded).
    pub fn next_due_at(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT min(next_fetch) FROM contracts
             WHERE id NOT IN (SELECT contract_id FROM blocklist WHERE contract_id IS NOT NULL)",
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

    /// The state hash matched the processed one: only reschedule.
    pub fn record_unchanged(&self, id: &str, now: i64, next_fetch: i64) -> Result<()> {
        self.record_ok(id, now, next_fetch)
    }

    /// Bring the next fetch forward to `fetched_at + interval` if that is sooner, e.g. when
    /// reprocessing gives a contract a kind with a shorter re-crawl interval. Contracts never
    /// fetched, or backing off after a failure, are left alone.
    pub fn tighten_schedule(&self, id: &str, interval: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE contracts SET next_fetch = min(next_fetch, fetched_at + ?2)
             WHERE id = ?1 AND status = 'ok' AND fetched_at IS NOT NULL AND next_fetch IS NOT NULL",
            params![id, interval],
        )?;
        Ok(())
    }

    /// A successful fetch (its blobs are already recorded): reschedule, reset back-off.
    pub fn record_ok(&self, id: &str, now: i64, next_fetch: i64) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE contracts SET fetched_at = ?2, next_fetch = ?3, status = 'ok', failures = 0
             WHERE id = ?1",
            params![id, now, next_fetch],
        )?;
        if n != 1 {
            bail!("{id} is not in the frontier");
        }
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

    /// A candidate the node could not find: kept, and retried at `retry_at` (user decision:
    /// dropped candidates stay in the database indefinitely and are retried weekly).
    /// `false` when it is no longer a candidate (promoted while it was being fetched).
    pub fn drop_candidate(&self, id: &str, retry_at: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE contracts SET status = 'dropped', next_fetch = ?2
             WHERE id = ?1 AND status IN ('candidate', 'dropped')",
            params![id, retry_at],
        )?;
        Ok(n == 1)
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
            "SELECT doc_id, item_key, kind, hash, nsfw, preview, media FROM docs
             WHERE contract_id = ?1 ORDER BY doc_id",
        )?;
        let rows = stmt.query_map([contract_id], |r| {
            Ok(DocRow {
                doc_id: r.get::<_, i64>(0)? as u64,
                item_key: r.get(1)?,
                kind: r.get(2)?,
                hash: r.get(3)?,
                nsfw: r.get(4)?,
                preview: r.get(5)?,
                media: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Stable doc id for each item key, from the registry in the crawl database: an id is
    /// allocated the first time a `(contract, item key)` is seen and kept from then on, also
    /// across reprocessing.
    pub fn assign_doc_ids(&mut self, contract_id: &str, item_keys: &[String]) -> Result<Vec<u64>> {
        let tx = self.write_tx()?;
        let ids = {
            // Look up before inserting: an upsert would advance the AUTOINCREMENT counter
            // even when it hits an existing row, leaving holes in the id space.
            let mut find = tx.prepare_cached(
                "SELECT doc_id FROM doc_ids WHERE contract_id = ?1 AND item_key = ?2",
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO doc_ids (contract_id, item_key) VALUES (?1, ?2) RETURNING doc_id",
            )?;
            let mut ids = Vec::with_capacity(item_keys.len());
            for item_key in item_keys {
                let id: i64 = match find
                    .query_row(params![contract_id, item_key], |r| r.get(0))
                    .optional()?
                {
                    Some(id) => id,
                    None => insert.query_row(params![contract_id, item_key], |r| r.get(0))?,
                };
                ids.push(id as u64);
            }
            ids
        };
        tx.commit()?;
        Ok(ids)
    }

    /// Store what was derived from a contract's state, replacing what it gave before: its
    /// kind and state hash, doc hashes (docs not listed are deleted), outgoing edges, and
    /// the aliases, code links and app code it gives. Then contracts already processed as
    /// `unknown` whose code now belongs to this app are marked for re-processing and made
    /// due at `now`; returns how many.
    pub fn record_processed(&mut self, f: &ProcessedOutcome) -> Result<usize> {
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT INTO processed
                (contract_id, kind, state_hash, title, classify_version, extractor_version,
                 render_blob)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (contract_id) DO UPDATE SET
                kind = excluded.kind, state_hash = excluded.state_hash, title = excluded.title,
                classify_version = excluded.classify_version,
                extractor_version = excluded.extractor_version,
                render_blob = excluded.render_blob",
            params![
                f.id,
                f.kind,
                f.state_hash,
                f.title,
                f.versions.0,
                f.versions.1,
                f.render_blob
            ],
        )?;

        tx.execute(
            "CREATE TEMP TABLE IF NOT EXISTS current_docs (doc_id INTEGER PRIMARY KEY)",
            [],
        )?;
        tx.execute("DELETE FROM current_docs", [])?;
        {
            let mut keep = tx.prepare_cached("INSERT INTO current_docs VALUES (?1)")?;
            let mut upsert = tx.prepare_cached(
                "INSERT INTO docs (doc_id, contract_id, item_key, kind, hash, nsfw, preview, media)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (doc_id) DO UPDATE
                 SET kind = excluded.kind, hash = excluded.hash, nsfw = excluded.nsfw,
                     preview = excluded.preview, media = excluded.media",
            )?;
            for d in f.docs {
                keep.execute([d.doc_id as i64])?;
                upsert.execute(params![
                    d.doc_id as i64,
                    f.id,
                    d.item_key,
                    d.kind,
                    d.hash,
                    d.nsfw,
                    d.preview,
                    d.media
                ])?;
            }
        }
        tx.execute(
            "DELETE FROM docs WHERE contract_id = ?1
             AND doc_id NOT IN (SELECT doc_id FROM current_docs)",
            [f.id],
        )?;

        tx.execute("DELETE FROM edges WHERE src_contract = ?1", [f.id])?;
        {
            let mut edge = tx.prepare_cached("INSERT OR IGNORE INTO edges VALUES (?1, ?2)")?;
            for d in f.links.iter().filter(|d| d.id != f.id) {
                edge.execute(params![f.id, d.id])?;
            }
        }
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
        tx.execute("DELETE FROM author_names WHERE contract_id = ?1", [f.id])?;
        {
            let mut ins =
                tx.prepare_cached("INSERT OR REPLACE INTO author_names VALUES (?1, ?2, ?3)")?;
            for n in f.names {
                ins.execute(params![f.id, n.author, n.name])?;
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
        tx.execute("DELETE FROM media WHERE contract_id = ?1", [f.id])?;
        if let Some(m) = f.media {
            tx.execute(
                "INSERT INTO media VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![f.id, m.mime, m.width, m.height, m.blurhash, m.file],
            )?;
        }
        tx.execute("DELETE FROM app_reads WHERE site_id = ?1", [f.id])?;
        {
            let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO app_reads VALUES (?1, ?2)")?;
            for id in f.app_reads.iter().filter(|r| *r != f.id) {
                ins.execute(params![id, f.id])?;
            }
        }
        let reclassify: Vec<String> = {
            let mut stmt = tx.prepare_cached(
                "SELECT p.contract_id FROM processed p JOIN contracts c ON c.id = p.contract_id
                 WHERE p.kind = 'unknown'
                   AND (c.code_hash IN (SELECT code_hash FROM app_code WHERE site_id = ?1)
                        OR p.contract_id IN (SELECT contract_id FROM app_reads WHERE site_id = ?1))",
            )?;
            stmt.query_map([f.id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        tx.commit()?;
        self.redo(&reclassify, f.now)?;
        Ok(reclassify.len())
    }

    /// Forget the processed state hash of these contracts, so their next fetch re-processes
    /// them even when unchanged, and make them due at `now`.
    fn redo(&mut self, ids: &[String], now: i64) -> Result<()> {
        let tx = self.write_tx()?;
        {
            let mut forget =
                tx.prepare_cached("UPDATE processed SET state_hash = NULL WHERE contract_id = ?1")?;
            let mut due =
                tx.prepare_cached("UPDATE contracts SET next_fetch = ?2 WHERE id = ?1")?;
            for id in ids {
                forget.execute([id])?;
                due.execute(params![id, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Point a contract at its latest raw blobs (before extraction, so the bytes are kept
    /// even when extraction fails). `code` is `(code_hash, code_blob, params)` when the code
    /// was fetched. Returns the blobs that nothing references any more; the caller deletes
    /// them.
    pub fn record_blobs(
        &mut self,
        id: &str,
        state_blob: &str,
        code: Option<(&str, &str, &[u8])>,
    ) -> Result<Vec<String>> {
        let tx = self.write_tx()?;
        let (old_state, old_code): (Option<String>, Option<String>) = tx.query_row(
            "SELECT state_blob, code_blob FROM contracts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "UPDATE contracts SET state_blob = ?2 WHERE id = ?1",
            params![id, state_blob],
        )?;
        if let Some((code_hash, code_blob, params)) = code {
            tx.execute(
                "UPDATE contracts SET code_hash = ?2, code_blob = ?3, params = ?4 WHERE id = ?1",
                params![id, code_hash, code_blob, params],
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

    /// Websites due for a render (DESIGN.md §13), at most `limit`: never rendered first,
    /// then those whose state changed since their last good render, then the longest due.
    pub fn due_renders(&self, now: i64, limit: usize) -> Result<Vec<RenderDue>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT c.id, c.state_blob, coalesce(r.failures, 0) FROM processed p
             JOIN contracts c ON c.id = p.contract_id
             LEFT JOIN renders r ON r.contract_id = c.id
             WHERE p.kind = 'website' AND c.state_blob IS NOT NULL
               AND (r.contract_id IS NULL OR r.next_render <= ?1
                    OR (r.failures = 0 AND r.state_blob IS NOT c.state_blob))
             ORDER BY r.contract_id IS NOT NULL, r.state_blob IS c.state_blob, r.next_render, c.id
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit as i64], |r| {
            Ok(RenderDue {
                id: r.get(0)?,
                state_blob: r.get(1)?,
                failures: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record a good render of `id` (blob `blob`, of the site's state `state_blob`), due
    /// again at `next`. Returns the previous render blob when nothing references it any
    /// more; the caller deletes it.
    pub fn record_render(
        &mut self,
        id: &str,
        blob: &str,
        state_blob: &str,
        now: i64,
        next: i64,
    ) -> Result<Option<String>> {
        let tx = self.write_tx()?;
        let old: Option<String> = tx
            .query_row(
                "SELECT blob FROM renders WHERE contract_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        tx.execute(
            "INSERT INTO renders (contract_id, blob, state_blob, rendered_at, next_render, failures)
             VALUES (?1, ?2, ?3, ?4, ?5, 0)
             ON CONFLICT (contract_id) DO UPDATE SET blob = excluded.blob,
                state_blob = excluded.state_blob, rendered_at = excluded.rendered_at,
                next_render = excluded.next_render, failures = 0",
            params![id, blob, state_blob, now, next],
        )?;
        let orphan = match old.filter(|o| o != blob) {
            Some(o) if tx.query_row(BLOB_REFS, [&o], |r| r.get::<_, i64>(0))? == 0 => Some(o),
            _ => None,
        };
        tx.commit()?;
        Ok(orphan)
    }

    /// Record a failed render of `id` (the last good one is kept), retried at `retry`.
    pub fn record_render_failure(&mut self, id: &str, retry: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO renders (contract_id, next_render, failures) VALUES (?1, ?2, 1)
             ON CONFLICT (contract_id) DO UPDATE SET
                next_render = excluded.next_render, failures = failures + 1",
            params![id, retry],
        )?;
        Ok(())
    }

    /// The latest good render blob of `id`.
    /// The blob of the contract's latest state.
    pub fn state_blob_of(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT state_blob FROM contracts WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn author_blocked(&self, author: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM blocklist WHERE author = ?1",
                [author],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The stored LLM answer for docs with content hash `hash`.
    pub fn llm_result(&self, hash: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT result FROM llm WHERE hash = ?1 AND result IS NOT NULL",
                [hash],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Up to `limit` content hashes due for an LLM judgment at `now`, each with one doc
    /// having it and that doc's contract: never judged first, then (with `stale`) ones
    /// judged by a version older than `version` whose contract was fetched again since
    /// (until then the old answer serves), then failed ones whose back-off is over.
    /// Within each, every contract's first [`LLM_FIRST_PER_CONTRACT`] go first, so one huge
    /// site can't take the budget, and then higher PageRank ([`Self::set_llm_ranks`]).
    /// Docs of blocked contracts are left out.
    pub fn llm_due(
        &self,
        now: i64,
        version: u32,
        stale: bool,
        limit: usize,
    ) -> Result<Vec<(String, u64, String)>> {
        self.conn.execute_batch(LLM_RANK_TABLE)?;
        let mut stmt = self.conn.prepare_cached(
            "WITH due AS (
               SELECT d.hash, MIN(d.doc_id) AS doc_id, MIN(d.contract_id) AS contract_id,
                      MAX(l.hash IS NOT NULL) AS seen, MAX(l.result IS NULL) AS failed
               FROM docs d
               LEFT JOIN llm l ON l.hash = d.hash
               WHERE d.contract_id NOT IN
                     (SELECT contract_id FROM blocklist WHERE contract_id IS NOT NULL)
                 AND (l.hash IS NULL
                      OR (l.next_try <= ?1
                          AND (l.result IS NULL
                               OR (?3 AND l.version < ?2
                                   AND (SELECT fetched_at FROM contracts c
                                        WHERE c.id = d.contract_id) > l.judged_at))))
               GROUP BY d.hash),
             ranked AS (
               SELECT due.*, COALESCE(r.rank, 0) AS rank,
                      ROW_NUMBER() OVER (PARTITION BY seen, failed, due.contract_id
                                         ORDER BY doc_id) AS nth
               FROM due LEFT JOIN temp.llm_rank r ON r.contract_id = due.contract_id)
             SELECT hash, doc_id, contract_id FROM ranked
             ORDER BY seen, failed, nth > ?5, rank DESC, nth, doc_id
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![now, version, stale, limit as i64, LLM_FIRST_PER_CONTRACT],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, String>(2)?,
                ))
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Rank contracts for [`Self::llm_due`] by PageRank over the processed link graph
    /// (connection-local, recomputed by the caller now and then).
    pub fn set_llm_ranks(&mut self) -> Result<usize> {
        let contracts: Vec<String> = self
            .conn
            .prepare("SELECT contract_id FROM processed")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let edges: Vec<(String, String)> = self
            .conn
            .prepare("SELECT src_contract, dst_contract FROM edges")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let ranks = crate::build::pagerank::pagerank(
            contracts.iter().map(String::as_str),
            edges.iter().map(|(s, d)| (s.as_str(), d.as_str())),
        );
        self.conn.execute_batch(LLM_RANK_TABLE)?;
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM temp.llm_rank", [])?;
        {
            let mut ins = tx.prepare("INSERT INTO temp.llm_rank VALUES (?1, ?2)")?;
            for (c, r) in &ranks {
                ins.execute(params![c, f64::from(*r)])?;
            }
        }
        tx.commit()?;
        Ok(ranks.len())
    }

    /// Record `usd` spent on LLM requests at `at`; forgets spending older than a day.
    pub fn record_llm_spend(&self, at: i64, usd: f64) -> Result<()> {
        if usd > 0.0 {
            self.conn.execute(
                "INSERT INTO llm_spend (at, usd) VALUES (?1, ?2)",
                params![at, usd],
            )?;
        }
        self.conn
            .execute("DELETE FROM llm_spend WHERE at < ?1", [at - 86_400])?;
        Ok(())
    }

    /// USD spent on LLM requests since `since`.
    pub fn llm_spent_since(&self, since: i64) -> Result<f64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(usd), 0) FROM llm_spend WHERE at >= ?1",
            [since],
            |r| r.get(0),
        )?)
    }

    /// When the spending in the `window` seconds before then drops below `limit` USD, as
    /// spending at `now` stands (`now` if it already is below).
    pub fn llm_spend_below_at(&self, now: i64, window: i64, limit: f64) -> Result<i64> {
        let mut spent = self.llm_spent_since(now - window)?;
        if spent < limit {
            return Ok(now);
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT at, usd FROM llm_spend WHERE at >= ?1 ORDER BY at")?;
        let mut rows = stmt.query([now - window])?;
        while let Some(r) = rows.next()? {
            let (at, usd): (i64, f64) = (r.get(0)?, r.get(1)?);
            spent -= usd;
            if spent < limit {
                return Ok(at + window);
            }
        }
        Ok(now + window)
    }

    /// Doc ids with content hash `hash`.
    pub fn docs_with_hash(&self, hash: &str) -> Result<Vec<u64>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT doc_id FROM docs WHERE hash = ?1")?;
        let rows = stmt.query_map([hash], |r| r.get::<_, i64>(0))?;
        Ok(rows
            .map(|r| r.map(|id| id as u64))
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Store the model's answer for `hash`.
    pub fn record_llm(&self, hash: &str, version: u32, now: i64, result: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO llm (hash, version, judged_at, result) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (hash) DO UPDATE SET version = excluded.version,
                judged_at = excluded.judged_at, result = excluded.result,
                failures = 0, next_try = 0",
            params![hash, version, now, result],
        )?;
        Ok(())
    }

    /// A failed judgment of `hash`: retried at the back-off `backoff(failures so far)`
    /// gives; a stored answer stays. Returns the failure count.
    pub fn record_llm_failure(
        &self,
        hash: &str,
        version: u32,
        now: i64,
        backoff: impl Fn(u32) -> i64,
    ) -> Result<u32> {
        let failures: u32 = self
            .conn
            .query_row("SELECT failures FROM llm WHERE hash = ?1", [hash], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0);
        self.conn.execute(
            "INSERT INTO llm (hash, version, failures, next_try) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (hash) DO UPDATE SET failures = excluded.failures,
                next_try = excluded.next_try",
            params![hash, version, failures + 1, now + backoff(failures)],
        )?;
        Ok(failures + 1)
    }

    pub fn render_blob_of(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT blob FROM renders WHERE contract_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Websites whose latest good render is not the one their docs were extracted with.
    pub fn rendered_since_processed(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.contract_id FROM processed p
             JOIN renders r ON r.contract_id = p.contract_id
             WHERE p.kind = 'website' AND r.blob IS NOT NULL AND r.blob IS NOT p.render_blob
             ORDER BY p.contract_id",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How long a writer waits for the other process's lock (the render service shares
    /// `crawl.sqlite` with the crawler, whose batches can hold it for a while).
    /// A write transaction holding the write lock from its start. A deferred one that
    /// reads and then writes fails with "database is locked" when another process (crawler,
    /// renderer) committed in between: SQLite skips the busy handler then.
    /// Inside a caller's transaction it is a savepoint (the outer one holds the lock).
    fn write_tx(&mut self) -> Result<WriteTx<'_>> {
        Ok(if self.conn.is_autocommit() {
            WriteTx::Top(
                self.conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?,
            )
        } else {
            WriteTx::Nested(self.conn.savepoint()?)
        })
    }

    pub fn set_busy_timeout(&self, timeout: std::time::Duration) -> Result<()> {
        self.conn.busy_timeout(timeout)?;
        Ok(())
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

    /// The instance parameters stored from the GET that returned the code.
    pub fn params_of(&self, id: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT params FROM contracts WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten())
    }

    /// The stored original data of one contract, if it has a state.
    pub fn stored(&self, id: &str) -> Result<Option<Stored>> {
        Ok(self.stored_where("WHERE id = ?1", [id])?.into_iter().next())
    }

    /// Every contract with a stored state, by id.
    pub fn all_stored(&self) -> Result<Vec<Stored>> {
        self.stored_where("", [])
    }

    fn stored_where<P: rusqlite::Params>(&self, filter: &str, p: P) -> Result<Vec<Stored>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, code_hash, state_blob, params,
                    (SELECT blob FROM renders WHERE contract_id = id) FROM contracts
             {} {} state_blob IS NOT NULL ORDER BY id",
            filter,
            if filter.is_empty() { "WHERE" } else { "AND" }
        ))?;
        let rows = stmt.query_map(p, |r| {
            Ok(Stored {
                id: r.get(0)?,
                code_hash: r.get(1)?,
                state_blob: r.get(2)?,
                params: r.get(3)?,
                render_blob: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Enqueue contracts one level below `src` (or revive them). Edges are recorded
    /// separately, with the processed data; ids found in a contract's code (shared by every
    /// instance) or derived from it (River rooms under a new room code hash) get none.
    pub fn enqueue_unlinked(
        &mut self,
        src: &str,
        found: &[Discovered],
        revive: Revive,
    ) -> Result<Enqueued> {
        let mut done = Enqueued::default();
        if found.is_empty() {
            return Ok(done);
        }
        let tx = self.write_tx()?;
        let depth: u32 = tx.query_row("SELECT depth FROM contracts WHERE id = ?1", [src], |r| {
            r.get(0)
        })?;
        {
            let mut enqueue = tx.prepare_cached(match revive {
                Revive::OnLinks => ENQUEUE,
                Revive::Always => ENQUEUE_REDISCOVERED,
            })?;
            let mut status_of = tx.prepare_cached("SELECT status FROM contracts WHERE id = ?1")?;
            for d in found.iter().filter(|d| d.id != src) {
                let before: Option<String> =
                    status_of.query_row([&d.id], |r| r.get(0)).optional()?;
                let status = if d.candidate {
                    Status::Candidate
                } else {
                    Status::Pending
                };
                enqueue.execute(params![d.id, depth + 1, src, status.as_str()])?;
                match before.as_deref() {
                    None => done.added += 1,
                    Some("dropped") if revive == Revive::Always || !d.candidate => {
                        done.revived += 1
                    }
                    Some(_) => {}
                }
            }
        }
        tx.commit()?;
        Ok(done)
    }

    /// Every stored code blob, with the first contract (by id) that has it.
    pub fn code_blobs(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT code_blob, min(id) FROM contracts WHERE code_blob IS NOT NULL
             GROUP BY code_blob ORDER BY code_blob",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
        site.map(|s| self.app_of_site(s)).transpose()
    }

    /// The app of contract `id` with code `code_hash`: by code ([`Store::app_for_code`]),
    /// else the one site whose app read it while rendered (none when several did).
    pub fn app_for(&self, id: &str, code_hash: &str) -> Result<Option<App>> {
        if let Some(app) = self.app_for_code(code_hash)? {
            return Ok(Some(app));
        }
        let sites: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT site_id FROM app_reads WHERE contract_id = ?1 LIMIT 2")?;
            stmt.query_map([id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        match <[String; 1]>::try_from(sites) {
            Ok([site]) => self.app_of_site(site).map(Some),
            Err(_) => Ok(None),
        }
    }

    /// The app shipped by site `site_id`, labelled as [`Store::app_for_code`] describes.
    fn app_of_site(&self, site_id: String) -> Result<App> {
        let alias: Option<String> = self
            .conn
            .query_row(
                "SELECT name FROM aliases WHERE target = ?1 ORDER BY length(name), name LIMIT 1",
                [&site_id],
                |r| r.get(0),
            )
            .optional()?;
        let title: Option<String> = self
            .conn
            .query_row(
                "SELECT title FROM processed WHERE contract_id = ?1",
                [&site_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let label = alias
            .or(title.filter(|t| !t.trim().is_empty()))
            .unwrap_or_else(|| site_id.chars().take(8).collect());
        Ok(App { site_id, label })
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

    /// Make every processed contract of `kind` re-process on a fetch due now.
    pub fn redo_kind(&mut self, kind: &str, now: i64) -> Result<usize> {
        let ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT contract_id FROM processed WHERE kind = ?1")?;
            stmt.query_map([kind], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        self.redo(&ids, now)?;
        Ok(ids.len())
    }

    /// `(id, kind, classify version, extractor version)` of every processed contract with a
    /// stored state, by id.
    pub fn processed_versions(&self) -> Result<Vec<(String, String, u32, u32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.contract_id, p.kind, p.classify_version, p.extractor_version
             FROM processed p JOIN contracts c ON c.id = p.contract_id
             WHERE c.state_blob IS NOT NULL ORDER BY p.contract_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
        let tx = self.write_tx()?;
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
        let tx = self.write_tx()?;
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
        let tx = self.write_tx()?;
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
            "SELECT c.id FROM contracts c
                JOIN processed p ON p.contract_id = c.id
                LEFT JOIN code_search s ON s.contract_id = c.id
             WHERE p.kind = 'website' AND c.status = 'ok'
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

    /// Every row of every processed table, as text, sorted per table.
    #[cfg(test)]
    pub fn snapshot_processed(&self) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
        let tables: Vec<String> = {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT name FROM {PROCESSED_SCHEMA}.sqlite_master WHERE type = 'table'"
            ))?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut out = std::collections::BTreeMap::new();
        for t in tables {
            let mut stmt = self
                .conn
                .prepare(&format!("SELECT * FROM {PROCESSED_SCHEMA}.{t}"))?;
            let n = stmt.column_count();
            let mut rows: Vec<String> = stmt
                .query_map([], |r| {
                    (0..n)
                        .map(|i| Ok(format!("{:?}", r.get_ref(i)?)))
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map(|v| v.join(" | "))
                })?
                .collect::<rusqlite::Result<_>>()?;
            rows.sort();
            out.insert(t, rows);
        }
        Ok(out)
    }

    /// The kind a contract was last processed as.
    pub fn kind(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT kind FROM processed WHERE contract_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The doc id registry, `(doc id, contract, item key)` by doc id.
    #[cfg(test)]
    pub fn doc_id_registry(&self) -> Result<Vec<(i64, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT doc_id, contract_id, item_key FROM doc_ids ORDER BY doc_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Attribute a code hash to a site's app, without what `record_processed` does with it.
    #[cfg(test)]
    pub fn add_app_code(&self, code_hash: &str, site_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_code VALUES (?1, ?2, 'test.wasm', 'high')",
            [code_hash, site_id],
        )?;
        Ok(())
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

    /// Store a report as received; `false` if it was stored before (same id).
    pub fn insert_report(&self, r: &ReportRow) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO reports (id, received_at, kind, target_contract, target_item,
                url, note, reporter, verified, status, decided_at, decided_by, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                r.id,
                r.received_at,
                r.kind,
                r.target_contract,
                r.target_item,
                r.url,
                r.note,
                r.reporter,
                r.verified,
                r.status,
                r.decided_at,
                r.decided_by,
                r.reason
            ],
        )? == 1)
    }

    /// Reports with `status` (all without), verified ones first, then oldest first.
    pub fn reports(&self, status: Option<&str>, limit: usize) -> Result<Vec<ReportRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, received_at, kind, target_contract, target_item, url, note, reporter,
                    verified, status, decided_at, decided_by, reason, llm
             FROM reports WHERE ?1 IS NULL OR status = ?1
             ORDER BY status = 'pending' DESC, verified DESC, received_at LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![status, limit as i64], |r| {
            Ok(ReportRow {
                id: r.get(0)?,
                received_at: r.get(1)?,
                kind: r.get(2)?,
                target_contract: r.get(3)?,
                target_item: r.get(4)?,
                url: r.get(5)?,
                note: r.get(6)?,
                reporter: r.get(7)?,
                verified: r.get(8)?,
                status: r.get(9)?,
                decided_at: r.get(10)?,
                decided_by: r.get(11)?,
                reason: r.get(12)?,
                llm: r.get(13)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Reports `reporter` filed since `since` (any status).
    pub fn reports_by(&self, reporter: &str, since: i64) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM reports WHERE reporter = ?1 AND received_at >= ?2",
            params![reporter, since],
            |r| r.get(0),
        )?)
    }

    /// Accept or reject report `id` (`by`: `admin` or `llm`) and make its target due for
    /// re-processing at `now`, so the decision takes effect. `false` if no such report.
    pub fn decide_report(&mut self, id: &str, accept: bool, by: &str, now: i64) -> Result<bool> {
        let target: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT target_contract FROM reports WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(target) = target else {
            return Ok(false);
        };
        self.conn.execute(
            "UPDATE reports SET status = ?2, decided_at = ?3, decided_by = ?4 WHERE id = ?1",
            params![id, if accept { "accepted" } else { "rejected" }, now, by],
        )?;
        if let Some(contract) = target {
            self.redo(&[contract], now)?;
        }
        Ok(true)
    }

    /// Keep the LLM moderation answer for report `id`.
    pub fn set_report_llm(&self, id: &str, json: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE reports SET llm = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        Ok(())
    }

    /// What accepted reports do to contract `id`: per item key (`None`: the whole
    /// contract), `(blacklisted, forced_nsfw)`.
    pub fn report_state(&self, id: &str) -> Result<Vec<(Option<String>, bool, bool)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT item_key, blacklisted, forced_nsfw FROM report_state WHERE contract_id = ?1",
        )?;
        let rows = stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

/// A row of `reports` (DESIGN.md §14).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReportRow {
    pub id: String,
    pub received_at: i64,
    pub kind: Option<String>,
    pub target_contract: Option<String>,
    pub target_item: Option<String>,
    pub url: Option<String>,
    pub note: String,
    pub reporter: Option<String>,
    pub verified: bool,
    pub status: String,
    pub decided_at: Option<i64>,
    pub decided_by: Option<String>,
    pub reason: Option<String>,
    pub llm: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prod's renderer died with "database is locked" when the crawler committed while
    /// `record_render` ran: a deferred transaction that read first could not take the
    /// write lock and SQLite skipped the busy handler.
    #[test]
    fn record_render_waits_for_a_concurrent_writer() {
        let dir = tempfile::tempdir().unwrap();
        let (crawl, processed) = (
            dir.path().join("crawl.sqlite"),
            dir.path().join("processed.sqlite"),
        );
        let mut store = Store::open(&crawl, &processed).unwrap();
        store.record_render("a", "b1", "s1", 1, 2).unwrap();
        let other = Connection::open(&crawl).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            other
                .execute("UPDATE renders SET failures = 0", [])
                .unwrap();
            other.execute_batch("COMMIT").unwrap();
        });
        // Reads while the other connection holds the write lock, then commits after it.
        store.record_render("a", "b2", "s2", 3, 4).unwrap();
        writer.join().unwrap();
    }

    fn discovered(id: &str, candidate: bool) -> Discovered {
        Discovered {
            id: id.into(),
            candidate,
        }
    }

    fn processed<'a>(id: &'a str, state_hash: &'a str, docs: &'a [DocRow]) -> ProcessedOutcome<'a> {
        ProcessedOutcome {
            id,
            kind: "website",
            state_hash,
            now: 10,
            docs,
            links: &[],
            title: None,
            aliases: &[],
            code_links: &[],
            names: &[],
            app_code: &[],
            app_reads: &[],
            render_blob: None,
            versions: (1, 1),
            media: None,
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
        CRAWL_MIGRATIONS.validate().unwrap();
        PROCESSED_MIGRATIONS.validate().unwrap();
    }

    #[test]
    fn processed_rows_from_before_versions_get_version_0() {
        let dir = tempfile::tempdir().unwrap();
        let (crawl, processed) = (dir.path().join("c.sqlite"), dir.path().join("p.sqlite"));
        {
            let mut conn = Connection::open(&processed).unwrap();
            PROCESSED_MIGRATIONS.to_version(&mut conn, 1).unwrap();
            conn.execute(
                "INSERT INTO processed (contract_id, kind, state_hash) VALUES ('A', 'website', 'S')",
                [],
            )
            .unwrap();
        }
        let s = Store::open(&crawl, &processed).unwrap();
        s.add_seed("A").unwrap();
        s.conn
            .execute("UPDATE contracts SET state_blob = 'B' WHERE id = 'A'", [])
            .unwrap();
        assert_eq!(
            s.processed_versions().unwrap(),
            [("A".to_string(), "website".to_string(), 0, 0)]
        );
        let due = s.due_entry("A").unwrap().unwrap();
        assert_eq!(due.versions, Some((0, 0)));
    }

    #[test]
    fn doc_ids_are_stable_and_never_reused() {
        let mut s = Store::open_in_memory().unwrap();
        s.add_seed("A").unwrap();
        let keys = |keys: &[&str]| -> Vec<String> { keys.iter().map(|k| k.to_string()).collect() };
        let first = s.assign_doc_ids("A", &keys(&["/a", "/b"])).unwrap();
        assert_eq!(first, vec![1, 2]);
        // Again in another order, plus one new key.
        let again = s.assign_doc_ids("A", &keys(&["/c", "/b", "/a"])).unwrap();
        assert_eq!(again, vec![3, 2, 1]);

        let docs = [DocRow {
            doc_id: 1,
            item_key: "/a".into(),
            kind: "page".into(),
            hash: "h1".into(),
            nsfw: false,
            preview: None,
            media: None,
        }];
        s.record_processed(&processed("A", "S", &docs)).unwrap();
        assert_eq!(s.docs_of("A").unwrap(), docs);
        assert_eq!(s.kind("A").unwrap().as_deref(), Some("website"));
        // A new key gets a new id; a key seen before keeps its id even after its doc went.
        assert_eq!(
            s.assign_doc_ids("A", &keys(&["/d", "/b"])).unwrap(),
            vec![4, 2]
        );
    }

    #[test]
    fn llm_queue() {
        let mut s = Store::open_in_memory().unwrap();
        let row = |doc_id, hash: &str| DocRow {
            doc_id,
            item_key: format!("/{doc_id}"),
            kind: "page".into(),
            hash: hash.into(),
            nsfw: false,
            preview: None,
            media: None,
        };
        s.record_processed(&processed(
            "A",
            "S",
            &[
                row(1, "stale"),
                row(2, "new"),
                row(3, "new"),
                row(4, "failed"),
            ],
        ))
        .unwrap();
        s.record_processed(&processed("B", "S", &[row(5, "blocked")]))
            .unwrap();
        s.block_contract("B", "test").unwrap();
        s.record_llm("stale", 1, 10, "{}").unwrap();
        // An older version's answer serves until its contract is fetched again.
        s.add_seed("A").unwrap();
        s.record_ok("A", 5, 1000).unwrap();
        assert!(
            s.llm_due(50, 2, true, 10)
                .unwrap()
                .iter()
                .all(|(h, _, _)| h != "stale")
        );
        s.record_ok("A", 20, 1000).unwrap();
        let backoff = |f: u32| 100 * (i64::from(f) + 1);
        assert_eq!(s.record_llm_failure("failed", 2, 10, backoff).unwrap(), 1);
        let hashes = |now, stale| -> Vec<(String, u64)> {
            s.llm_due(now, 2, stale, 10)
                .unwrap()
                .into_iter()
                .map(|(h, d, _)| (h, d))
                .collect()
        };
        // Unjudged first (once, by its first doc); failed only after its back-off; stale
        // only when asked for.
        assert_eq!(hashes(50, true), [("new".into(), 2), ("stale".into(), 1)]);
        assert_eq!(hashes(50, false), [("new".into(), 2)]);
        assert_eq!(
            hashes(200, true),
            [("new".into(), 2), ("stale".into(), 1), ("failed".into(), 4)]
        );
        assert_eq!(s.docs_with_hash("new").unwrap(), [2, 3]);

        // A failed re-judgment keeps the answer and backs off longer.
        assert_eq!(s.record_llm_failure("stale", 2, 20, backoff).unwrap(), 1);
        assert_eq!(s.llm_result("stale").unwrap().as_deref(), Some("{}"));
        assert!(hashes(50, true).iter().all(|(h, _)| h != "stale"));
        assert_eq!(s.record_llm_failure("stale", 2, 20, backoff).unwrap(), 2);
        s.record_llm("stale", 2, 30, "{\"x\":1}").unwrap();
        assert!(hashes(1000, true).iter().all(|(h, _)| h != "stale"));
        assert_eq!(s.llm_result("failed").unwrap(), None);
    }

    #[test]
    fn llm_queue_spreads_over_contracts_by_pagerank() {
        let mut s = Store::open_in_memory().unwrap();
        let row = |doc_id: u64| DocRow {
            doc_id,
            item_key: format!("/{doc_id}"),
            kind: "page".into(),
            hash: format!("h{doc_id}"),
            nsfw: false,
            preview: None,
            media: None,
        };
        // W: a big site; S: a small one that L links to, so it ranks higher.
        s.record_processed(&processed(
            "W",
            "S1",
            &(10..16).map(row).collect::<Vec<_>>(),
        ))
        .unwrap();
        s.record_processed(&processed("S", "S2", &[row(20), row(21)]))
            .unwrap();
        let links = [discovered("S", false)];
        s.record_processed(&ProcessedOutcome {
            links: &links,
            ..processed("L", "S3", &[])
        })
        .unwrap();
        let order = |s: &Store| -> Vec<u64> {
            s.llm_due(0, 1, false, 10)
                .unwrap()
                .into_iter()
                .map(|(_, d, _)| d)
                .collect()
        };
        // Unranked: round-robin over the first 3 of each contract, then the rest.
        assert_eq!(order(&s), [10, 20, 11, 21, 12, 13, 14, 15]);
        assert_eq!(s.set_llm_ranks().unwrap(), 3);
        assert_eq!(order(&s), [20, 21, 10, 11, 12, 13, 14, 15]);
    }

    #[test]
    fn llm_spend_window() {
        let s = Store::open_in_memory().unwrap();
        s.record_llm_spend(1000, 0.2).unwrap();
        s.record_llm_spend(2000, 0.3).unwrap();
        s.record_llm_spend(3000, 0.1).unwrap();
        assert!((s.llm_spent_since(3600 + 1000 - 3600).unwrap() - 0.6).abs() < 1e-9);
        // 0.6 spent in the hour before 3500: below 0.5 once the 1000 entry leaves it.
        assert_eq!(s.llm_spend_below_at(3500, 3600, 0.5).unwrap(), 4600);
        assert_eq!(s.llm_spend_below_at(3500, 3600, 0.35).unwrap(), 5600);
        assert_eq!(s.llm_spend_below_at(3500, 3600, 1.0).unwrap(), 3500);
        // A day later the old spending is forgotten.
        s.record_llm_spend(100_000, 0.0).unwrap();
        assert_eq!(s.llm_spent_since(0).unwrap(), 0.0);
    }

    #[test]
    fn frontier_order_and_discovery() {
        let mut s = Store::open_in_memory().unwrap();
        s.add_seed("A").unwrap();
        s.enqueue_unlinked(
            "A",
            &[discovered("Z", true), discovered("B", false)],
            Revive::OnLinks,
        )
        .unwrap();
        s.record_ok("A", 0, 100).unwrap();
        let due: Vec<_> = s.due(0, 10).unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(due, vec!["B", "Z"]);
        assert_eq!(s.depth("B").unwrap(), Some(1));
        assert_eq!(s.status("Z").unwrap(), Some(Status::Candidate));

        assert!(s.drop_candidate("Z", 50).unwrap());
        assert_eq!(s.due(0, 10).unwrap().len(), 1);
        // Retried once its week is up, after everything else.
        let due: Vec<_> = s.due(60, 10).unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(due, vec!["B", "Z"]);
        assert_eq!(s.next_due_at().unwrap(), Some(50));

        // A kind with a shorter interval pulls the next fetch forward, never back.
        s.record_ok("B", 1000, 1000 + 86_400).unwrap();
        s.tighten_schedule("B", 3_600).unwrap();
        assert_eq!(next_fetch(&s, "B"), Some(4_600));
        s.tighten_schedule("B", 86_400).unwrap();
        assert_eq!(next_fetch(&s, "B"), Some(4_600));
        // A real link revives a dropped candidate.
        s.enqueue_unlinked("A", &[discovered("Z", false)], Revive::OnLinks)
            .unwrap();
        assert_eq!(s.status("Z").unwrap(), Some(Status::Pending));
        // Promoted while being fetched: no longer droppable.
        assert!(!s.drop_candidate("Z", 50).unwrap());
        assert_eq!(s.status("Z").unwrap(), Some(Status::Pending));

        s.block_contract("B", "test").unwrap();
        let due: Vec<_> = s.due(0, 10).unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(due, vec!["Z"]);
        assert_eq!(s.due(100, 10).unwrap()[0].id, "A");
    }

    #[test]
    fn only_reprocessing_revives_dropped_candidates_found_as_candidates() {
        let mut s = Store::open_in_memory().unwrap();
        s.add_seed("A").unwrap();
        s.enqueue_unlinked("A", &[discovered("Z", true)], Revive::OnLinks)
            .unwrap();
        assert!(s.drop_candidate("Z", 50).unwrap());
        let z = [discovered("Z", true)];
        let done = s.enqueue_unlinked("A", &z, Revive::OnLinks).unwrap();
        assert_eq!(done, Enqueued::default());
        assert_eq!(s.status("Z").unwrap(), Some(Status::Dropped));
        assert!(s.due(0, 10).unwrap().iter().all(|d| d.id != "Z"));
        let done = s.enqueue_unlinked("A", &z, Revive::Always).unwrap();
        assert_eq!(
            done,
            Enqueued {
                added: 0,
                revived: 1
            }
        );
        assert_eq!(s.status("Z").unwrap(), Some(Status::Candidate));
        assert!(s.due(0, 10).unwrap().iter().any(|d| d.id == "Z"));
        let done = s
            .enqueue_unlinked("A", &[discovered("N", true)], Revive::Always)
            .unwrap();
        assert_eq!(
            done,
            Enqueued {
                added: 1,
                revived: 0
            }
        );
    }

    fn next_fetch(s: &Store, id: &str) -> Option<i64> {
        s.conn
            .query_row(
                "SELECT next_fetch FROM contracts WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn edges_are_replaced_per_processing() {
        let mut s = Store::open_in_memory().unwrap();
        let links = [
            discovered("Z", true),
            discovered("B", false),
            discovered("A", false),
        ];
        s.record_processed(&ProcessedOutcome {
            links: &links,
            ..processed("A", "S", &[])
        })
        .unwrap();
        assert_eq!(s.edges_from("A").unwrap(), vec!["B", "Z"]);
        s.record_processed(&ProcessedOutcome {
            links: &links[..1],
            ..processed("A", "S2", &[])
        })
        .unwrap();
        assert_eq!(s.edges_from("A").unwrap(), vec!["Z"]);
    }

    /// The last single-database schema (version 3), as `migrate-layout` finds it.
    const OLD_SCHEMA: &str = "
        CREATE TABLE contracts (id TEXT PRIMARY KEY NOT NULL, code_hash TEXT, kind TEXT,
            state_hash TEXT, fetched_at INTEGER, next_fetch INTEGER, depth INTEGER NOT NULL,
            found_via TEXT, status TEXT NOT NULL, seed INTEGER NOT NULL DEFAULT 0,
            failures INTEGER NOT NULL DEFAULT 0, state_blob TEXT, code_blob TEXT, title TEXT);
        CREATE TABLE docs (doc_id INTEGER PRIMARY KEY AUTOINCREMENT, contract_id TEXT NOT NULL,
            item_key TEXT NOT NULL, kind TEXT NOT NULL, hash TEXT NOT NULL,
            UNIQUE (contract_id, item_key));
        CREATE TABLE blocklist (contract_id TEXT, author TEXT, reason TEXT NOT NULL);
        CREATE TABLE freebird_authors (contract_id TEXT PRIMARY KEY NOT NULL, author TEXT NOT NULL);
        CREATE TABLE river_rooms (room_id TEXT PRIMARY KEY NOT NULL, owner_vk TEXT NOT NULL);
        CREATE TABLE freenames_zones (zone_id TEXT PRIMARY KEY NOT NULL, persona TEXT NOT NULL);
        CREATE TABLE pointer_floors (pointer_id TEXT PRIMARY KEY NOT NULL,
            version INTEGER NOT NULL, code_hash TEXT NOT NULL);
        CREATE TABLE code_search (contract_id TEXT PRIMARY KEY NOT NULL,
            searched_at INTEGER NOT NULL, result_json TEXT NOT NULL);
        PRAGMA user_version = 3;";

    #[test]
    fn migrate_layout_keeps_the_original_data() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("clover.sqlite");
        let conn = Connection::open(&old).unwrap();
        conn.execute_batch(OLD_SCHEMA).unwrap();
        let floor_hash = "ab".repeat(32);
        conn.execute_batch(&format!(
            "INSERT INTO contracts VALUES ('A', 'C', 'website', 'S', 5, 9, 0, NULL, 'ok', 1, 0,
                'sb', 'cb', 'Title');
             INSERT INTO docs (contract_id, item_key, kind, hash) VALUES ('A', '/a', 'page', 'h');
             INSERT INTO docs (contract_id, item_key, kind, hash) VALUES ('A', '/b', 'page', 'h');
             DELETE FROM docs WHERE item_key = '/b';
             INSERT INTO blocklist VALUES (NULL, 'spammer', 'spam');
             INSERT INTO freebird_authors VALUES ('F', 'aa');
             INSERT INTO pointer_floors VALUES ('P', 2, '{floor_hash}');
             INSERT INTO code_search VALUES ('A', 7, '{{}}');"
        ))
        .unwrap();
        drop(conn);
        let crawl = dir.path().join("crawl").join("crawl.sqlite");
        let m = Store::migrate_layout(&old, &crawl).unwrap();
        assert_eq!(
            m,
            Migrated {
                contracts: 1,
                doc_ids: 1,
                code_searches: 1
            }
        );
        assert!(Store::migrate_layout(&old, &crawl).is_err(), "never twice");

        let mut s = Store::open(&crawl, &dir.path().join("processed.sqlite")).unwrap();
        assert_eq!(s.status("A").unwrap(), Some(Status::Ok));
        assert_eq!(
            s.blobs_of("A").unwrap(),
            Some((Some("sb".into()), Some("cb".into())))
        );
        assert_eq!(s.pointer_floor("P").unwrap().unwrap().0, 2);
        assert_eq!(
            s.code_search_results().unwrap(),
            [("A".into(), "{}".into())]
        );
        // Kept ids stay; deleted ids are not reused.
        let ids = s.assign_doc_ids("A", &["/a".into(), "/b".into()]).unwrap();
        assert_eq!(ids, vec![1, 3]);
        // Nothing derived until processed again, except what the old crawl learnt.
        assert_eq!(s.kind("A").unwrap(), None);
        assert_eq!(s.freebird_author("F").unwrap(), None);
        s.restore_migrated().unwrap();
        assert_eq!(s.freebird_author("F").unwrap().as_deref(), Some("aa"));
    }
}
