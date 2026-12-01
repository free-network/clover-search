//! `clover-search seed` (DESIGN §5 "Operations", §12): keep every live chunk of the
//! published snapshots, and the manifests, hosted by staying subscribed to them.
//!
//! A subscription lasts while its WebSocket connection is open, and the node allows
//! [`freenet_stdlib`]'s clients at most 500 subscriptions per connection, so the
//! subscriptions are spread over several connections of at most
//! [`SUBS_PER_CONNECTION`] each. Every refresh the wanted set is read again from
//! `build.sqlite` (live chunks, plus chunks superseded less than the grace period ago)
//! and [`Seeder::reconcile`] brings the connections in line: there is no unsubscribe
//! request, so a connection holding a chunk no longer wanted is closed and its other
//! chunks are subscribed again on another connection.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use freenet_stdlib::client_api::{
    ClientRequest, ContractRequest, ContractResponse, ErrorKind, HostResponse, WebApi,
};
use freenet_stdlib::prelude::{ContractCode, ContractInstanceId, ContractKey, Parameters};
use tokio_tungstenite::connect_async;
use tracing::{debug, warn};

use crate::build::state::BuildState;
use crate::publish::{chunk_contract, shard_contract};

/// Subscriptions per connection: under the node's cap of 500, with room to spare.
pub const SUBS_PER_CONNECTION: usize = 450;

/// How a subscription failed.
#[derive(Debug)]
pub enum SubError {
    /// The connection is unusable (closed, timed out): drop it.
    Connection(anyhow::Error),
    /// The node refused this one contract; the connection is fine.
    Refused(anyhow::Error),
}

/// A node that takes subscriptions, over connections of its own.
pub trait Subscriber {
    type Conn;
    fn connect(&self) -> impl Future<Output = Result<Self::Conn>>;
    fn subscribe(
        &self,
        conn: &mut Self::Conn,
        key: &str,
    ) -> impl Future<Output = Result<(), SubError>>;
    /// Whether the connection is still open (answers queued notifications).
    fn alive(&self, conn: &mut Self::Conn) -> impl Future<Output = bool>;
}

struct Slot<C> {
    conn: C,
    keys: BTreeSet<String>,
}

/// What one [`Seeder::reconcile`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Subscriptions held afterwards.
    pub held: usize,
    pub connections: usize,
    pub subscribed: usize,
    /// Connections closed (dead, or holding chunks no longer wanted).
    pub closed: usize,
    /// Keys the node refused, with the error.
    pub refused: BTreeMap<String, String>,
}

pub struct Seeder<N: Subscriber> {
    node: N,
    slots: Vec<Slot<N::Conn>>,
}

impl<N: Subscriber> Seeder<N> {
    pub fn new(node: N) -> Self {
        Self {
            node,
            slots: vec![],
        }
    }

    /// Hold exactly the subscriptions in `wanted` (instance ids, base58).
    pub async fn reconcile(&mut self, wanted: &BTreeSet<String>) -> Result<Stats> {
        let mut stats = Stats::default();
        let mut kept = vec![];
        for mut slot in std::mem::take(&mut self.slots) {
            let stale = !slot.keys.is_subset(wanted);
            if stale || !self.node.alive(&mut slot.conn).await {
                stats.closed += 1;
                debug!(keys = slot.keys.len(), stale, "closing a seed connection");
            } else {
                kept.push(slot);
            }
        }
        self.slots = kept;
        let held: BTreeSet<&String> = self.slots.iter().flat_map(|s| &s.keys).collect();
        let mut todo: Vec<String> = wanted
            .iter()
            .filter(|k| !held.contains(k))
            .cloned()
            .collect();
        todo.reverse();
        let mut connect_failures = 0;
        while let Some(key) = todo.pop() {
            let i = match self
                .slots
                .iter()
                .position(|s| s.keys.len() < SUBS_PER_CONNECTION)
            {
                Some(i) => i,
                None => {
                    let conn = self.node.connect().await?;
                    self.slots.push(Slot {
                        conn,
                        keys: BTreeSet::new(),
                    });
                    self.slots.len() - 1
                }
            };
            match self.node.subscribe(&mut self.slots[i].conn, &key).await {
                Ok(()) => {
                    self.slots[i].keys.insert(key);
                    stats.subscribed += 1;
                }
                Err(SubError::Refused(e)) => {
                    stats.refused.insert(key, format!("{e:#}"));
                }
                Err(SubError::Connection(e)) => {
                    connect_failures += 1;
                    if connect_failures > 3 {
                        bail!("seed connections keep failing: {e:#}");
                    }
                    warn!("a seed connection failed ({e:#}); its subscriptions move");
                    let slot = self.slots.remove(i);
                    stats.closed += 1;
                    todo.push(key);
                    todo.extend(slot.keys);
                }
            }
        }
        stats.connections = self.slots.len();
        stats.held = self.slots.iter().map(|s| s.keys.len()).sum();
        Ok(stats)
    }
}

