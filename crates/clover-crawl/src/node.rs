//! Talking to our own node over its WebSocket API.
//!
//! `WebApi::recv` is not cancellation-safe and responses carry no request id, so each
//! connection has at most one request in flight, and a connection whose wait was cut short
//! (timeout) or that answered with an error is closed instead of reused. Concurrency comes
//! from a small pool of connections.

use std::str::FromStr;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use freenet_stdlib::client_api::{
    ClientRequest, ContractRequest, ContractResponse, ErrorKind, HostResponse,
    NodeDiagnosticsConfig, NodeQuery, QueryResponse, WebApi,
};
use freenet_stdlib::prelude::ContractInstanceId;
use tokio::sync::{Mutex, Semaphore};
use tokio_tungstenite::connect_async;
use tracing::debug;

/// Default WebSocket endpoint of a local node.
pub const DEFAULT_URL: &str = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native";

/// The state of a contract, plus its code when the code was requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub state: Vec<u8>,
    /// `Some` exactly when the GET asked for the code.
    pub code: Option<Code>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    /// Base58 code hash.
    pub hash: String,
    /// The contract's wasm.
    pub bytes: Vec<u8>,
    /// The instance's parameters.
    pub params: Vec<u8>,
}

/// The node could not be reached at all (connection refused, connect timeout, failed
/// WebSocket handshake). Says nothing about the contract being fetched; the crawler pauses
/// instead of backing the contract off. Match it with `err.downcast_ref::<NodeUnavailable>()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeUnavailable {
    pub url: String,
    pub reason: String,
}

impl std::fmt::Display for NodeUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "node at {} is unreachable: {}", self.url, self.reason)
    }
}

impl std::error::Error for NodeUnavailable {}

/// Whether `err` (or anything in its chain) is a [`NodeUnavailable`].
pub fn is_unavailable(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<NodeUnavailable>().is_some())
}

/// How one request on one connection ended, when it did not deliver a response.
enum Exchange {
    /// The connection was closed under us; worth one retry on a fresh connection.
    Closed(anyhow::Error),
    /// Timed out or answered with an error: a per-request failure.
    Failed(anyhow::Error),
}

impl Exchange {
    fn into_error(self) -> anyhow::Error {
        match self {
            Exchange::Closed(e) | Exchange::Failed(e) => e,
        }
    }
}

pub struct Node {
    url: String,
    timeout: Duration,
    slots: Semaphore,
    idle: Mutex<Vec<WebApi>>,
}

impl Node {
    pub fn new(url: impl Into<String>, connections: usize, timeout: Duration) -> Self {
        Self {
            url: url.into(),
            timeout,
            slots: Semaphore::new(connections),
            idle: Mutex::new(Vec::new()),
        }
    }

    /// Open a connection. Every failure here (refused, timed out, failed handshake) is a
    /// [`NodeUnavailable`]: the node is down, no contract is at fault.
    async fn connect(&self) -> Result<WebApi> {
        let unavailable = |reason: String| NodeUnavailable {
            url: self.url.clone(),
            reason,
        };
        let (ws, _) = tokio::time::timeout(self.timeout, connect_async(self.url.as_str()))
            .await
            .map_err(|_| unavailable(format!("connect timed out after {:?}", self.timeout)))?
            .map_err(|e| unavailable(e.to_string()))?;
        debug!(url = %self.url, "connected to node");
        Ok(WebApi::start(ws))
    }

    /// Connect once, keeping the connection for the next request. Fails with
    /// [`NodeUnavailable`] while the node is down.
    pub async fn probe(&self) -> Result<()> {
        let _slot = self.slots.acquire().await?;
        let api = self.connect().await?;
        self.idle.lock().await.push(api);
        Ok(())
    }

