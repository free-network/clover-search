//! GETs through the local node's WebSocket API, the way River's UI talks to
//! it: freenet-stdlib's browser `WebApi`, the URL derived from the page's own
//! location, and the auth token the node injects as
//! `window.__FREENET_AUTH_TOKEN__` (inside the sandboxed iframe the node's
//! WebSocket shim forwards the socket through the shell page).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use std::sync::LazyLock;

use clover_settings::{Request as SettingRequest, Response as SettingResponse};
use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractError, ContractRequest, ContractResponse, DelegateRequest,
    ErrorKind, HostResponse, RequestError, WebApi,
};
use freenet_stdlib::prelude::{
    ApplicationMessage, ContractInstanceId, ContractKey, DelegateContainer, DelegateKey,
    DelegateWasmAPIVersion, InboundDelegateMsg, OutboundDelegateMsg, Parameters, StateDelta,
    UpdateData,
};
use futures::channel::oneshot;
use futures::future::{Either, select};
use futures::lock::Mutex;
use wasm_bindgen::JsValue;

use crate::engine::Fetch;

/// How long to wait for the socket to open.
const CONNECT_TIMEOUT_MS: i32 = 5_000;
/// How long to wait for a GET. Above the node's 60 s operation TTL, as in River.
const GET_TIMEOUT_MS: i32 = 90_000;
/// The background reconnect's first and longest wait.
const RECONNECT_MIN_MS: i32 = 1_000;
const RECONNECT_MAX_MS: i32 = 30_000;
/// How long to wait for the settings delegate's registration and answers.
const DELEGATE_TIMEOUT_MS: i32 = 15_000;
/// Tries per GET when the connection drops or the network fails it (1 s, 2 s, … apart).
const GET_TRIES: u32 = 4;
/// What the node answers once its in-memory token map was cleared by a restart.
const AUTH_TOKEN_INVALID: &str = "AUTH_TOKEN_INVALID";

/// A GET's answer: the state, and the code hash (base58) and parameters when the
/// contract was asked for.
#[derive(Clone)]
pub struct Got {
    pub state: Vec<u8>,
    pub code: Option<(String, Vec<u8>)>,
}

/// Why a GET failed, and whether trying again may help.
#[derive(Clone)]
struct Failure {
    msg: String,
    retry: bool,
}

impl Failure {
    fn transient(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            retry: true,
        }
    }
}

type Reply = oneshot::Sender<Result<Got, Failure>>;
type StatusFn = Box<dyn Fn(bool)>;
type SettingReply = oneshot::Sender<Result<SettingResponse, String>>;
type UpdateReply = oneshot::Sender<Result<(), String>>;

static SETTINGS_KEY: LazyLock<DelegateKey> = LazyLock::new(crate::settings::delegate_key);
static LEGACY_KEYS: LazyLock<Vec<DelegateKey>> = LazyLock::new(crate::settings::legacy_keys);

#[derive(Default)]
struct Shared {
    pending: RefCell<HashMap<ContractInstanceId, Vec<Reply>>>,
    /// UPDATEs waiting for the node's answer.
    updates: RefCell<HashMap<ContractInstanceId, Vec<UpdateReply>>>,
    /// The connection the callbacks may act for; bumped on every connect.
    current: Cell<u64>,
    /// The current connection failed or closed: reconnect (in the background, and
    /// on the next request).
    lost: Cell<bool>,
    /// Settings requests waiting, by setting key (answers come in order).
    settings: RefCell<HashMap<String, Vec<SettingReply>>>,
    /// Waiting for the node to confirm the settings delegate's registration.
    register_ack: RefCell<Option<oneshot::Sender<()>>>,
    /// Connected right now (for the indicator), and who is told when it changes.
    up: Cell<bool>,
    on_status: RefCell<Option<StatusFn>>,
    /// Starts the background reconnect loop (set by [`Node::keep_connected`]).
    reconnect: RefCell<Option<Rc<dyn Fn()>>>,
}

impl Shared {
    fn set_up(&self, up: bool) {
        if self.up.replace(up) != up
            && let Some(f) = &*self.on_status.borrow()
        {
            f(up);
        }
    }
}