/// The instance ids to keep hosted at `now`: every chunk live or superseded less than
/// `grace` ago, and the manifest of every publisher key that published one.
pub fn wanted(state: &BuildState, now_ms: u64, grace: Duration) -> Result<BTreeSet<String>> {
    let chunk_code = ContractCode::from(chunk_contract::CONTRACT_WASM);
    let shard_code = ContractCode::from(shard_contract::CONTRACT_WASM);
    let mut out = BTreeSet::new();
    for (hash, kind) in state.hosted_chunks(now_ms, grace.as_millis() as u64)? {
        let params = Parameters::from(chunk_contract::params(&hash.0, kind.byte()));
        out.insert(
            ContractKey::from_params_and_code(&params, &chunk_code)
                .id()
                .encode(),
        );
    }
    for publisher in state.manifest_publishers()? {
        let vk: [u8; 32] = bs58::decode(&publisher)
            .into_vec()
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| anyhow!("published: bad publisher key {publisher:?}"))?;
        let vk = ed25519_dalek::VerifyingKey::from_bytes(&vk)?;
        let params = Parameters::from(shard_contract::params(&vk, clover_index::MANIFEST_SHARD)?);
        out.insert(
            ContractKey::from_params_and_code(&params, &shard_code)
                .id()
                .encode(),
        );
    }
    Ok(out)
}

/// Subscriptions over WebSocket connections to our node.
pub struct NodeSubscriber {
    pub url: String,
    pub timeout: Duration,
}

impl Subscriber for NodeSubscriber {
    type Conn = WebApi;

    async fn connect(&self) -> Result<WebApi> {
        let (ws, _) = tokio::time::timeout(self.timeout, connect_async(self.url.as_str()))
            .await
            .map_err(|_| anyhow!("connecting to {} timed out", self.url))??;
        Ok(WebApi::start(ws))
    }

    async fn subscribe(&self, api: &mut WebApi, key: &str) -> Result<(), SubError> {
        let instance: ContractInstanceId = key
            .parse()
            .map_err(|e| SubError::Refused(anyhow!("invalid id {key}: {e}")))?;
        match self.subscribe_once(api, key, instance).await {
            // A node that never held the contract (a fresh node seeding chunks another
            // node published) refuses to subscribe until the contract is cached: GET it
            // with its code once, then subscribe again.
            Err(SubError::Refused(e)) if format!("{e:#}").contains("not cached locally") => {
                self.get_once(api, key, instance).await?;
                self.subscribe_once(api, key, instance).await
            }
            r => r,
        }
    }

    async fn alive(&self, api: &mut WebApi) -> bool {
        self.alive_inner(api).await
    }
}