    /// Send one request on a pooled connection and wait for its one response. A pooled
    /// connection that turns out closed (the node restarted since it was opened) is replaced
    /// by a fresh one once, so a node outage surfaces as [`NodeUnavailable`] from connecting.
    async fn request(&self, what: &str, request: ClientRequest<'static>) -> Result<HostResponse> {
        let _slot = self.slots.acquire().await?;
        let pooled = self.idle.lock().await.pop();
        if let Some(api) = pooled {
            match self.exchange(api, what, request.clone()).await {
                Err(Exchange::Closed(e)) => {
                    debug!(url = %self.url, "pooled connection closed ({e:#}); reconnecting")
                }
                other => return other.map_err(Exchange::into_error),
            }
        }
        let api = self.connect().await?;
        self.exchange(api, what, request)
            .await
            .map_err(Exchange::into_error)
    }

    async fn exchange(
        &self,
        mut api: WebApi,
        what: &str,
        request: ClientRequest<'static>,
    ) -> std::result::Result<HostResponse, Exchange> {
        api.send(request)
            .await
            .map_err(|e| Exchange::Closed(anyhow!("sending {what}: {e}")))?;
        let response = tokio::time::timeout(self.timeout, api.recv())
            .await
            .map_err(|_| Exchange::Failed(anyhow!("{what} timed out after {:?}", self.timeout)))?
            .map_err(|e| {
                let err = anyhow!("{what} failed: {e}");
                match e.kind() {
                    ErrorKind::ChannelClosed
                    | ErrorKind::Disconnect
                    | ErrorKind::TransportProtocolDisconnect => Exchange::Closed(err),
                    _ => Exchange::Failed(err),
                }
            })?;
        // Only a connection that delivered a whole answer to its request is reused.
        self.idle.lock().await.push(api);
        Ok(response)
    }

    /// GET a contract. `Ok(None)` means the node answered that it could not find it.
    pub async fn get(&self, id: &str, with_code: bool) -> Result<Option<Fetched>> {
        let instance = ContractInstanceId::from_str(id)
            .map_err(|e| anyhow!("invalid contract id {id:?}: {e}"))?;
        let request = ClientRequest::ContractOp(ContractRequest::Get {
            key: instance,
            return_contract_code: with_code,
            subscribe: false,
            blocking_subscribe: false,
        });
        match self.request(&format!("GET {instance}"), request).await? {
            HostResponse::ContractResponse(ContractResponse::GetResponse {
                key,
                contract,
                state,
            }) if *key.id() == instance => {
                let code = match (with_code, contract) {
                    (true, Some(c)) => Some(Code {
                        hash: c.key().encoded_code_hash(),
                        bytes: c.data().to_vec(),
                        params: c.params().as_ref().to_vec(),
                    }),
                    (true, None) => bail!("GET {instance} asked for code but got none"),
                    (false, _) => None,
                };
                Ok(Some(Fetched {
                    state: state.to_vec(),
                    code,
                }))
            }
            HostResponse::ContractResponse(ContractResponse::NotFound { instance_id })
                if instance_id == instance =>
            {
                Ok(None)
            }
            other => bail!("unexpected response to GET {instance}: {other}"),
        }
    }

    /// Instance ids (base58) of every contract the node currently hosts.
    pub async fn hosted(&self) -> Result<Vec<String>> {
        let config = NodeDiagnosticsConfig {
            include_node_info: false,
            include_network_info: false,
            include_subscriptions: false,
            // Empty: every hosted contract.
            contract_keys: Vec::new(),
            include_system_metrics: false,
            include_detailed_peer_info: false,
            include_subscriber_peer_ids: false,
        };
        let request = ClientRequest::NodeQueries(NodeQuery::NodeDiagnostics { config });
        match self.request("node diagnostics query", request).await? {
            HostResponse::QueryResponse(QueryResponse::NodeDiagnostics(resp)) => {
                let mut ids: Vec<String> = resp.contract_states.into_keys().collect();
                ids.sort();
                Ok(ids)
            }
            other => bail!("unexpected response to the node diagnostics query: {other}"),
        }
    }
}
