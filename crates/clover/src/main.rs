use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use std::io::Write;

use anyhow::bail;
use clap::{Args, Parser, Subcommand};
use clover_crawl::blobs::Blobs;
use clover_crawl::crawl::{self, Options};
use clover_crawl::node::{self, Node};
use clover_crawl::reprocess;
use clover_crawl::seeds;
use clover_crawl::store::Store;
use clover_crawl::text_index::TextIndex;
use tracing_subscriber::EnvFilter;

/// Full-text search engine for Freenet.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Data directory, holding crawl/, processed/, build/ and build.sqlite.
    #[arg(long, global = true, default_value = "data")]
    data_dir: PathBuf,
    /// Original crawl data: crawl.sqlite and blobs/ [default: <data-dir>/crawl]
    #[arg(long, global = true)]
    crawl_dir: Option<PathBuf>,
    /// Derived data, rebuilt by `reprocess`: processed.sqlite and index/
    /// [default: <data-dir>/processed]
    #[arg(long, global = true)]
    processed_dir: Option<PathBuf>,
    /// Build output (shards and report) [default: <data-dir>/build]
    #[arg(long, global = true)]
    build_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn crawl_dir(&self) -> PathBuf {
        self.crawl_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("crawl"))
    }
    fn processed_dir(&self) -> PathBuf {
        self.processed_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("processed"))
    }
    fn build_dir(&self) -> PathBuf {
        self.build_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("build"))
    }
    fn crawl_db(&self) -> PathBuf {
        self.crawl_dir().join("crawl.sqlite")
    }
    fn processed_db(&self) -> PathBuf {
        self.processed_dir().join("processed.sqlite")
    }
    fn index_dir(&self) -> PathBuf {
        self.processed_dir().join("index")
    }
    fn blobs_dir(&self) -> PathBuf {
        self.crawl_dir().join("blobs")
    }
    /// The single-database layout's files (`migrate-layout`).
    fn old_db(&self) -> PathBuf {
        self.data_dir.join("clover.sqlite")
    }
    fn old_blobs_dir(&self) -> PathBuf {
        self.data_dir.join("blobs")
    }
    fn build_db(&self, explicit: &Option<PathBuf>) -> PathBuf {
        explicit
            .clone()
            .unwrap_or_else(|| self.data_dir.join("build.sqlite"))
    }
}

#[derive(Args)]
struct NodeArgs {
    /// WebSocket API of our node.
    #[arg(long, default_value = node::DEFAULT_URL)]
    node: String,
    /// Parallel connections to the node.
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Timeout per request, in seconds.
    #[arg(long, default_value_t = 60)]
    timeout: u64,
}

impl NodeArgs {
    fn connect(&self) -> Node {
        Node::new(
            &self.node,
            self.concurrency,
            Duration::from_secs(self.timeout),
        )
    }
}

#[derive(Subcommand)]
enum Command {
    /// Crawl from the seeds and the frontier: raw data into the crawl dir, extracted docs
    /// into the processed dir.
    Crawl {
        #[command(flatten)]
        node: NodeArgs,
        /// Seed list; its [[contract]] entries are enqueued on every run.
        #[arg(long, default_value = "seeds.toml")]
        seeds: PathBuf,
        /// Stop after this many fetches.
        #[arg(long)]
        max: Option<usize>,
        /// Stop when nothing is due instead of waiting for the next scheduled fetch.
        #[arg(long)]
        once: bool,
    },
    /// Manage seeds.
    Seeds {
        #[command(subcommand)]
        command: SeedsCommand,
    },
    /// Inspect the raw blob store.
    Blobs {
        #[command(subcommand)]
        command: BlobsCommand,
    },
    /// Source repos of sites: GitHub code search and listing.
    Sources {
        #[command(subcommand)]
        command: SourcesCommand,
    },
    /// Search the local index (BM25) and print the top 10.
    Query {
        #[arg(required = true)]
        terms: Vec<String>,
        /// Search a `clover-search build` output instead, ranked exactly like the UI,
        /// and print one page of 20 results and the total.
        #[arg(long)]
        built: Option<PathBuf>,
        /// With `--built`: the page to print (1-based).
        #[arg(long, default_value_t = 1, requires = "built")]
        page: usize,
    },
    /// Bring the processed dir up to date from the crawl dir, offline (no node needed):
    /// re-classify and re-extract the contracts processed by an older classifier or
    /// extractor version. An empty or missing processed dir is built from scratch.
    Reprocess {
        /// Seed list: its [[source]] and [[river_room]] entries are applied.
        #[arg(long, default_value = "seeds.toml")]
        seeds: PathBuf,
        /// Delete the processed dir and rebuild everything.
        #[arg(long)]
        force: bool,
    },
    /// Move a single-database data dir (<data-dir>/clover.sqlite, blobs/) to the
    /// crawl/processed layout. Keeps the original data; run `reprocess` afterwards.
    MigrateLayout,
    /// Build the published shards (manifest, t/, f/, d/, p/) from the processed data into the
    /// build dir; a previous build there is replaced.
    Build {
        /// Build and publish state [default: <data-dir>/build.sqlite]
        #[arg(long)]
        build_db: Option<PathBuf>,
    },
    /// Sign and PUT the shards of a build that changed since the last publish.
    Publish {
        #[command(flatten)]
        node: NodeArgs,
        /// Build and publish state [default: <data-dir>/build.sqlite]
        #[arg(long)]
        build_db: Option<PathBuf>,
        /// ed25519 signing key file (from `clover-search keygen`).
        #[arg(long, env = "CLOVER_SIGNING_KEY")]
        key: PathBuf,
        /// signed-shard-contract wasm (raw module) to publish with instead of the one bundled in
        /// the signed-shard-contract crate. Changing it changes every shard's address.
        #[arg(long)]
        contract_wasm: Option<PathBuf>,
        /// Print what would be published and stop.
        #[arg(long)]
        dry_run: bool,
        /// Also re-PUT unchanged shards last published longer ago than this (e.g. 7d).
        #[arg(long, value_parser = clover_crawl::publish::parse_duration)]
        republish_older_than: Option<Duration>,
    },
    /// Create a new signing key file for `clover-search publish`.
    Keygen { path: PathBuf },
}