impl Shared {
    fn answer(&self, id: &ContractInstanceId, result: Result<Got, Failure>) {
        for reply in self.pending.borrow_mut().remove(id).unwrap_or_default() {
            // The asker may have timed out and gone; nothing to tell then.
            let _ = reply.send(result.clone());
        }
    }

    fn fail_all(&self, reason: &str, retry: bool) {
        for (_, replies) in self.pending.borrow_mut().drain() {
            for reply in replies {
                let _ = reply.send(Err(Failure {
                    msg: reason.to_owned(),
                    retry,
                }));
            }
        }
        for (_, replies) in self.updates.borrow_mut().drain() {
            for reply in replies {
                let _ = reply.send(Err(reason.to_owned()));
            }
        }
        self.fail_settings(reason);
    }

    fn answer_update(&self, id: &ContractInstanceId, result: Result<(), String>) {
        for reply in self.updates.borrow_mut().remove(id).unwrap_or_default() {
            let _ = reply.send(result.clone());
        }
    }

    /// Fail every settings request waiting (and the delegate's registration).
    fn fail_settings(&self, reason: &str) {
        for (_, replies) in self.settings.borrow_mut().drain() {
            for reply in replies {
                let _ = reply.send(Err(reason.to_owned()));
            }
        }
        // Dropped: the registration failed.
        self.register_ack.borrow_mut().take();
    }

