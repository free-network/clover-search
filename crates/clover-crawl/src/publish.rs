//! `clover-search publish` and `clover-search keygen`: sign the shards of a build and PUT the changed
//! ones into Freenet as `signed-shard-contract` instances (DESIGN §5), manifest last.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clover_index::{
    MANIFEST_SHARD, Manifest, decode, doc_shard_name, factor_shard_name, term_shard_name,
};
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_stdlib::client_api::{
    ClientRequest, ContractRequest, ContractResponse, HostResponse, WebApi,
};
use freenet_stdlib::prelude::{
    ContractCode, ContractContainer, ContractInstanceId, ContractKey, ContractWasmAPIVersion,
    Parameters, WrappedContract, WrappedState,
};
use tokio_tungstenite::connect_async;

use crate::build::payload_hash;
use crate::build::state::{BuildState, Published};

/// The `signed-shard-contract` wire format (params and signed state), implemented here
/// from its spec. The crate in `freenet-shared` can't be linked yet: it depends on
/// freenet-stdlib 0.1.x, whose exported `__frnt_*` symbols collide with the 0.12 the
/// crawler uses. Switch to its `params` / `sign_state` / `CONTRACT_WASM` once it moves
/// to 0.12; `matches_the_spec` pins the format meanwhile.
pub mod shard_contract {
    use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

    pub const MAX_SHARD_NAME_LEN: usize = 64;

    /// Contract parameters: `publisher_vk(32) ‖ shard_name` (1..=64 bytes).
    pub fn params(publisher: &VerifyingKey, shard_name: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            (1..=MAX_SHARD_NAME_LEN).contains(&shard_name.len()),
            "shard name {shard_name:?} must be 1..={MAX_SHARD_NAME_LEN} bytes"
        );
        let mut p = Vec::with_capacity(32 + shard_name.len());
        p.extend_from_slice(publisher.as_bytes());
        p.extend_from_slice(shard_name.as_bytes());
        Ok(p)
    }

    /// State `[version u64 BE][sig 64][payload]`, signed over `params ‖ version BE ‖ payload`.
    pub fn sign_state(
        key: &SigningKey,
        shard_name: &str,
        version: u64,
        payload: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        let mut msg = params(&key.verifying_key(), shard_name)?;
        msg.extend_from_slice(&version.to_be_bytes());
        msg.extend_from_slice(payload);
        let sig = key.sign(&msg);
        let mut state = Vec::with_capacity(8 + 64 + payload.len());
        state.extend_from_slice(&version.to_be_bytes());
        state.extend_from_slice(&sig.to_bytes());
        state.extend_from_slice(payload);
        Ok(state)
    }
}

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
    /// Never published under this key.
    New,
    /// Payload differs from the last publish.
    Changed,
    /// Unchanged, but last published longer ago than `--republish-older-than`.
    Republish,
}

#[derive(Debug, Clone)]
pub struct Planned {
    pub name: String,
    pub payload: Vec<u8>,
    pub hash: String,
    pub version: u64,
    pub action: Action,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub manifest: Manifest,
    /// In publish order: shards, then the manifest last.
    pub shards: Vec<Planned>,
    pub unchanged: usize,
}

/// Every shard name of the build in `dir`, manifest last.
fn shard_names(m: &Manifest) -> Vec<String> {
    (0..m.n_term_shards)
        .map(term_shard_name)
        .chain((0..m.n_factor_shards).map(factor_shard_name))
        .chain((0..m.n_doc_shards).map(doc_shard_name))
        .chain([MANIFEST_SHARD.to_string()])
        .collect()
}

