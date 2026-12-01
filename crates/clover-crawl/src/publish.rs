//! `clover-search publish` and `clover-search keygen` (DESIGN §5, §12): PUT the chunks
//! of a build that were never published as `chunk-contract` instances (content-addressed:
//! an unchanged chunk keeps its address and needs no PUT), then the signed manifest as a
//! `signed-shard-contract` instance, last. Every chunk PUT and the snapshot published
//! are recorded in `build.sqlite`; `clover-search seed` keeps them hosted.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clover_index::{ChunkHash, ChunkKind, MANIFEST_SHARD, Manifest, decode_manifest, verify_chunk};
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_stdlib::client_api::{
    ClientRequest, ContractRequest, ContractResponse, HostResponse, WebApi,
};
use freenet_stdlib::prelude::{
    ContractCode, ContractContainer, ContractKey, ContractWasmAPIVersion, Parameters,
    WrappedContract, WrappedState,
};
use tokio_tungstenite::connect_async;

use crate::build::CHUNKS_DIR;
use crate::build::state::{BuildState, Published};

/// The `signed-shard-contract` crate from `freenet-shared`: the manifest's params and
/// signed state. `matches_the_spec` pins its wire format against the spec.
pub use signed_shard_contract as shard_contract;

/// The `chunk-contract` crate from `freenet-shared`: content-addressed chunks.
pub use chunk_contract;

/// Write a new random signing key to `path` (hex of the 32-byte secret, mode 0600 on
/// unix). Refuses to overwrite.
pub fn keygen(path: &Path) -> Result<VerifyingKey> {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| anyhow!("no randomness: {e}"))?;
    let key = SigningKey::from_bytes(&secret);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts
        .open(path)
        .with_context(|| format!("creating {} (it must not exist yet)", path.display()))?;
    writeln!(f, "{}", hex::encode(secret))?;
    f.sync_all()?;
    Ok(key.verifying_key())
}

pub fn load_key(path: &Path) -> Result<SigningKey> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading signing key {}", path.display()))?;
    let bytes =
        hex::decode(text.trim()).with_context(|| format!("{}: not a hex key", path.display()))?;
    let secret: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("{}: key must be 32 bytes", path.display()))?;
    Ok(SigningKey::from_bytes(&secret))
}

pub fn vk_base58(vk: &VerifyingKey) -> String {
    bs58::encode(vk.as_bytes()).into_string()
}

/// `30d`, `12h`, `90m`, `45s`.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num
        .parse()
        .with_context(|| format!("duration {s:?}: expected a number and a unit (s, m, h, d)"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86_400,
        _ => bail!("duration {s:?}: unit must be one of s, m, h, d"),
    };
    Ok(Duration::from_secs(secs))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Never published.
    New,
    /// The manifest differs from the last one published under this key.
    Changed,
    /// Unchanged, but last PUT longer ago than `--republish-older-than` (a fallback;
    /// `clover-search seed` keeps published chunks hosted).
    Republish,
}

#[derive(Debug, Clone)]
pub struct PlannedChunk {
    pub hash: ChunkHash,
    pub kind: ChunkKind,
    pub state: Vec<u8>,
    pub action: Action,
}

#[derive(Debug, Clone)]
pub struct PlannedManifest {
    pub payload: Vec<u8>,
    pub hash: String,
    pub version: u64,
    pub action: Action,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub manifest: Manifest,
    /// Chunks to PUT (before the manifest).
    pub chunks: Vec<PlannedChunk>,
    /// The manifest, unless it is the one last published under this key.
    pub signed: Option<PlannedManifest>,
    /// Chunks of the snapshot already published.
    pub unchanged: usize,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty() && self.signed.is_none()
    }
}