#[derive(Subcommand)]
enum SourcesCommand {
    /// Search GitHub code for website contract ids not searched in 30 days (needs GITHUB_TOKEN).
    Search {
        /// Contracts to search in this run (GitHub allows ~10 code searches a minute).
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Print source repos, best first per contract (marked `*`), with the reason for each
    /// code-search source and the code-search hits ignored as directories.
    List { id_or_link: Option<String> },
}

async fn sources_command(cli: &Cli, command: &SourcesCommand) -> Result<()> {
    match command {
        SourcesCommand::Search { limit } => {
            let api = clover_crawl::sources::GitHub::from_env()?;
            let mut store = open_store(cli)?;
            let index = open_index(cli)?;
            let stats = clover_crawl::sources::search(&mut store, &index, &api, *limit).await?;
            println!(
                "searched {} contracts, {} with hits; rate limit remaining: {}",
                stats.searched,
                stats.found,
                stats.remaining.map_or("unknown".into(), |r| r.to_string())
            );
        }
        SourcesCommand::List { id_or_link } => {
            let id = id_or_link.as_deref().map(seeds::parse_id).transpose()?;
            for line in clover_crawl::sources::list_lines(&open_store(cli)?, id.as_deref())? {
                println!("{line}");
            }
        }
    }
    Ok(())
}

#[derive(Subcommand)]
enum SeedsCommand {
    /// Add a seed by contract id or Freenet link.
    Add { id_or_link: String },
    /// Enqueue every contract our node currently hosts.
    Node {
        #[command(flatten)]
        node: NodeArgs,
    },
}

#[derive(Subcommand)]
enum BlobsCommand {
    /// Number of stored blobs and their size on disk.
    Stats,
    /// Write a contract's latest raw state (or its code) to stdout.
    Get {
        id_or_link: String,
        /// The contract's wasm instead of its state.
        #[arg(long)]
        code: bool,
    },
}

/// Refuse to start a fresh crawl dir next to an old single-database one.
fn check_layout(cli: &Cli) -> Result<()> {
    if !cli.crawl_db().exists() && cli.old_db().exists() {
        bail!(
            "{} is the old single-database layout and {} does not exist: \
             run `clover-search migrate-layout` first",
            cli.old_db().display(),
            cli.crawl_db().display()
        );
    }
    Ok(())
}

/// Crawl and processed databases.
fn open_store(cli: &Cli) -> Result<Store> {
    check_layout(cli)?;
    Store::open(&cli.crawl_db(), &cli.processed_db())
}

/// The crawl database alone.
fn open_crawl_store(cli: &Cli) -> Result<Store> {
    check_layout(cli)?;
    Store::open_crawl(&cli.crawl_db())
}

fn open_index(cli: &Cli) -> Result<TextIndex> {
    TextIndex::open(&cli.index_dir())
}

fn open_blobs(cli: &Cli) -> Result<Blobs> {
    Blobs::open(&cli.blobs_dir())
}

fn reprocess(cli: &Cli, seeds_path: &Path, force: bool) -> Result<()> {
    let dir = cli.processed_dir();
    if !cli.crawl_db().is_file() {
        bail!(
            "{} does not exist: nothing to reprocess",
            cli.crawl_db().display()
        );
    }
    let non_empty = dir.exists()
        && std::fs::read_dir(&dir)
            .with_context(|| format!("listing {}", dir.display()))?
            .next()
            .is_some();
    let scope = if non_empty && !force {
        reprocess::Scope::Outdated
    } else {
        reprocess::Scope::All
    };
    if non_empty && force {
        let processed = dir.canonicalize()?;
        let crawl = cli.crawl_dir().canonicalize()?;
        if crawl.starts_with(&processed) {
            bail!(
                "the crawl dir {} is inside the processed dir {}; not deleting it",
                crawl.display(),
                processed.display()
            );
        }
        std::fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))?;
    }
    let seeds = seeds::load(seeds_path)?;
    let mut store = open_store(cli)?;
    let index = open_index(cli)?;
    let stats = reprocess::reprocess(&mut store, &index, &open_blobs(cli)?, &seeds, scope)?;
    println!("{stats:?}");
    Ok(())
}