/// Decide what to publish from the build in `dir`: new and changed shards with
/// `version = built_at`, plus unchanged ones last published before `now_ms - republish`.
pub fn plan(
    state: &BuildState,
    dir: &Path,
    publisher: &VerifyingKey,
    republish_older_than: Option<Duration>,
    now_ms: u64,
) -> Result<Plan> {
    let read = |name: &str| -> Result<Vec<u8>> {
        let path = dir.join(name);
        std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
    };
    let manifest: Manifest = decode(&read(MANIFEST_SHARD)?).context("decoding the manifest")?;
    let publisher = vk_base58(publisher);
    let mut shards = Vec::new();
    let mut unchanged = 0;
    for name in shard_names(&manifest) {
        let payload = read(&name)?;
        let hash = payload_hash(&payload);
        let (action, version) = match state.published(&publisher, &name)? {
            None => (Action::New, manifest.built_at),
            Some(p) if p.payload_hash != hash => {
                ensure!(
                    manifest.built_at > p.version,
                    "{name}: build time {} is not newer than the published version {}; \
                     the network would keep the old state",
                    manifest.built_at,
                    p.version
                );
                (Action::Changed, manifest.built_at)
            }
            Some(p) => {
                let age = now_ms.saturating_sub(p.published_at);
                match republish_older_than {
                    Some(d) if u128::from(age) > d.as_millis() => (Action::Republish, p.version),
                    _ => {
                        unchanged += 1;
                        continue;
                    }
                }
            }
        };
        shards.push(Planned {
            name,
            payload,
            hash,
            version,
            action,
        });
    }
    Ok(Plan {
        manifest,
        shards,
        unchanged,
    })
}

/// Where signed states go; the node in production, a recorder in tests.
pub trait Putter {
    /// PUT `state` into the shard contract with these `params`.
    fn put(&mut self, params: Vec<u8>, state: Vec<u8>) -> impl Future<Output = Result<()>>;
}

/// Sign and PUT every planned shard in order (the manifest is last), recording each one
/// as soon as the node accepts it. Stops at the first failure.
pub async fn execute<P: Putter>(
    state: &BuildState,
    key: &SigningKey,
    plan: &Plan,
    putter: &mut P,
    now_ms: impl Fn() -> u64,
) -> Result<usize> {
    let publisher = vk_base58(&key.verifying_key());
    for s in &plan.shards {
        let params = shard_contract::params(&key.verifying_key(), &s.name)?;
        let signed = shard_contract::sign_state(key, &s.name, s.version, &s.payload)?;
        putter
            .put(params, signed)
            .await
            .with_context(|| format!("publishing {}", s.name))?;
        state.record_published(
            &publisher,
            &s.name,
            &Published {
                payload_hash: s.hash.clone(),
                version: s.version,
                published_at: now_ms(),
            },
        )?;
    }
    Ok(plan.shards.len())
}

/// Instance id (base58) of a shard contract.
pub fn instance_id(wasm: &[u8], params: &[u8]) -> String {
    ContractInstanceId::from_params_and_code(
        Parameters::from(params.to_vec()),
        ContractCode::from(wasm.to_vec()),
    )
    .encode()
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
    code: Arc<ContractCode<'static>>,
    timeout: Duration,
}

impl NodePutter {
    pub async fn connect(url: &str, wasm: Vec<u8>, timeout: Duration) -> Result<Self> {
        check_wasm(&wasm)?;
        let (ws, _) = tokio::time::timeout(timeout, connect_async(url))
            .await
            .map_err(|_| anyhow!("connecting to {url} timed out"))?
            .with_context(|| format!("connecting to {url}"))?;
        Ok(Self {
            api: WebApi::start(ws),
            code: Arc::new(ContractCode::from(wasm)),
            timeout,
        })
    }
}

