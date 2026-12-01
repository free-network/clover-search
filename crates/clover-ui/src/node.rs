//! GETs through the local node's WebSocket API, the way River's UI talks to
//! it: freenet-stdlib's browser `WebApi`, the URL derived from the page's own
//! location, and the auth token the node injects as
//! `window.__FREENET_AUTH_TOKEN__` (inside the sandboxed iframe the node's
//! WebSocket shim forwards the socket through the shell page).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractError, ContractRequest, ContractResponse, ErrorKind,
    HostResponse, RequestError, WebApi,
};
use freenet_stdlib::prelude::ContractInstanceId;
use futures::channel::oneshot;
use futures::future::{Either, select};
use futures::lock::Mutex;
use wasm_bindgen::JsValue;

use crate::engine::Fetch;

/// How long to wait for the socket to open.
const CONNECT_TIMEOUT_MS: i32 = 5_000;
/// How long to wait for a GET. Above the node's 60 s operation TTL, as in River.
const GET_TIMEOUT_MS: i32 = 90_000;
/// What the node answers once its in-memory token map was cleared by a restart.
const AUTH_TOKEN_INVALID: &str = "AUTH_TOKEN_INVALID";

/// A GET's answer: the state, and the code hash (base58) and parameters when the
/// contract was asked for.
#[derive(Clone)]
pub struct Got {
    pub state: Vec<u8>,
    pub code: Option<(String, Vec<u8>)>,
}

type Reply = oneshot::Sender<Result<Got, String>>;

#[derive(Default)]
struct Shared {
    pending: RefCell<HashMap<ContractInstanceId, Vec<Reply>>>,
    /// The connection the callbacks may act for; bumped on every connect.
    current: Cell<u64>,
    /// The current connection failed or closed: reconnect on the next GET.
    lost: Cell<bool>,
}

impl Shared {
    fn answer(&self, id: &ContractInstanceId, result: Result<Got, String>) {
        for reply in self.pending.borrow_mut().remove(id).unwrap_or_default() {
            // The asker may have timed out and gone; nothing to tell then.
            let _ = reply.send(result.clone());
        }
    }

    fn fail_all(&self, reason: &str) {
        for (_, replies) in self.pending.borrow_mut().drain() {
            for reply in replies {
                let _ = reply.send(Err(reason.to_owned()));
            }
        }
    }

    fn on_result(&self, result: Result<HostResponse, ClientError>) {
        match result {
            Ok(HostResponse::ContractResponse(ContractResponse::GetResponse {
                key,
                contract,
                state,
            })) => self.answer(
                key.id(),
                Ok(Got {
                    state: state.as_ref().to_vec(),
                    code: contract
                        .map(|c| (c.key().encoded_code_hash(), c.params().as_ref().to_vec())),
                }),
            ),
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound { instance_id })) => {
                self.answer(&instance_id, Err("not found on the network".into()))
            }
            Ok(_) => {}
            Err(e) => match e.kind() {
                ErrorKind::RequestError(RequestError::ContractError(ContractError::Get {
                    key,
                    cause,
                })) => self.answer(key.id(), Err(cause.to_string())),
                // Not tied to one contract: every waiting GET is affected.
                _ => self.fail_all(&client_error(&e.to_string())),
            },
        }
    }
}

fn client_error(e: &str) -> String {
    if e.contains(AUTH_TOKEN_INVALID) {
        "the node no longer accepts this page's auth token (did it restart?); reload the page"
            .into()
    } else {
        format!("the node reported: {e}")
    }
}

#[derive(Default)]
pub struct Node {
    api: Mutex<Option<WebApi>>,
    shared: Rc<Shared>,
}

impl Fetch for Rc<Node> {
    async fn get(&self, _name: &str, id: ContractInstanceId) -> Result<Vec<u8>, String> {
        Ok(self.request(id, false).await?.state)
    }
}

impl Node {
    /// GET `id` with its contract (code hash and parameters), for the reader.
    pub async fn get_contract(&self, id: ContractInstanceId) -> Result<Got, String> {
        let got = self.request(id, true).await?;
        match got.code {
            Some(_) => Ok(got),
            None => Err("the node returned the state without its contract".into()),
        }
    }

