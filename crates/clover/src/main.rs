use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use std::io::Write;

use anyhow::bail;
use clap::{Args, Parser, Subcommand};
use clover_crawl::blobs::Blobs;
use clover_crawl::crawl::{self, Options};
use clover_crawl::node::{self, Node};
use clover_crawl::seeds;
use clover_crawl::store::Store;
use clover_crawl::text_index::TextIndex;
use tracing_subscriber::EnvFilter;

/// Full-text search engine for Freenet.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// SQLite crawl state [default: data/clover.sqlite]
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    /// Local tantivy index [default: data/index]
    #[arg(long, global = true)]
    index_dir: Option<PathBuf>,
    /// Raw state and code blobs [default: data/blobs]
    #[arg(long, global = true)]
    blobs_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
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
    /// Crawl from the seeds and the frontier, indexing into the local index.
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
        /// Search a `clover-search build` output instead, ranked exactly like the UI.
        #[arg(long)]
        built: Option<PathBuf>,
    },
    /// Build the published shards (manifest, t/, f/, d/) from the crawl.
    Build {
        /// Output directory; a previous build there is replaced.
        #[arg(long, default_value = "data/build")]
        out: PathBuf,
        /// Build and publish state.
        #[arg(long, default_value = "data/build.sqlite")]
        build_db: PathBuf,
    },
    /// Sign and PUT the shards of a build that changed since the last publish.
    Publish {
        #[command(flatten)]
        node: NodeArgs,
        /// Build output to publish.
        #[arg(long, default_value = "data/build")]
        dir: PathBuf,
        /// Build and publish state.
        #[arg(long, default_value = "data/build.sqlite")]
        build_db: PathBuf,
        /// ed25519 signing key file (from `clover-search keygen`).
        #[arg(long, env = "CLOVER_SIGNING_KEY")]
        key: PathBuf,
        /// signed-shard-contract wasm (raw module), e.g. freenet-shared's
        /// `signed-shard-contract/signed_shard_contract.wasm`. Required unless --dry-run.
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
    /// Print source repos, best first per contract (marked `*`).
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
            let mut last = None;
            for s in open_store(cli)?.sources(id.as_deref())? {
                let best = last.as_ref() != Some(&s.contract_id);
                println!(
                    "{} {}  {:<11} {:<6} {}",
                    if best { '*' } else { ' ' },
                    s.contract_id,
                    s.method.as_str(),
                    s.confidence.as_str(),
                    s.repo_url
                );
                last = Some(s.contract_id);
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

fn data_path(explicit: &Option<PathBuf>, default: &str) -> PathBuf {
    explicit
        .clone()
        .unwrap_or_else(|| Path::new("data").join(default))
}

fn open_store(cli: &Cli) -> Result<Store> {
    let path = data_path(&cli.db, "clover.sqlite");
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    Store::open(&path)
}

fn open_index(cli: &Cli) -> Result<TextIndex> {
    TextIndex::open(&data_path(&cli.index_dir, "index"))
}

fn open_blobs(cli: &Cli) -> Result<Blobs> {
    Blobs::open(&data_path(&cli.blobs_dir, "blobs"))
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
    let wasm = contract_wasm
        .map(|p| std::fs::read(p).with_context(|| format!("reading {}", p.display())))
        .transpose()?;
    if let Some(w) = &wasm {
        publish::check_wasm(w)?;
    }
    println!(
        "publisher {}  generation {}  {} to publish, {} unchanged",
        publish::vk_base58(&vk),
        plan.manifest.generation,
        plan.shards.len(),
        plan.unchanged
    );
    for s in &plan.shards {
        let id = match &wasm {
            Some(w) => publish::instance_id(w, &shard_contract::params(&vk, &s.name)?),
            None => "(id needs --contract-wasm)".into(),
        };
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
    let wasm = wasm.context("--contract-wasm is required to publish")?;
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
            open_store(&cli)?.add_seed(&id)?;
            println!("added seed {id}");
        }
        Command::Seeds {
            command: SeedsCommand::Node { node },
        } => {
            let store = open_store(&cli)?;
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
            let Some((state_blob, code_blob)) = open_store(&cli)?.blobs_of(&id)? else {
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
        } => {
            let r = clover_crawl::build::query_built(dir, &terms.join(" "), 10, unix_ms())?;
            if r.stale {
                println!("(index updating: shards from different generations)");
            }
            if r.hits.is_empty() {
                println!("no results");
            }
            for h in r.hits {
                println!(
                    "{:7.3}  {}\n         {}\n         {}",
                    h.score, h.doc.title, h.doc.link, h.doc.snippet
                );
            }
        }
        Command::Build { out, build_db } => {
            let state = clover_crawl::build::BuildState::open(build_db)?;
            let report = clover_crawl::build::build(
                &state,
                &clover_crawl::build::Options {
                    db: &data_path(&cli.db, "clover.sqlite"),
                    index_dir: &data_path(&cli.index_dir, "index"),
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
            dir,
            build_db,
            key,
            contract_wasm,
            dry_run,
            republish_older_than,
        } => {
            publish(
                node,
                dir,
                build_db,
                key,
                contract_wasm.as_deref(),
                *dry_run,
                *republish_older_than,
            )
            .await?
        }
        Command::Query { terms, built: None } => {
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