impl Putter for NodePutter {
    async fn put(&mut self, params: Vec<u8>, state: Vec<u8>) -> Result<()> {
        let params = Parameters::from(params);
        let key = ContractKey::from_params_and_code(&params, &*self.code);
        let contract = ContractContainer::from(ContractWasmAPIVersion::V1(WrappedContract::new(
            self.code.clone(),
            params,
        )));
        self.api
            .send(ClientRequest::ContractOp(ContractRequest::Put {
                contract,
                state: WrappedState::new(state),
                related_contracts: Default::default(),
                subscribe: false,
                blocking_subscribe: false,
            }))
            .await
            .map_err(|e| anyhow!("sending PUT {}: {e}", key.id()))?;
        let response = tokio::time::timeout(self.timeout, self.api.recv())
            .await
            .map_err(|_| anyhow!("PUT {} timed out after {:?}", key.id(), self.timeout))?
            .map_err(|e| anyhow!("PUT {} failed: {e}", key.id()))?;
        match response {
            HostResponse::ContractResponse(ContractResponse::PutResponse { key: k })
                if k == key =>
            {
                Ok(())
            }
            other => bail!("unexpected response to PUT {}: {other}", key.id()),
        }
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signature, Verifier};

    use super::*;
    use crate::build::Counts;
    use crate::build::tests::{NOW, change_doc, changed_in, crawl, force_counts, run_build};

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    #[derive(Default)]
    struct Recorder(Vec<(Vec<u8>, Vec<u8>)>);

    impl Putter for Recorder {
        async fn put(&mut self, params: Vec<u8>, state: Vec<u8>) -> Result<()> {
            self.0.push((params, state));
            Ok(())
        }
    }

    #[test]
    fn matches_the_spec() {
        let k = key();
        let params = shard_contract::params(&k.verifying_key(), "t/3").unwrap();
        assert_eq!(&params[..32], k.verifying_key().as_bytes());
        assert_eq!(&params[32..], b"t/3");
        let state = shard_contract::sign_state(&k, "t/3", 42, b"payload").unwrap();
        assert_eq!(u64::from_be_bytes(state[..8].try_into().unwrap()), 42);
        assert_eq!(&state[72..], b"payload");
        let sig = Signature::from_bytes(state[8..72].try_into().unwrap());
        let mut msg = params.clone();
        msg.extend_from_slice(&42u64.to_be_bytes());
        msg.extend_from_slice(b"payload");
        k.verifying_key().verify(&msg, &sig).unwrap();
        assert!(shard_contract::params(&k.verifying_key(), "").is_err());
        assert!(shard_contract::params(&k.verifying_key(), &"x".repeat(65)).is_err());
    }