/// Decide what to publish from the build in `dir`: every chunk of its manifest never
/// PUT (or, with `republish_older_than`, last PUT before `now_ms` minus it), and the
/// manifest if it changed, with `version = built_at`. Every chunk file is read and
/// checked against its hash: a mismatch fails the plan.
pub fn plan(
    state: &BuildState,
    dir: &Path,
    publisher: &VerifyingKey,
    republish_older_than: Option<Duration>,
    now_ms: u64,
) -> Result<Plan> {
    let path = dir.join(MANIFEST_SHARD);
    let payload = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let manifest = decode_manifest(&payload).context("decoding the manifest")?;
    manifest
        .check()
        .map_err(|e| anyhow!("invalid manifest: {e}"))?;
    let mut chunks = vec![];
    let mut unchanged = 0;
    for (hash, kind) in manifest.chunks() {
        let path = dir.join(CHUNKS_DIR).join(hash.hex());
        let state_bytes =
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        verify_chunk(&hash, &state_bytes)
            .with_context(|| format!("checking {}", path.display()))?;
        ensure!(
            state_bytes.len() <= chunk_contract::MAX_STATE_LEN,
            "{}: {} bytes is more than a chunk may hold",
            path.display(),
            state_bytes.len()
        );
        let action = match state.chunk_published_at(&hash)? {
            None => Action::New,
            Some(at) => match republish_older_than {
                Some(d) if u128::from(now_ms.saturating_sub(at)) > d.as_millis() => {
                    Action::Republish
                }
                _ => {
                    unchanged += 1;
                    continue;
                }
            },
        };
        chunks.push(PlannedChunk {
            hash,
            kind,
            state: state_bytes,
            action,
        });
    }
    let hash = crate::build::payload_hash(&payload);
    let signed = match state.published(&vk_base58(publisher), MANIFEST_SHARD)? {
        None => Some((Action::New, manifest.built_at)),
        Some(p) if p.payload_hash != hash => {
            ensure!(
                manifest.built_at > p.version,
                "the manifest's build time {} is not newer than the published version {}; \
                 the network would keep the old one",
                manifest.built_at,
                p.version
            );
            Some((Action::Changed, manifest.built_at))
        }
        Some(p) => match republish_older_than {
            Some(d) if u128::from(now_ms.saturating_sub(p.published_at)) > d.as_millis() => {
                Some((Action::Republish, p.version))
            }
            _ => None,
        },
    }
    .map(|(action, version)| PlannedManifest {
        payload,
        hash,
        version,
        action,
    });
    Ok(Plan {
        manifest,
        chunks,
        signed,
        unchanged,
    })
}

/// Which contract a PUT is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contract {
    /// `signed-shard-contract` (the manifest).
    Shard,
    /// `chunk-contract`.
    Chunk,
}

/// Where states go; the node in production, a recorder in tests.
pub trait Putter {
    /// PUT `state` into the `contract` instance with these `params`.
    fn put(
        &mut self,
        contract: Contract,
        params: Vec<u8>,
        state: Vec<u8>,
    ) -> impl Future<Output = Result<()>>;
}

/// Waits before the 2nd, 3rd, … attempt of a PUT; its length is the number of retries.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// One PUT, retried after [`RETRY_DELAYS`] (a PUT can time out on the live network).
async fn put_retrying<P: Putter>(
    putter: &mut P,
    contract: Contract,
    params: &[u8],
    state: &[u8],
    what: &str,
) -> Result<()> {
    let mut attempt = 0;
    loop {
        match putter.put(contract, params.to_vec(), state.to_vec()).await {
            Ok(()) => return Ok(()),
            Err(e) if attempt < RETRY_DELAYS.len() => {
                let wait = RETRY_DELAYS[attempt];
                attempt += 1;
                tracing::warn!(
                    what,
                    attempt,
                    retry_in_s = wait.as_secs(),
                    "PUT failed, retrying: {e:#}"
                );
                tokio::time::sleep(wait).await;
            }
            Err(e) => return Err(e.context(format!("after {} attempts", attempt + 1))),
        }
    }
}