fn migrate_layout(cli: &Cli) -> Result<()> {
    let (old_db, old_blobs) = (cli.old_db(), cli.old_blobs_dir());
    let (crawl_db, blobs) = (cli.crawl_db(), cli.blobs_dir());
    if !old_db.is_file() {
        bail!("{} does not exist: nothing to migrate", old_db.display());
    }
    for new in [&crawl_db, &blobs] {
        if new.exists() {
            bail!("{} already exists; nothing migrated", new.display());
        }
    }
    let m = Store::migrate_layout(&old_db, &crawl_db)?;
    println!(
        "{}: {} contracts, {} doc ids, {} code searches",
        crawl_db.display(),
        m.contracts,
        m.doc_ids,
        m.code_searches
    );
    if old_blobs.exists() {
        std::fs::rename(&old_blobs, &blobs).with_context(|| {
            format!(
                "moving {} to {} (the database is migrated; move the blobs by hand)",
                old_blobs.display(),
                blobs.display()
            )
        })?;
        println!("moved {} to {}", old_blobs.display(), blobs.display());
    }
    println!(
        "next: `clover-search reprocess` rebuilds {}; afterwards {} and {} \
         (the old derived data) can be deleted",
        cli.processed_dir().display(),
        old_db.display(),
        cli.data_dir.join("index").display()
    );
    Ok(())
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock before 1970")
        .as_millis() as u64
}