    #[test]
    fn keygen_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let vk = keygen(&path).unwrap();
        assert_eq!(load_key(&path).unwrap().verifying_key(), vk);
        assert!(keygen(&path).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn durations() {
        assert_eq!(
            parse_duration("30d").unwrap(),
            Duration::from_secs(30 * 86_400)
        );
        assert_eq!(parse_duration("90m").unwrap(), Duration::from_secs(5400));
        assert!(parse_duration("3w").is_err());
        assert!(parse_duration("h").is_err());
    }

    #[tokio::test]
    async fn dry_run_skips_unchanged_shards() {
        let c = crawl();
        let state = BuildState::open_in_memory().unwrap();
        run_build(&c, &state, NOW).unwrap();
        let k = key();
        let vk = k.verifying_key();

        let p = plan(&state, &c.out(), &vk, None, NOW).unwrap();
        let names: Vec<&str> = p.shards.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["t/0", "f/0", "d/0", "manifest"]);
        assert!(
            p.shards
                .iter()
                .all(|s| s.action == Action::New && s.version == NOW)
        );

        let mut rec = Recorder::default();
        assert_eq!(execute(&state, &k, &p, &mut rec, || NOW).await.unwrap(), 4);
        assert_eq!(&rec.0[3].0[32..], b"manifest");

        // Nothing changed: nothing to publish.
        let p = plan(&state, &c.out(), &vk, None, NOW + 1).unwrap();
        assert!(p.shards.is_empty());
        assert_eq!(p.unchanged, 4);

        // Old enough: republished with the version they were published with.
        let day = Duration::from_secs(86_400);
        let later = NOW + 2 * 86_400_000;
        let p = plan(&state, &c.out(), &vk, Some(day), later).unwrap();
        assert_eq!(p.shards.len(), 4);
        assert!(
            p.shards
                .iter()
                .all(|s| s.action == Action::Republish && s.version == NOW)
        );
        assert!(
            plan(&state, &c.out(), &vk, Some(3 * day), later)
                .unwrap()
                .shards
                .is_empty()
        );

        // Another key has published nothing.
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert_eq!(
            plan(&state, &c.out(), &other, None, NOW)
                .unwrap()
                .shards
                .len(),
            4
        );

        // A one-shard change: that shard (new version) and the manifest go out.
        let mut payload = std::fs::read(c.out().join("d/0")).unwrap();
        payload.push(0);
        std::fs::write(c.out().join("d/0"), &payload).unwrap();
        let mut manifest: Manifest =
            decode(&std::fs::read(c.out().join("manifest")).unwrap()).unwrap();
        manifest.built_at = NOW + 5;
        std::fs::write(c.out().join("manifest"), clover_index::encode(&manifest)).unwrap();
        let p = plan(&state, &c.out(), &vk, None, NOW + 10).unwrap();
        let names: Vec<(&str, Action, u64)> = p
            .shards
            .iter()
            .map(|s| (s.name.as_str(), s.action, s.version))
            .collect();
        assert_eq!(
            names,
            [
                ("d/0", Action::Changed, NOW + 5),
                ("manifest", Action::Changed, NOW + 5)
            ]
        );

        // A changed payload must come with a newer version.
        manifest.built_at = NOW;
        std::fs::write(c.out().join("manifest"), clover_index::encode(&manifest)).unwrap();
        assert!(plan(&state, &c.out(), &vk, None, NOW + 10).is_err());
    }

    /// Two consecutive builds with one changed doc: the dry run of the second publishes
    /// only the shards whose content changed, plus the manifest.
    #[tokio::test]
    async fn rebuild_republishes_only_changed_shards() {
        let c = crawl();
        let state = BuildState::open_in_memory().unwrap();
        let counts = Counts {
            term: 8,
            factor: 2,
            doc: 4,
        };
        force_counts(&c, &state, 1, counts);
        run_build(&c, &state, NOW).unwrap();
        let k = key();
        let p = plan(&state, &c.out(), &k.verifying_key(), None, NOW).unwrap();
        assert_eq!(p.shards.len(), 1 + 8 + 2 + 4);
        execute(&state, &k, &p, &mut Recorder::default(), || NOW)
            .await
            .unwrap();

        change_doc(&c, "A/cook", "recipes for stew");
        let r = run_build(&c, &state, NOW + 1).unwrap();
        let changed = changed_in(&r);
        assert!(
            !changed.is_empty() && changed.len() <= 3,
            "two term shards and a doc shard at most: {changed:?}"
        );
        let p = plan(&state, &c.out(), &k.verifying_key(), None, NOW + 2).unwrap();
        let mut names: Vec<&str> = p.shards.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.pop(), Some(MANIFEST_SHARD), "manifest last");
        names.sort_unstable();
        assert_eq!(names, changed);
        assert!(
            p.shards
                .iter()
                .all(|s| s.action == Action::Changed && s.version == NOW + 1)
        );
        assert_eq!(p.unchanged, 8 + 2 + 4 - changed.len());
    }

    #[test]
    fn instance_ids_depend_on_name() {
        let vk = key().verifying_key();
        let wasm = b"\0asm\x01\0\0\0".to_vec();
        check_wasm(&wasm).unwrap();
        assert!(check_wasm(b"nope").is_err());
        let a = instance_id(&wasm, &shard_contract::params(&vk, "t/0").unwrap());
        let b = instance_id(&wasm, &shard_contract::params(&vk, "t/1").unwrap());
        assert_ne!(a, b);
    }
}