    async fn request(&self, id: ContractInstanceId, with_code: bool) -> Result<Got, String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut api = self.api.lock().await;
            if api.is_none() || self.shared.lost.get() {
                // Dropping the old WebApi closes its socket.
                *api = None;
                *api = Some(self.connect().await?);
            }
            self.shared
                .pending
                .borrow_mut()
                .entry(id)
                .or_default()
                .push(tx);
            let request = ClientRequest::ContractOp(ContractRequest::Get {
                key: id,
                return_contract_code: with_code,
                subscribe: false,
                blocking_subscribe: false,
            });
            if let Err(e) = api.as_mut().unwrap().send(request).await {
                self.shared.pending.borrow_mut().remove(&id);
                self.shared.lost.set(true);
                return Err(format!("sending the GET to the node failed: {e}"));
            }
        }
        match select(rx, Box::pin(sleep(GET_TIMEOUT_MS))).await {
            Either::Left((Ok(result), _)) => result,
            Either::Left((Err(_), _)) => Err("the request was dropped".into()),
            Either::Right(_) => Err(format!(
                "no answer from the node within {} s",
                GET_TIMEOUT_MS / 1000
            )),
        }
    }
    async fn connect(&self) -> Result<WebApi, String> {
        let (url, host) = websocket_url()?;
        let socket = web_sys::WebSocket::new(&url)
            // The exception can echo the URL and its auth token: name only the host.
            .map_err(|_| format!("could not open a WebSocket to the node at {host}"))?;

        let conn = self.shared.current.get() + 1;
        self.shared.current.set(conn);
        self.shared.lost.set(false);

        // Settled by the open, or by a close before it.
        let (open_tx, open_rx) = oneshot::channel::<bool>();
        let open_tx = Rc::new(RefCell::new(Some(open_tx)));
        let on_result = {
            let shared = self.shared.clone();
            move |r| shared.on_result(r)
        };
        let on_error = {
            let shared = self.shared.clone();
            let open_tx = open_tx.clone();
            move |e: freenet_stdlib::client_api::Error| {
                if let Some(tx) = open_tx.borrow_mut().take() {
                    let _ = tx.send(false);
                }
                // A replaced socket's close must not touch the current one.
                if shared.current.get() == conn {
                    shared.lost.set(true);
                    shared.fail_all(&format!("lost the connection to the node ({e})"));
                }
            }
        };
        let api = WebApi::start(socket.clone(), on_result, on_error, move || {
            if let Some(tx) = open_tx.borrow_mut().take() {
                let _ = tx.send(true);
            }
        });
        // stdlib's onerror reads ErrorEvent fields off a plain Event and
        // throws; the close event that follows reports the failure (as River).
        socket.set_onerror(None);

        let failed = match select(open_rx, Box::pin(sleep(CONNECT_TIMEOUT_MS))).await {
            Either::Left((Ok(true), _)) => return Ok(api),
            Either::Left(_) => "closed the connection before it opened".to_owned(),
            Either::Right(_) => format!("did not answer within {} s", CONNECT_TIMEOUT_MS / 1000),
        };
        self.shared.lost.set(true);
        Err(format!(
            "could not connect to the Freenet node at {host}: it {failed}. Is the node running?"
        ))
    }
}

/// `ws[s]://<page host>/v1/contract/command?encodingProtocol=native[&authToken=…]`
/// and the host, for messages.
fn websocket_url() -> Result<(String, String), String> {
    let window = web_sys::window().ok_or("no window")?;
    let location = window.location();
    let host = location.host().map_err(|_| "cannot read the page's host")?;
    let scheme = match location.protocol().as_deref() {
        Ok("https:") => "wss:",
        _ => "ws:",
    };
    let mut url = format!("{scheme}//{host}/v1/contract/command?encodingProtocol=native");
    let token = js_sys::Reflect::get(&window, &JsValue::from_str("__FREENET_AUTH_TOKEN__"))
        .ok()
        .and_then(|t| t.as_string());
    if let Some(token) = token {
        url += &format!("&authToken={token}");
    }
    Ok((url, host))
}

pub async fn sleep(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        web_sys::window()
            .expect("window")
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms)
            .expect("setTimeout");
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}