async fn publish(
    node: &NodeArgs,
    dir: &Path,
    build_db: &Path,
    key: &Path,
    contract_wasm: Option<&Path>,
    dry_run: bool,
    republish_older_than: Option<Duration>,
) -> Result<()> {
    use clover_crawl::publish::{self, NodePutter, shard_contract};
    let state = clover_crawl::build::BuildState::open(build_db)?;
    let key = publish::load_key(key)?;
    let vk = key.verifying_key();
    let plan = publish::plan(&state, dir, &vk, republish_older_than, unix_ms())?;
    let wasm = match contract_wasm {
        Some(p) => std::fs::read(p).with_context(|| format!("reading {}", p.display()))?,
        None => shard_contract::CONTRACT_WASM.to_vec(),
    };
    publish::check_wasm(&wasm)?;
    println!(
        "publisher {}  generation {}  {} to publish, {} unchanged",
        publish::vk_base58(&vk),
        plan.manifest.generation,
        plan.shards.len(),
        plan.unchanged
    );
    for s in &plan.shards {
        let id = publish::instance_id(&wasm, &shard_contract::params(&vk, &s.name)?);
        println!(
            "  {:<10} {:<9} {:>8} B  v{}  {id}",
            s.name,
            format!("{:?}", s.action),
            s.payload.len(),
            s.version
        );
    }
    if dry_run {
        println!("dry run: nothing published");
        return Ok(());
    }
    let mut putter =
        NodePutter::connect(&node.node, wasm, Duration::from_secs(node.timeout)).await?;
    let n = publish::execute(&state, &key, &plan, &mut putter, unix_ms).await?;
    println!("published {n} shards");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    // `.env` (gitignored) may hold GITHUB_TOKEN; real environment variables win.
    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        return Err(anyhow::Error::new(e).context("reading .env"));
    }
    let cli = Cli::parse();
    match &cli.command {
        Command::Sources { command } => sources_command(&cli, command).await?,
        Command::Crawl {
            node,
            seeds: seeds_path,
            max,
            once,
        } => {
            let mut store = open_store(&cli)?;
            let index = open_index(&cli)?;
            let blobs = open_blobs(&cli)?;
            let opts = Options {
                max_fetches: *max,
                once: *once,
                concurrency: node.concurrency,
                seeds: seeds::load(seeds_path)?,
            };
            let stats = crawl::crawl(&mut store, &index, &blobs, &node.connect(), &opts).await?;
            println!("{stats:?}");
        }
        Command::Seeds {
            command: SeedsCommand::Add { id_or_link },
        } => {
            let id = seeds::parse_id(id_or_link)?;
            open_crawl_store(&cli)?.add_seed(&id)?;
            println!("added seed {id}");
        }
        Command::Seeds {
            command: SeedsCommand::Node { node },
        } => {
            let store = open_crawl_store(&cli)?;
            let (listed, new) = crawl::seed_from_node(&store, &node.connect()).await?;
            println!("node hosts {listed} contracts, {new} new to the frontier");
        }
        Command::Blobs {
            command: BlobsCommand::Stats,
        } => {
            let stats = open_blobs(&cli)?.stats()?;
            println!("{} blobs, {} bytes", stats.count, stats.bytes);
        }
        Command::Blobs {
            command: BlobsCommand::Get { id_or_link, code },
        } => {
            let id = seeds::parse_id(id_or_link)?;
            let Some((state_blob, code_blob)) = open_crawl_store(&cli)?.blobs_of(&id)? else {
                bail!("{id} is not a known contract");
            };
            let (what, blob) = if *code {
                ("code", code_blob)
            } else {
                ("state", state_blob)
            };
            let Some(blob) = blob else {
                bail!("no {what} stored for {id}");
            };
            let bytes = open_blobs(&cli)?.get(&blob)?;
            let mut out = std::io::stdout().lock();
            out.write_all(&bytes)?;
            out.flush()?;
        }
        Command::Query {
            terms,
            built: Some(dir),
            page,
        } => {
            let r = clover_crawl::build::query_built(dir, &terms.join(" "), *page, unix_ms())?;
            if r.stale {
                println!("(index updating: shards from different generations)");
            }
            if !r.unknown_types.is_empty() {
                println!(
                    "unknown type{} {}; valid types: {}",
                    if r.unknown_types.len() == 1 { "" } else { "s" },
                    r.unknown_types.join(", "),
                    r.known_types.join(", ")
                );
            }
            println!(
                "{} result{}, page {} of {}",
                r.total,
                if r.total == 1 { "" } else { "s" },
                r.page,
                r.pages
            );
            for h in r.hits {
                println!(
                    "{:7.3}  {}\n         {}\n         {}",
                    h.score, h.doc.title, h.doc.link, h.doc.snippet
                );
            }
        }
        Command::Reprocess { seeds, force } => reprocess(&cli, seeds, *force)?,
        Command::MigrateLayout => migrate_layout(&cli)?,
        Command::Build { build_db } => {
            check_layout(&cli)?;
            let out = &cli.build_dir();
            let state = clover_crawl::build::BuildState::open(&cli.build_db(build_db))?;
            let report = clover_crawl::build::build(
                &state,
                &clover_crawl::build::Options {
                    crawl_db: &cli.crawl_db(),
                    processed_db: &cli.processed_db(),
                    index_dir: &cli.index_dir(),
                    out,
                    now_ms: unix_ms(),
                },
            )?;
            let summary = clover_crawl::build::Report {
                shards: Default::default(),
                ..report
            };
            println!("{}", serde_json::to_string_pretty(&summary)?);
            println!("wrote {}", out.display());
        }
        Command::Keygen { path } => {
            let vk = clover_crawl::publish::keygen(path)?;
            println!("wrote {}", path.display());
            println!(
                "public key (base58): {}",
                clover_crawl::publish::vk_base58(&vk)
            );
            println!("public key (hex):    {}", hex::encode(vk.as_bytes()));
        }
        Command::Publish {
            node,
            build_db,
            key,
            contract_wasm,
            dry_run,
            republish_older_than,
        } => {
            publish(
                node,
                &cli.build_dir(),
                &cli.build_db(build_db),
                key,
                contract_wasm.as_deref(),
                *dry_run,
                *republish_older_than,
            )
            .await?
        }
        Command::Query {
            terms, built: None, ..
        } => {
            let hits = open_index(&cli)?.query(&terms.join(" "), 10)?;
            if hits.is_empty() {
                println!("no results");
            }
            for hit in hits {
                println!("{:7.3}  {}\n         {}", hit.score, hit.title, hit.link);
                if !hit.aliases.is_empty() {
                    println!("         aka {}", hit.aliases.join(", "));
                }
                if let Some(repo) = hit.source.first() {
                    println!("         source {repo}");
                }
            }
        }
    }
    Ok(())
}
