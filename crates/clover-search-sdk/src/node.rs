//! GETs through the visitor's own node, as clover-ui does (its `node.rs`, GETs
//! only): freenet-stdlib's browser `WebApi`, the URL from the embedding page's
//! location and the auth token the node injects into it. The connection opens
//! on the first search and again after it is lost; a GET that the connection or
//! the network fails is tried again (1 s, 2 s, 4 s apart).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use clover_engine::engine::Fetch;
use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractError, ContractRequest, ContractResponse, ErrorKind,
    HostResponse, RequestError, WebApi,
};
use freenet_stdlib::prelude::ContractInstanceId;
use futures::channel::oneshot;
use futures::future::{Either, select};
use futures::lock::Mutex;
use wasm_bindgen::JsValue;

const CONNECT_TIMEOUT_MS: i32 = 5_000;
/// Above the node's 60 s operation TTL, as in River and the UI.
const GET_TIMEOUT_MS: i32 = 90_000;
const GET_TRIES: u32 = 4;
const AUTH_TOKEN_INVALID: &str = "AUTH_TOKEN_INVALID";

#[derive(Clone)]
struct Failure {
    msg: String,
    retry: bool,
}

type Reply = oneshot::Sender<Result<Vec<u8>, Failure>>;

#[derive(Default)]
struct Shared {
    pending: RefCell<HashMap<ContractInstanceId, Vec<Reply>>>,
    current: Cell<u64>,
    lost: Cell<bool>,
}

impl Shared {
    fn answer(&self, id: &ContractInstanceId, r: Result<Vec<u8>, Failure>) {
        for reply in self.pending.borrow_mut().remove(id).unwrap_or_default() {
            let _ = reply.send(r.clone());
        }
    }

    fn fail_all(&self, msg: &str, retry: bool) {
        for (_, replies) in self.pending.borrow_mut().drain() {
            for reply in replies {
                let _ = reply.send(Err(Failure { msg: msg.into(), retry }));
            }
        }
    }

    fn on_result(&self, result: Result<HostResponse, ClientError>) {
        match result {
            Ok(HostResponse::ContractResponse(ContractResponse::GetResponse { key, state, .. })) => {
                self.answer(key.id(), Ok(state.as_ref().to_vec()))
            }
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound { instance_id })) => self
                .answer(&instance_id, Err(Failure { msg: "not found on the network".into(), retry: true })),
            Ok(_) => {}
            Err(e) => match e.kind() {
                ErrorKind::RequestError(RequestError::ContractError(ContractError::Get { key, cause })) => {
                    self.answer(key.id(), Err(Failure { msg: cause.to_string(), retry: true }))
                }
                // a node that never saw the contract says so as an error; the
                // network may still have it
                ErrorKind::RequestError(RequestError::ContractError(ContractError::MissingContract { key })) => {
                    self.answer(key, Err(Failure { msg: "not found on the network".into(), retry: true }))
                }
                _ => {
                    let e = e.to_string();
                    let msg = if e.contains(AUTH_TOKEN_INVALID) {
                        "the node no longer accepts this page's auth token (did it restart?); reload the page".into()
                    } else {
                        format!("the node reported: {e}")
                    };
                    self.fail_all(&msg, !e.contains(AUTH_TOKEN_INVALID));
                }
            },
        }
    }
}

#[derive(Default)]
pub struct Node {
    api: Mutex<Option<WebApi>>,
    shared: Rc<Shared>,
}

impl Fetch for Node {
    async fn get(&self, _name: &str, id: ContractInstanceId) -> Result<Vec<u8>, String> {
        let mut delay = 1_000;
        for attempt in 1..=GET_TRIES {
            match self.get_once(id).await {
                Ok(state) => return Ok(state),
                Err(f) if f.retry && attempt < GET_TRIES => {
                    sleep(delay).await;
                    delay *= 2;
                }
                Err(f) => return Err(f.msg),
            }
        }
        unreachable!("the last try returns")
    }
}

impl Node {
    async fn get_once(&self, id: ContractInstanceId) -> Result<Vec<u8>, Failure> {
        let (tx, rx) = oneshot::channel();
        {
            let mut api = self.api.lock().await;
            if api.is_none() || self.shared.lost.get() {
                *api = None;
                *api = Some(self.connect().await.map_err(|msg| Failure { msg, retry: true })?);
            }
            self.shared.pending.borrow_mut().entry(id).or_default().push(tx);
            let req = ClientRequest::ContractOp(ContractRequest::Get {
                key: id,
                return_contract_code: false,
                subscribe: false,
                blocking_subscribe: false,
            });
            if let Err(e) = api.as_mut().expect("connected").send(req).await {
                self.shared.pending.borrow_mut().remove(&id);
                self.shared.lost.set(true);
                return Err(Failure { msg: format!("sending the GET to the node failed: {e}"), retry: true });
            }
        }
        match select(rx, Box::pin(sleep(GET_TIMEOUT_MS))).await {
            Either::Left((Ok(r), _)) => r,
            Either::Left((Err(_), _)) => Err(Failure { msg: "the request was dropped".into(), retry: true }),
            Either::Right(_) => Err(Failure {
                msg: format!("no answer from the node within {} s", GET_TIMEOUT_MS / 1000),
                retry: false,
            }),
        }
    }

    async fn connect(&self) -> Result<WebApi, String> {
        let (url, host) = websocket_url()?;
        let socket =
            web_sys::WebSocket::new(&url).map_err(|_| format!("could not open a WebSocket to the node at {host}"))?;
        let conn = self.shared.current.get() + 1;
        self.shared.current.set(conn);
        self.shared.lost.set(false);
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
                if shared.current.get() == conn {
                    shared.lost.set(true);
                    shared.fail_all(&format!("lost the connection to the node ({e})"), true);
                }
            }
        };
        let api = WebApi::start(socket.clone(), on_result, on_error, move || {
            if let Some(tx) = open_tx.borrow_mut().take() {
                let _ = tx.send(true);
            }
        });
        // stdlib's onerror reads ErrorEvent fields off a plain Event and throws;
        // the close event that follows reports the failure (as River).
        socket.set_onerror(None);
        match select(open_rx, Box::pin(sleep(CONNECT_TIMEOUT_MS))).await {
            Either::Left((Ok(true), _)) => Ok(api),
            _ => {
                self.shared.lost.set(true);
                Err(format!("could not connect to the Freenet node at {host}. Is the node running?"))
            }
        }
    }
}

/// `ws[s]://<page host>/v1/contract/command?encodingProtocol=native[&authToken=…]`, and the host.
fn websocket_url() -> Result<(String, String), String> {
    let window = web_sys::window().ok_or("no window")?;
    let location = window.location();
    let host = location.host().map_err(|_| "cannot read the page's host")?;
    let scheme = match location.protocol().as_deref() {
        Ok("https:") => "wss:",
        _ => "ws:",
    };
    let mut url = format!("{scheme}//{host}/v1/contract/command?encodingProtocol=native");
    if let Some(token) = js_sys::Reflect::get(&window, &JsValue::from_str("__FREENET_AUTH_TOKEN__"))
        .ok()
        .and_then(|t| t.as_string())
    {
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