    fn answer_setting(&self, r: SettingResponse) {
        let mut waiting = self.settings.borrow_mut();
        let Some(replies) = waiting.get_mut(r.key()) else {
            return;
        };
        let reply = replies.remove(0);
        if replies.is_empty() {
            waiting.remove(r.key());
        }
        let _ = reply.send(Ok(r));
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
            Ok(HostResponse::ContractResponse(ContractResponse::NotFound { instance_id })) => self
                .answer(
                    &instance_id,
                    Err(Failure::transient("not found on the network")),
                ),
            Ok(HostResponse::ContractResponse(ContractResponse::UpdateResponse {
                key, ..
            })) => self.answer_update(key.id(), Ok(())),
            Ok(HostResponse::DelegateResponse { key, values })
                if key == *SETTINGS_KEY || LEGACY_KEYS.contains(&key) =>
            {
                // The registration's answer carries no values (as in River).
                if values.is_empty()
                    && let Some(ack) = self.register_ack.borrow_mut().take()
                {
                    let _ = ack.send(());
                }
                for v in values {
                    if let OutboundDelegateMsg::ApplicationMessage(m) = v {
                        match SettingResponse::from_bytes(&m.payload) {
                            Ok(r) => self.answer_setting(r),
                            Err(e) => web_sys::console::warn_1(&e.into()),
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(e) => match e.kind() {
                ErrorKind::RequestError(RequestError::ContractError(ContractError::Get {
                    key,
                    cause,
                })) => self.answer(key.id(), Err(Failure::transient(cause.to_string()))),
                ErrorKind::RequestError(RequestError::ContractError(ContractError::Update {
                    key,
                    cause,
                })) => self.answer_update(key.id(), Err(format!("the node refused it: {cause}"))),
                // Only settings talk to delegates (a legacy one may be gone).
                ErrorKind::RequestError(RequestError::DelegateError(d)) => {
                    self.fail_settings(&format!("the node reported: {d}"))
                }
                // Not tied to one contract: every waiting GET is affected.
                _ => {
                    let e = e.to_string();
                    // A refused token stays refused; anything else may pass on a retry.
                    self.fail_all(&client_error(&e), !e.contains(AUTH_TOKEN_INVALID))
                }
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
    /// The connection the settings delegate was registered on.
    registered: Cell<u64>,
}

impl Fetch for Rc<Node> {
    async fn get(&self, _name: &str, id: ContractInstanceId) -> Result<Vec<u8>, String> {
        Ok(self.request(id, false).await?.state)
    }
}

impl Node {
    /// Connect now and, whenever the connection is lost, again in the background
    /// (1 s, then doubling up to 30 s between tries); `on_status` hears every change.
    pub fn keep_connected(self: &Rc<Self>, on_status: impl Fn(bool) + 'static) {
        *self.shared.on_status.borrow_mut() = Some(Box::new(on_status));
        let weak = Rc::downgrade(self);
        let running = Rc::new(Cell::new(false));
        let start: Rc<dyn Fn()> = Rc::new(move || {
            if running.replace(true) {
                return;
            }
            let (weak, running) = (weak.clone(), running.clone());
            wasm_bindgen_futures::spawn_local(async move {
                let mut delay = 0;
                loop {
                    if delay > 0 {
                        sleep(delay).await;
                    }
                    let Some(node) = weak.upgrade() else { break };
                    let mut api = node.api.lock().await;
                    if node.ensure_connected(&mut api).await.is_ok() {
                        break;
                    }
                    delay = (delay * 2).clamp(RECONNECT_MIN_MS, RECONNECT_MAX_MS);
                }
                running.set(false);
            });
        });
        *self.shared.reconnect.borrow_mut() = Some(start.clone());
        start();
    }

    /// GET `id` with its contract (code hash and parameters), for the reader.
    pub async fn get_contract(&self, id: ContractInstanceId) -> Result<Got, String> {
        let got = self.request(id, true).await?;
        match got.code {
            Some(_) => Ok(got),
            None => Err("the node returned the state without its contract".into()),
        }
    }

    /// GET `id`'s state.
    pub async fn get_state(&self, id: ContractInstanceId) -> Result<Vec<u8>, String> {
        Ok(self.request(id, false).await?.state)
    }

    /// UPDATE `key` with `delta`, once: a report must not be sent twice by a retry.
    pub async fn update(&self, key: ContractKey, delta: Vec<u8>) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut api = self.api.lock().await;
            self.ensure_connected(&mut api).await?;
            let id = *key.id();
            self.shared
                .updates
                .borrow_mut()
                .entry(id)
                .or_default()
                .push(tx);
            let request = ClientRequest::ContractOp(ContractRequest::Update {
                key,
                data: UpdateData::Delta(StateDelta::from(delta)),
            });
            if let Err(e) = self.send(&mut api, request).await {
                self.shared.updates.borrow_mut().remove(&id);
                return Err(e);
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

    /// Ask the settings delegate (DESIGN §6 "Settings"), registering it with the node
    /// first on each connection. A `Failed` answer is an error.
    pub async fn setting(&self, req: SettingRequest) -> Result<SettingResponse, String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut api = self.api.lock().await;
            self.ensure_connected(&mut api).await?;
            let conn = self.shared.current.get();
            if self.registered.get() != conn {
                let (ack_tx, ack_rx) = oneshot::channel();
                *self.shared.register_ack.borrow_mut() = Some(ack_tx);
                let register = ClientRequest::DelegateOp(DelegateRequest::RegisterDelegate {
                    delegate: DelegateContainer::Wasm(DelegateWasmAPIVersion::V1(
                        crate::settings::delegate(),
                    )),
                    // Ignored by the node, which derives the storage key itself.
                    cipher: [0; 32],
                    nonce: [0; 24],
                });
                self.send(&mut api, register).await?;
                // Requests sent before the node confirms may run before the
                // registration (freenet/river#709).
                match select(ack_rx, Box::pin(sleep(DELEGATE_TIMEOUT_MS))).await {
                    Either::Left((Ok(()), _)) => self.registered.set(conn),
                    Either::Left((Err(_), _)) => {
                        return Err("the node refused the settings delegate".into());
                    }
                    Either::Right(_) => {
                        return Err("the node did not confirm the settings delegate".into());
                    }
                }
            }
            self.send_setting(&mut api, SETTINGS_KEY.clone(), &req, tx)
                .await?;
        }
        Self::setting_answer(rx).await
    }

    /// Ask an earlier generation of the settings delegate (`settings::LEGACY_DELEGATES`),
    /// as the node still holds it from when it was current; an error if it does not.
    pub async fn legacy_setting(
        &self,
        key: &DelegateKey,
        req: SettingRequest,
    ) -> Result<SettingResponse, String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut api = self.api.lock().await;
            self.ensure_connected(&mut api).await?;
            self.send_setting(&mut api, key.clone(), &req, tx).await?;
        }
        Self::setting_answer(rx).await
    }

    async fn send_setting(
        &self,
        api: &mut Option<WebApi>,
        delegate: DelegateKey,
        req: &SettingRequest,
        tx: SettingReply,
    ) -> Result<(), String> {
        {
            let key = req.key().to_owned();
            self.shared
                .settings
                .borrow_mut()
                .entry(key)
                .or_default()
                .push(tx);
            let msg = ClientRequest::DelegateOp(DelegateRequest::ApplicationMessages {
                key: delegate,
                params: Parameters::from(Vec::<u8>::new()),
                inbound: vec![InboundDelegateMsg::ApplicationMessage(
                    ApplicationMessage::new(req.to_bytes()),
                )],
            });
            if let Err(e) = self.send(api, msg).await {
                self.shared.settings.borrow_mut().remove(req.key());
                return Err(e);
            }
        }
        Ok(())
    }

    async fn setting_answer(
        rx: oneshot::Receiver<Result<SettingResponse, String>>,
    ) -> Result<SettingResponse, String> {
        match select(rx, Box::pin(sleep(DELEGATE_TIMEOUT_MS))).await {
            Either::Left((Ok(Ok(SettingResponse::Failed { error, .. })), _)) => Err(error),
            Either::Left((Ok(result), _)) => result,
            Either::Left((Err(_), _)) => Err("the settings request was dropped".into()),
            Either::Right(_) => Err("the settings delegate did not answer".into()),
        }
    }

    async fn ensure_connected(&self, api: &mut Option<WebApi>) -> Result<(), String> {
        if api.is_none() || self.shared.lost.get() {
            // Dropping the old WebApi closes its socket.
            *api = None;
            *api = Some(self.connect().await?);
        }
        Ok(())
    }

    async fn send(
        &self,
        api: &mut Option<WebApi>,
        req: ClientRequest<'static>,
    ) -> Result<(), String> {
        let api = api.as_mut().ok_or("not connected to the node")?;
        api.send(req).await.map_err(|e| {
            self.shared.lost.set(true);
            format!("sending to the node failed: {e}")
        })
    }

    /// GET `id`, trying again (after reconnecting) when the connection drops or the
    /// network fails it; a timeout or a refused token is final.
    async fn request(&self, id: ContractInstanceId, with_code: bool) -> Result<Got, String> {
        let mut delay = RECONNECT_MIN_MS;
        for attempt in 1.. {
            match self.request_once(id, with_code).await {
                Ok(got) => return Ok(got),
                Err(f) if f.retry && attempt < GET_TRIES => {
                    web_sys::console::warn_1(
                        &format!("GET {id} failed ({}); trying again", f.msg).into(),
                    );
                    sleep(delay).await;
                    delay = (delay * 2).min(RECONNECT_MAX_MS);
                }
                Err(f) => return Err(f.msg),
            }
        }
        unreachable!()
    }

    async fn request_once(&self, id: ContractInstanceId, with_code: bool) -> Result<Got, Failure> {
        let (tx, rx) = oneshot::channel();
        {
            let mut api = self.api.lock().await;
            self.ensure_connected(&mut api)
                .await
                .map_err(Failure::transient)?;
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
                return Err(Failure::transient(format!(
                    "sending the GET to the node failed: {e}"
                )));
            }
        }
        match select(rx, Box::pin(sleep(GET_TIMEOUT_MS))).await {
            Either::Left((Ok(result), _)) => result,
            Either::Left((Err(_), _)) => Err(Failure::transient("the request was dropped")),
            Either::Right(_) => Err(Failure {
                msg: format!("no answer from the node within {} s", GET_TIMEOUT_MS / 1000),
                retry: false,
            }),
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
                    shared.set_up(false);
                    shared.fail_all(&format!("lost the connection to the node ({e})"), true);
                    let reconnect = shared.reconnect.borrow().clone();
                    if let Some(r) = reconnect {
                        r();
                    }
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
            Either::Left((Ok(true), _)) => {
                self.shared.set_up(true);
                return Ok(api);
            }
            Either::Left(_) => "closed the connection before it opened".to_owned(),
            Either::Right(_) => format!("did not answer within {} s", CONNECT_TIMEOUT_MS / 1000),
        };
        self.shared.lost.set(true);
        self.shared.set_up(false);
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