/// PUT every planned chunk, then the signed manifest, recording each as soon as the
/// node accepts it, and finally the snapshot (which chunks are live). Each PUT is
/// retried ([`RETRY_DELAYS`]); a PUT that still fails stops the run, and the next run
/// PUTs what is left. Logs progress after every PUT.
pub async fn execute<P: Putter>(
    state: &BuildState,
    key: &SigningKey,
    plan: &Plan,
    putter: &mut P,
    now_ms: impl Fn() -> u64,
) -> Result<usize> {
    let publisher = vk_base58(&key.verifying_key());
    let total = plan.chunks.len() + usize::from(plan.signed.is_some());
    let total_bytes: usize = plan.chunks.iter().map(|c| c.state.len()).sum::<usize>()
        + plan.signed.as_ref().map_or(0, |m| m.payload.len());
    let started = tokio::time::Instant::now();
    let (mut done, mut done_bytes) = (0usize, 0usize);
    let mut progress = |what: &str, bytes: usize| {
        done += 1;
        done_bytes += bytes;
        let elapsed = started.elapsed().as_secs_f64();
        let eta_s = (elapsed / done as f64 * (total - done) as f64).round() as u64;
        tracing::info!(
            done,
            total,
            what,
            bytes,
            done_bytes,
            total_bytes,
            elapsed_s = elapsed.round() as u64,
            eta_s,
            "published"
        );
    };
    for c in &plan.chunks {
        let params = chunk_contract::params(&c.hash.0, c.kind.byte());
        let what = format!("{} chunk {}", c.kind.name(), c.hash);
        put_retrying(putter, Contract::Chunk, &params, &c.state, &what)
            .await
            .with_context(|| format!("publishing {what}"))?;
        state.record_chunk(&c.hash, c.kind, now_ms())?;
        progress(&what, c.state.len());
    }
    if let Some(m) = &plan.signed {
        let params = shard_contract::params(&key.verifying_key(), MANIFEST_SHARD)?;
        let signed = shard_contract::sign_state(key, MANIFEST_SHARD, m.version, &m.payload)?;
        put_retrying(putter, Contract::Shard, &params, &signed, "manifest")
            .await
            .context("publishing the manifest")?;
        progress("manifest", m.payload.len());
        state.record_published(
            &publisher,
            MANIFEST_SHARD,
            &Published {
                payload_hash: m.hash.clone(),
                version: m.version,
                published_at: now_ms(),
            },
        )?;
    }
    let all: Vec<ChunkHash> = plan.manifest.chunks().into_iter().map(|c| c.0).collect();
    state.record_snapshot(&publisher, plan.manifest.generation, &all, now_ms())?;
    Ok(plan.chunks.len() + usize::from(plan.signed.is_some()))
}

/// Instance id (base58) of a contract with this code and params.
pub fn instance_id(wasm: &[u8], params: &[u8]) -> String {
    shard_contract::instance_id(wasm, params).encode()
}

/// Checks that `wasm` is a raw wasm module (not an fdev-packaged one).
pub fn check_wasm(wasm: &[u8]) -> Result<()> {
    ensure!(
        wasm.starts_with(b"\0asm"),
        "contract code is not a raw wasm module (missing the \\0asm magic)"
    );
    Ok(())
}

/// PUTs over one WebSocket connection to our node, one request at a time.
pub struct NodePutter {
    api: WebApi,
    shard: Arc<ContractCode<'static>>,
    chunk: Arc<ContractCode<'static>>,
    timeout: Duration,
}

impl NodePutter {
    pub async fn connect(
        url: &str,
        shard_wasm: Vec<u8>,
        chunk_wasm: Vec<u8>,
        timeout: Duration,
    ) -> Result<Self> {
        check_wasm(&shard_wasm)?;
        check_wasm(&chunk_wasm)?;
        let (ws, _) = tokio::time::timeout(timeout, connect_async(url))
            .await
            .map_err(|_| anyhow!("connecting to {url} timed out"))?
            .with_context(|| format!("connecting to {url}"))?;
        Ok(Self {
            api: WebApi::start(ws),
            shard: Arc::new(ContractCode::from(shard_wasm)),
            chunk: Arc::new(ContractCode::from(chunk_wasm)),
            timeout,
        })
    }
}

impl Putter for NodePutter {
    async fn put(&mut self, contract: Contract, params: Vec<u8>, state: Vec<u8>) -> Result<()> {
        let code = match contract {
            Contract::Shard => self.shard.clone(),
            Contract::Chunk => self.chunk.clone(),
        };
        let params = Parameters::from(params);
        let key = ContractKey::from_params_and_code(&params, &*code);
        let container = ContractContainer::from(ContractWasmAPIVersion::V1(WrappedContract::new(
            code, params,
        )));
        self.api
            .send(ClientRequest::ContractOp(ContractRequest::Put {
                contract: container,
                state: WrappedState::new(state),
                related_contracts: Default::default(),
                subscribe: false,
                blocking_subscribe: false,
            }))
            .await
            .map_err(|e| anyhow!("sending PUT {}: {e}", key.id()))?;
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let response = tokio::time::timeout_at(deadline, self.api.recv())
                .await
                .map_err(|_| anyhow!("PUT {} timed out after {:?}", key.id(), self.timeout))?
                .map_err(|e| anyhow!("PUT {} failed: {e}", key.id()))?;
            match response {
                HostResponse::ContractResponse(ContractResponse::PutResponse { key: k })
                    if k == key =>
                {
                    return Ok(());
                }
                // The late answer to an earlier PUT that timed out on this connection.
                HostResponse::ContractResponse(ContractResponse::PutResponse { key: k }) => {
                    tracing::debug!(late = %k.id(), "skipping a late PUT response");
                }
                other => bail!("unexpected response to PUT {}: {other}", key.id()),
            }
        }
    }
}

#[cfg(test)]
mod tests;
