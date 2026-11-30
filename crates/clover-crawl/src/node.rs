//! Talking to our own node over its WebSocket API.
//!
//! `WebApi::recv` is not cancellation-safe and responses carry no request id, so each
//! connection has at most one request in flight, and a connection whose wait was cut short
//! (timeout) or that answered with an error is closed instead of reused. Concurrency comes
//! from a small pool of connections.

use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use freenet_stdlib::client_api::{
    ClientRequest, ContractRequest, ContractResponse, HostResponse, NodeDiagnosticsConfig,
    NodeQuery, QueryResponse, WebApi,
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

    async fn connect(&self) -> Result<WebApi> {
        let (ws, _) = tokio::time::timeout(self.timeout, connect_async(self.url.as_str()))
            .await
            .map_err(|_| anyhow!("connecting to {} timed out", self.url))?
            .with_context(|| format!("connecting to {}", self.url))?;
        debug!(url = %self.url, "connected to node");
        Ok(WebApi::start(ws))
    }

    /// Send one request on a pooled connection and wait for its one response.
    async fn request(&self, what: &str, request: ClientRequest<'static>) -> Result<HostResponse> {
        let _slot = self.slots.acquire().await?;
        let pooled = self.idle.lock().await.pop();
        let mut api = match pooled {
            Some(api) => api,
            None => self.connect().await?,
        };
        api.send(request)
            .await
            .with_context(|| format!("sending {what}"))?;
        let response = tokio::time::timeout(self.timeout, api.recv())
            .await
            .map_err(|_| anyhow!("{what} timed out after {:?}", self.timeout))?
            .map_err(|e| anyhow!("{what} failed: {e}"))?;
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
