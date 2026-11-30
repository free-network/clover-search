//! Fetching contract state from our own node over its WebSocket API.
//!
//! `WebApi::recv` is not cancellation-safe and responses carry no request id, so each
//! connection has at most one GET in flight, and a connection whose wait was cut short
//! (timeout) or that returned anything unexpected is closed instead of reused. Concurrency
//! comes from a small pool of connections.

use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use freenet_stdlib::client_api::{
    ClientRequest, ContractRequest, ContractResponse, HostResponse, WebApi,
};
use freenet_stdlib::prelude::ContractInstanceId;
use tokio::sync::{Mutex, Semaphore};
use tokio_tungstenite::connect_async;
use tracing::debug;

/// Default WebSocket endpoint of a local node.
pub const DEFAULT_URL: &str = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native";

/// The state of a contract, plus its code hash when the code was requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub state: Vec<u8>,
    /// Base58 code hash; `Some` exactly when the GET asked for the code.
    pub code_hash: Option<String>,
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

    /// GET a contract. `Ok(None)` means the node answered that it could not find it.
    pub async fn get(&self, id: &str, with_code: bool) -> Result<Option<Fetched>> {
        let instance = ContractInstanceId::from_str(id)
            .map_err(|e| anyhow!("invalid contract id {id:?}: {e}"))?;
        let _slot = self.slots.acquire().await?;
        let pooled = self.idle.lock().await.pop();
        let mut api = match pooled {
            Some(api) => api,
            None => self.connect().await?,
        };
        let result = Self::get_on(&mut api, instance, with_code, self.timeout).await;
        // Only a connection that delivered exactly the answer to its request is reusable.
        if result.is_ok() {
            self.idle.lock().await.push(api);
        }
        result
    }

    async fn get_on(
        api: &mut WebApi,
        instance: ContractInstanceId,
        with_code: bool,
        timeout: Duration,
    ) -> Result<Option<Fetched>> {
        api.send(ClientRequest::ContractOp(ContractRequest::Get {
            key: instance,
            return_contract_code: with_code,
            subscribe: false,
            blocking_subscribe: false,
        }))
        .await
        .context("sending GET")?;
        let response = tokio::time::timeout(timeout, api.recv())
            .await
            .map_err(|_| anyhow!("GET {instance} timed out after {timeout:?}"))?
            .map_err(|e| anyhow!("GET {instance} failed: {e}"))?;
        match response {
            HostResponse::ContractResponse(ContractResponse::GetResponse {
                key,
                contract,
                state,
            }) if *key.id() == instance => {
                let code_hash = match (with_code, contract) {
                    (true, Some(c)) => Some(c.key().encoded_code_hash()),
                    (true, None) => bail!("GET {instance} asked for code but got none"),
                    (false, _) => None,
                };
                Ok(Some(Fetched {
                    state: state.to_vec(),
                    code_hash,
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
}