impl NodeSubscriber {
    async fn get_once(
        &self,
        api: &mut WebApi,
        key: &str,
        instance: ContractInstanceId,
    ) -> Result<(), SubError> {
        api.send(ClientRequest::ContractOp(ContractRequest::Get {
            key: instance,
            return_contract_code: true,
            subscribe: false,
            blocking_subscribe: false,
        }))
        .await
        .map_err(|e| SubError::Connection(anyhow!("sending GET {key}: {e}")))?;
        loop {
            let r = tokio::time::timeout(self.timeout, api.recv())
                .await
                .map_err(|_| SubError::Connection(anyhow!("GET {key} timed out")))?;
            match r {
                Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                    key: k,
                    ..
                })) if *k.id() == instance => {
                    return Ok(());
                }
                Ok(HostResponse::ContractResponse(ContractResponse::NotFound { instance_id }))
                    if instance_id == instance =>
                {
                    return Err(SubError::Refused(anyhow!("{key} not found")));
                }
                Ok(_) => continue,
                Err(e) => {
                    let err = anyhow!("GET {key}: {e}");
                    return Err(match e.kind() {
                        ErrorKind::ChannelClosed
                        | ErrorKind::Disconnect
                        | ErrorKind::TransportProtocolDisconnect => SubError::Connection(err),
                        _ => SubError::Refused(err),
                    });
                }
            }
        }
    }

    async fn subscribe_once(
        &self,
        api: &mut WebApi,
        key: &str,
        instance: ContractInstanceId,
    ) -> Result<(), SubError> {
        api.send(ClientRequest::ContractOp(ContractRequest::Subscribe {
            key: instance,
            summary: None,
        }))
        .await
        .map_err(|e| SubError::Connection(anyhow!("sending SUBSCRIBE {key}: {e}")))?;
        loop {
            let r = tokio::time::timeout(self.timeout, api.recv())
                .await
                .map_err(|_| SubError::Connection(anyhow!("SUBSCRIBE {key} timed out")))?;
            match r {
                Ok(HostResponse::ContractResponse(ContractResponse::SubscribeResponse {
                    key: k,
                    subscribed,
                })) if *k.id() == instance => {
                    return if subscribed {
                        Ok(())
                    } else {
                        Err(SubError::Refused(anyhow!(
                            "the node did not subscribe {key}"
                        )))
                    };
                }
                Ok(HostResponse::ContractResponse(ContractResponse::NotFound { instance_id }))
                    if instance_id == instance =>
                {
                    return Err(SubError::Refused(anyhow!("{key} not found")));
                }
                // Updates of contracts subscribed earlier (manifests).
                Ok(_) => continue,
                Err(e) => {
                    let err = anyhow!("SUBSCRIBE {key}: {e}");
                    return Err(match e.kind() {
                        ErrorKind::ChannelClosed
                        | ErrorKind::Disconnect
                        | ErrorKind::TransportProtocolDisconnect => SubError::Connection(err),
                        _ => SubError::Refused(err),
                    });
                }
            }
        }
    }

    async fn alive_inner(&self, api: &mut WebApi) -> bool {
        // Drain queued notifications; a closed connection answers with an error.
        loop {
            match tokio::time::timeout(Duration::from_millis(5), api.recv()).await {
                Err(_) => return true,
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => {
                    debug!("seed connection lost: {e}");
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use clover_index::{ChunkHash, ChunkKind};

    use super::*;

    /// A node that enforces the per-connection cap and can kill connections.
    #[derive(Default, Clone)]
    struct Fake {
        inner: Rc<RefCell<FakeState>>,
    }

    #[derive(Default)]
    struct FakeState {
        next: usize,
        /// Connection → its subscriptions, while open.
        open: BTreeMap<usize, BTreeSet<String>>,
        refuse: BTreeSet<String>,
    }

    impl Subscriber for Fake {
        type Conn = usize;

        async fn connect(&self) -> Result<usize> {
            let mut s = self.inner.borrow_mut();
            s.next += 1;
            let n = s.next;
            s.open.insert(n, BTreeSet::new());
            Ok(n)
        }

        async fn subscribe(&self, conn: &mut usize, key: &str) -> Result<(), SubError> {
            let mut s = self.inner.borrow_mut();
            if s.refuse.contains(key) {
                return Err(SubError::Refused(anyhow!("refused")));
            }
            let Some(subs) = s.open.get_mut(conn) else {
                return Err(SubError::Connection(anyhow!("closed")));
            };
            assert!(subs.len() < 500, "the node's cap");
            subs.insert(key.to_owned());
            Ok(())
        }

        async fn alive(&self, conn: &mut usize) -> bool {
            self.inner.borrow().open.contains_key(conn)
        }
    }

    impl Fake {
        /// Subscriptions on open connections (dropped seeder connections are closed by
        /// the test through `forget`).
        fn held(&self) -> BTreeSet<String> {
            self.inner
                .borrow()
                .open
                .values()
                .flatten()
                .cloned()
                .collect()
        }
    }

    fn keys(r: std::ops::Range<usize>) -> BTreeSet<String> {
        r.map(|i| format!("k{i:04}")).collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn spreads_over_connections_and_follows_the_wanted_set() {
        let fake = Fake::default();
        let mut seeder = Seeder::new(fake.clone());
        let s = seeder.reconcile(&keys(0..1000)).await.unwrap();
        assert_eq!((s.held, s.subscribed, s.connections), (1000, 1000, 3));
        assert_eq!(fake.held(), keys(0..1000));

        // Nothing changed: nothing to do.
        let s = seeder.reconcile(&keys(0..1000)).await.unwrap();
        assert_eq!((s.held, s.subscribed, s.closed), (1000, 0, 0));

        // New chunks join; superseded ones leave with their connection, whose other
        // chunks move to new or free connections.
        let wanted: BTreeSet<String> = keys(10..1100);
        let s = seeder.reconcile(&wanted).await.unwrap();
        assert_eq!(s.held, 1090);
        assert_eq!(s.closed, 1, "only the first connection held k0000..k0009");
        assert!(
            seeder
                .slots
                .iter()
                .all(|sl| sl.keys.len() <= SUBS_PER_CONNECTION)
        );
        let held: BTreeSet<String> = seeder.slots.iter().flat_map(|s| s.keys.clone()).collect();
        assert_eq!(held, wanted);

        // A connection the node dropped is replaced.
        let first = seeder.slots[0].conn;
        fake.inner.borrow_mut().open.remove(&first);
        let s = seeder.reconcile(&wanted).await.unwrap();
        assert_eq!(s.held, 1090);
        assert_eq!(s.closed, 1);
        let held: BTreeSet<String> = seeder.slots.iter().flat_map(|s| s.keys.clone()).collect();
        assert_eq!(held, wanted);

        // A refused key is reported and retried next time.
        fake.inner.borrow_mut().refuse.insert("k2000".into());
        let mut more = wanted.clone();
        more.insert("k2000".into());
        let s = seeder.reconcile(&more).await.unwrap();
        assert_eq!(s.refused.keys().collect::<Vec<_>>(), ["k2000"]);
        fake.inner.borrow_mut().refuse.clear();
        let s = seeder.reconcile(&more).await.unwrap();
        assert_eq!((s.subscribed, s.held), (1, 1091));
    }

    #[test]
    fn wanted_follows_the_build_state() {
        let state = BuildState::open_in_memory().unwrap();
        let h = |n| ChunkHash([n; 32]);
        state.record_chunk(&h(1), ChunkKind::Head, 0).unwrap();
        state.record_chunk(&h(2), ChunkKind::Passages, 0).unwrap();
        state.record_snapshot("x", 1, &[h(1)], 500).unwrap();
        let day = Duration::from_secs(86_400);
        assert_eq!(
            wanted(&state, 1000, day).unwrap().len(),
            2,
            "h(2) within grace"
        );
        assert_eq!(wanted(&state, 2 * 86_400_000, day).unwrap().len(), 1);
        // The id is chunk-contract's for (hash, kind).
        let id = chunk_contract::instance_id(
            chunk_contract::CONTRACT_WASM,
            &chunk_contract::params(&h(1).0, ChunkKind::Head.byte()),
        )
        .encode();
        assert!(wanted(&state, 1000, day).unwrap().contains(&id));
    }
}
