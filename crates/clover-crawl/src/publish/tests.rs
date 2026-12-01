use std::collections::BTreeSet;

use ed25519_dalek::{Signature, Verifier};

use super::*;
use crate::build::tests::{NOW, change_doc, chunk_set, crawl, manifest, run_build};

fn key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

/// A fake node: what was PUT, in order.
#[derive(Default)]
struct Recorder(Vec<(Contract, Vec<u8>, Vec<u8>)>);

impl Putter for Recorder {
    async fn put(&mut self, contract: Contract, params: Vec<u8>, state: Vec<u8>) -> Result<()> {
        if contract == Contract::Chunk {
            // What chunk-contract's validate_state checks.
            chunk_contract::ChunkParams::parse(&params)
                .map_err(|e| anyhow!("{e}"))?
                .verify(&state)
                .map_err(|e| anyhow!("{e}"))?;
        }
        self.0.push((contract, params, state));
        Ok(())
    }
}

#[test]
fn matches_the_spec() {
    let k = key();
    let params = shard_contract::params(&k.verifying_key(), "manifest").unwrap();
    assert_eq!(&params[..32], k.verifying_key().as_bytes());
    assert_eq!(&params[32..], b"manifest");
    let state = shard_contract::sign_state(&k, "manifest", 42, b"payload").unwrap();
    assert_eq!(u64::from_be_bytes(state[..8].try_into().unwrap()), 42);
    assert_eq!(&state[72..], b"payload");
    let sig = Signature::from_bytes(state[8..72].try_into().unwrap());
    let mut msg = params.clone();
    msg.extend_from_slice(&42u64.to_be_bytes());
    msg.extend_from_slice(b"payload");
    k.verifying_key().verify(&msg, &sig).unwrap();
    // Chunks: params are hash ‖ kind.
    let (hash, params) = chunk_contract::params_for(b"chunk", ChunkKind::Tier.byte());
    assert_eq!(hash, ChunkHash::of(b"chunk").0);
    assert_eq!(params.len(), 33);
    assert_eq!(params[32], 2);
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

/// The first publish PUTs every chunk, then the manifest last; a second publish of the
/// same build PUTs nothing; a rebuild after one change PUTs only the new chunks and
/// the manifest, and the snapshot bookkeeping follows.
#[tokio::test]
async fn publishes_new_chunks_only_and_manifest_last() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let k = key();
    let vk = k.verifying_key();

    let p = plan(&state, &c.out(), &vk, None, NOW).unwrap();
    let all = chunk_set(&c);
    assert_eq!(p.chunks.len(), all.len());
    assert!(p.chunks.iter().all(|c| c.action == Action::New));
    assert_eq!(p.signed.as_ref().unwrap().action, Action::New);
    let mut rec = Recorder::default();
    assert_eq!(
        execute(&state, &k, &p, &mut rec, || NOW).await.unwrap(),
        all.len() + 1
    );
    let (last, params, _) = rec.0.last().unwrap();
    assert_eq!(*last, Contract::Shard);
    assert_eq!(&params[32..], b"manifest");
    assert!(
        rec.0[..all.len()]
            .iter()
            .all(|(c, _, _)| *c == Contract::Chunk)
    );
    let hosted: BTreeSet<ChunkHash> = state
        .hosted_chunks(NOW, 0)
        .unwrap()
        .into_iter()
        .map(|c| c.0)
        .collect();
    assert_eq!(hosted, all);

    // Nothing changed: nothing to publish.
    let p = plan(&state, &c.out(), &vk, None, NOW + 1).unwrap();
    assert!(p.is_empty());
    assert_eq!(p.unchanged, all.len());

    // Old enough: everything again, the manifest with the version it was published with.
    let day = Duration::from_secs(86_400);
    let later = NOW + 2 * 86_400_000;
    let p = plan(&state, &c.out(), &vk, Some(day), later).unwrap();
    assert_eq!(p.chunks.len(), all.len());
    assert!(p.chunks.iter().all(|c| c.action == Action::Republish));
    assert_eq!(p.signed.as_ref().unwrap().version, NOW);
    assert!(
        plan(&state, &c.out(), &vk, Some(3 * day), later)
            .unwrap()
            .is_empty()
    );

    // A rebuild with one doc changed: its chunks and the manifest go out.
    change_doc(&c, "A/cook", "recipes for stew");
    run_build(&c, &state, NOW + 10).unwrap();
    let now_all = chunk_set(&c);
    let fresh: BTreeSet<ChunkHash> = now_all.difference(&all).copied().collect();
    let p = plan(&state, &c.out(), &vk, None, NOW + 11).unwrap();
    let planned: BTreeSet<ChunkHash> = p.chunks.iter().map(|c| c.hash).collect();
    assert_eq!(planned, fresh);
    assert!(!fresh.is_empty() && fresh.len() < now_all.len());
    assert_eq!(p.signed.as_ref().unwrap().action, Action::Changed);
    let mut rec = Recorder::default();
    execute(&state, &k, &p, &mut rec, || NOW + 11)
        .await
        .unwrap();
    assert_eq!(rec.0.len(), fresh.len() + 1);
    // The chunks the new snapshot dropped stay hosted for the grace period only.
    let grace = 3_600_000;
    let hosted = |now| -> BTreeSet<ChunkHash> {
        state
            .hosted_chunks(now, grace)
            .unwrap()
            .into_iter()
            .map(|c| c.0)
            .collect()
    };
    assert_eq!(hosted(NOW + 12), all.union(&now_all).copied().collect());
    assert_eq!(hosted(NOW + 11 + grace + 1), now_all);
    assert_eq!(manifest(&c).generation, 2);
}

