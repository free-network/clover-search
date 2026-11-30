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
    },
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
        Command::Query { terms } => {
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