/// A chunk file that does not hash to its name stops the plan.
#[test]
fn plan_verifies_every_chunk() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let h = manifest(&c).dictionary;
    let path = c.out().join(CHUNKS_DIR).join(h.hex());
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.push(0);
    std::fs::write(&path, bytes).unwrap();
    let err = plan(&state, &c.out(), &key().verifying_key(), None, NOW).unwrap_err();
    assert!(format!("{err:#}").contains("hashing to"), "{err:#}");
}

#[test]
fn instance_ids_depend_on_params() {
    let vk = key().verifying_key();
    let wasm = b"\0asm\x01\0\0\0".to_vec();
    check_wasm(&wasm).unwrap();
    assert!(check_wasm(b"nope").is_err());
    let a = instance_id(&wasm, &shard_contract::params(&vk, "manifest").unwrap());
    let b = instance_id(&wasm, &chunk_contract::params(&[0; 32], 1));
    assert_ne!(a, b);
}

/// Fails the first `fail` PUTs of every contract, then records like [`Recorder`].
#[derive(Default)]
struct Flaky {
    fail: usize,
    tries: std::collections::HashMap<Vec<u8>, usize>,
    rec: Recorder,
}

impl Putter for Flaky {
    async fn put(&mut self, contract: Contract, params: Vec<u8>, state: Vec<u8>) -> Result<()> {
        let n = self.tries.entry(params.clone()).or_default();
        *n += 1;
        if *n <= self.fail {
            bail!("PUT timed out");
        }
        self.rec.put(contract, params, state).await
    }
}

#[tokio::test(start_paused = true)]
async fn puts_are_retried_then_give_up() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let k = key();
    let p = plan(&state, &c.out(), &k.verifying_key(), None, NOW).unwrap();

    // Every PUT fails as often as it may and still goes through.
    let mut flaky = Flaky {
        fail: RETRY_DELAYS.len(),
        ..Default::default()
    };
    let n = execute(&state, &k, &p, &mut flaky, || NOW).await.unwrap();
    assert_eq!(flaky.rec.0.len(), n);
    assert!(flaky.tries.values().all(|&t| t == RETRY_DELAYS.len() + 1));

    // One failure more: the first PUT gives up, nothing is recorded as published.
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let p = plan(&state, &c.out(), &k.verifying_key(), None, NOW).unwrap();
    let mut flaky = Flaky {
        fail: RETRY_DELAYS.len() + 1,
        ..Default::default()
    };
    let err = execute(&state, &k, &p, &mut flaky, || NOW)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("after 4 attempts"), "{err:#}");
    assert!(flaky.rec.0.is_empty());
    assert!(state.hosted_chunks(NOW, 0).unwrap().is_empty());
}
