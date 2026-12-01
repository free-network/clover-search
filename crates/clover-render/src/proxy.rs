//! Read-only proxy between headless Chromium and the node (DESIGN.md §13).
//!
//! HTTP is forwarded unchanged except for the authority: requests carry the node's
//! `Host` (and `Origin`/`Referer`), and the node's authority in response headers is
//! replaced by the proxy's. That matters for the sandbox iframe, whose CSP names the
//! origin derived from `Host` (`default-src http://<host>`); unrewritten, it would
//! block the app's own assets loaded from the proxy origin. Bodies are not rewritten:
//! the node's shell and sandbox pages use only relative URLs and `location.origin`
//! (checked in freenet-core `server/path_handlers*` and by the live test), and app
//! content stays as written so the driver records its links verbatim.
//!
//! WebSockets (any path; the node serves `/v1|v2/contract/command`) are opened to the
//! node with the same path and query (`authToken`, `encodingProtocol`) and headers
//! (subprotocols, cookies). Node→browser messages pass unchanged. Browser→node
//! messages are decoded as `ClientRequest` exactly as the node does and filtered by
//! [`classify`]; refused requests get an error response and never reach the node.
//! Ping/pong are answered per hop by tungstenite rather than relayed; close frames are
//! relayed and end the session.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use axum::body::Body;
use freenet_stdlib::client_api::streaming::ReassemblyBuffer;
use freenet_stdlib::client_api::{
    ClientError, ClientRequest, ContractRequest, ErrorKind, HostResponse,
};
use freenet_stdlib::prelude::{ContractInstanceId, bincode};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, header};
use http_body::Body as _;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// A running proxy; dropping it without [`Proxy::shutdown`] still stops it.
pub struct Proxy {
    addr: SocketAddr,
    log: Arc<Mutex<ProxyLog>>,
    cancel: CancellationToken,
    tracker: TaskTracker,
}

/// What the page asked the node for through the proxy.
#[derive(Debug, Clone, Default)]
pub struct ProxyLog {
    /// Contract ids (base58) requested with GET or SUBSCRIBE, excluding the site itself.
    pub reads: BTreeSet<String>,
    /// Refused requests by operation name → count: `put`, `update`, `delegate`,
    /// `node_query`, `contract_other` / `other` (variants newer than this code),
    /// `stream_chunk` (a chunk nested in a chunked stream), `undecodable`.
    pub blocked: BTreeMap<String, u32>,
}

struct Shared {
    client: reqwest::Client,
    /// `host:port` of the node and of the proxy.
    node_authority: String,
    proxy_authority: String,
    site: String,
    log: Arc<Mutex<ProxyLog>>,
    cancel: CancellationToken,
    tracker: TaskTracker,
}

impl Proxy {
    /// Bind 127.0.0.1:0 and forward to `node` (base URL like "http://127.0.0.1:7509").
    /// `site` is the contract id being rendered (not logged as a read).
    pub async fn start(node: &str, site: &str) -> anyhow::Result<Proxy> {
        let uri: http::Uri = node.parse().with_context(|| format!("node URL {node:?}"))?;
        if uri.scheme_str() != Some("http") {
            bail!("node URL {node:?}: only http:// is supported");
        }
        if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
            bail!("node URL {node:?}: expected a base URL without path or query");
        }
        let node_authority = uri.authority().context("node URL has no host")?.to_string();
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("binding the proxy")?;
        let addr = listener.local_addr()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        let log = Arc::new(Mutex::new(ProxyLog::default()));
        let cancel = CancellationToken::new();
        let tracker = TaskTracker::new();
        let shared = Arc::new(Shared {
            client,
            node_authority,
            proxy_authority: addr.to_string(),
            site: site.to_owned(),
            log: log.clone(),
            cancel: cancel.clone(),
            tracker: tracker.clone(),
        });
        tracker.spawn(accept_loop(listener, shared));
        Ok(Proxy {
            addr,
            log,
            cancel,
            tracker,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Snapshot of the log so far.
    pub fn log(&self) -> ProxyLog {
        self.log.lock().expect("proxy log lock").clone()
    }

    /// Stop accepting, close every connection and wait until all tasks have ended.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        self.tracker.close();
        self.tracker.wait().await;
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let stream = tokio::select! {
            _ = shared.cancel.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                // Per-connection failures (aborted handshakes) and fd exhaustion are
                // transient; back off briefly instead of spinning.
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            },
        };
        let conn_shared = shared.clone();
        let service = hyper::service::service_fn(move |req| {
            let shared = conn_shared.clone();
            async move { Ok::<_, Infallible>(handle(shared, req).await) }
        });
        let cancel = shared.cancel.clone();
        shared.tracker.spawn(async move {
            // Chromium speaks HTTP/1.1 to plain-http origins; no h2c needed.
            let conn = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            tokio::select! {
                _ = conn => {}
                _ = cancel.cancelled() => {}
            }
        });
    }
}

async fn handle(shared: Arc<Shared>, req: Request<Incoming>) -> Response<Body> {
    let is_ws = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let result = if is_ws {
        websocket(shared, req).await
    } else {
        forward_http(&shared, req).await
    };
    result.unwrap_or_else(|err| {
        text_response(
            StatusCode::BAD_GATEWAY,
            format!("clover-render proxy: {err:#}"),
        )
    })
}

async fn forward_http(shared: &Shared, req: Request<Incoming>) -> anyhow::Result<Response<Body>> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let url = format!("http://{}{path}", shared.node_authority);
    let mut builder = shared
        .client
        .request(parts.method, url)
        .headers(upstream_headers(shared, &parts.headers, &[]));
    // An empty body stays absent, so a GET does not turn into a chunked upload.
    if !body.is_end_stream() {
        builder = builder.body(reqwest::Body::wrap(body));
    }
    let upstream = builder.send().await.context("forwarding to the node")?;
    let mut response = Response::builder().status(upstream.status());
    for (name, value) in upstream.headers() {
        if !is_hop_by_hop(name) {
            response = response.header(name, downstream_value(shared, value));
        }
    }
    Ok(response.body(Body::new(reqwest::Body::from(upstream)))?)
}

/// Headers to send to the node: the browser's, minus hop-by-hop ones, `Host` and
/// `skip`, with `Origin`/`Referer` moved to the node's authority.
fn upstream_headers(shared: &Shared, headers: &HeaderMap, skip: &[HeaderName]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if is_hop_by_hop(name) || name == header::HOST || skip.contains(name) {
            continue;
        }
        let value = if name == header::ORIGIN || name == header::REFERER {
            rewrite_value(value, &shared.proxy_authority, &shared.node_authority)
        } else {
            value.clone()
        };
        out.append(name.clone(), value);
    }
    out
}

fn downstream_value(shared: &Shared, value: &HeaderValue) -> HeaderValue {
    rewrite_value(value, &shared.node_authority, &shared.proxy_authority)
}

/// Replace `//from` with `//to` (any scheme or scheme-relative), unless the port
/// continues (`:7509` must not match `:75090`).
fn rewrite_value(value: &HeaderValue, from: &str, to: &str) -> HeaderValue {
    let Ok(text) = value.to_str() else {
        return value.clone();
    };
    let from = format!("//{from}");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(i) = rest.find(&from) {
        let after = &rest[i + from.len()..];
        out.push_str(&rest[..i]);
        if after.starts_with(|c: char| c.is_ascii_digit()) {
            out.push_str(&from);
        } else {
            out.push_str("//");
            out.push_str(to);
            changed = true;
        }
        rest = after;
    }
    if !changed {
        return value.clone();
    }
    out.push_str(rest);
    HeaderValue::try_from(out).expect("an ASCII substitution keeps a header value valid")
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn text_response(status: StatusCode, text: impl Into<String>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(text.into()))
        .expect("static response parts are valid")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Native,
    Flatbuffers,
}

/// The node's rule (freenet-core `client_events/websocket.rs`, `websocket_commands`):
/// the `encoding-protocol` header wins over the `encodingProtocol` query parameter,
/// neither means flatbuffers, and an unknown value is a 400.
fn encoding(headers: &HeaderMap, query: Option<&str>) -> Result<Encoding, String> {
    let parse = |v: &str| match v {
        "native" => Ok(Encoding::Native),
        "flatbuffers" => Ok(Encoding::Flatbuffers),
        other => Err(format!("unknown encoding protocol {other:?}")),
    };
    if let Some(value) = headers.get("encoding-protocol") {
        return parse(
            value
                .to_str()
                .map_err(|_| "invalid encoding-protocol header")?,
        );
    }
    let param = query
        .into_iter()
        .flat_map(|q| q.split('&'))
        .find_map(|pair| pair.strip_prefix("encodingProtocol="));
    param.map_or(Ok(Encoding::Flatbuffers), parse)
}

async fn websocket(
    shared: Arc<Shared>,
    mut req: Request<Incoming>,
) -> anyhow::Result<Response<Body>> {
    let Some(key) = req.headers().get(header::SEC_WEBSOCKET_KEY).cloned() else {
        return Ok(text_response(
            StatusCode::BAD_REQUEST,
            "missing Sec-WebSocket-Key",
        ));
    };
    let encoding = match encoding(req.headers(), req.uri().query()) {
        Ok(encoding) => encoding,
        Err(msg) => return Ok(text_response(StatusCode::BAD_REQUEST, msg)),
    };
    let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let mut upstream = format!("ws://{}{path}", shared.node_authority).into_client_request()?;
    // tungstenite writes its own handshake headers and refuses duplicates; extensions
    // are dropped because it cannot speak permessage-deflate.
    let handshake = [
        header::SEC_WEBSOCKET_KEY,
        header::SEC_WEBSOCKET_VERSION,
        header::SEC_WEBSOCKET_EXTENSIONS,
    ];
    upstream
        .headers_mut()
        .extend(upstream_headers(&shared, req.headers(), &handshake));
    let (node, node_response) = match tokio_tungstenite::connect_async(upstream).await {
        Ok(connected) => connected,
        // The node refused (bad token, origin, …): give the browser the same answer.
        Err(tungstenite::Error::Http(refusal)) => {
            let (parts, body) = refusal.into_parts();
            let mut response = Response::builder().status(parts.status);
            for (name, value) in &parts.headers {
                if !is_hop_by_hop(name) {
                    response = response.header(name, downstream_value(&shared, value));
                }
            }
            return Ok(response.body(Body::from(body.unwrap_or_default()))?);
        }
        Err(err) => return Err(err).context("WebSocket handshake with the node"),
    };
    let mut response = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "websocket")
        .header(
            header::SEC_WEBSOCKET_ACCEPT,
            derive_accept_key(key.as_bytes()),
        );
    if let Some(protocol) = node_response.headers().get(header::SEC_WEBSOCKET_PROTOCOL) {
        response = response.header(header::SEC_WEBSOCKET_PROTOCOL, protocol);
    }
    let on_upgrade = hyper::upgrade::on(&mut req);
    let task_shared = shared.clone();
    shared.tracker.spawn(async move {
        let Ok(upgraded) = on_upgrade.await else {
            return;
        };
        let browser =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
        tokio::select! {
            _ = relay(&task_shared, encoding, browser, node) => {}
            _ = task_shared.cancel.cancelled() => {}
        }
    });
    Ok(response.body(Body::empty())?)
}

async fn relay<B, N>(
    shared: &Shared,
    encoding: Encoding,
    browser: WebSocketStream<B>,
    node: WebSocketStream<N>,
) where
    B: AsyncRead + AsyncWrite + Unpin,
    N: AsyncRead + AsyncWrite + Unpin,
{
    let (mut to_browser, mut from_browser) = browser.split();
    let (mut to_node, mut from_node) = node.split();
    let mut filter = Filter {
        encoding,
        site: &shared.site,
        chunks: ReassemblyBuffer::new(),
    };
    loop {
        tokio::select! {
            msg = from_browser.next() => {
                let Some(Ok(msg)) = msg else { break };
                let sent = match msg {
                    Message::Close(frame) => {
                        let _ = to_node.send(Message::Close(frame)).await;
                        break;
                    }
                    Message::Binary(_) | Message::Text(_) => match filter.check(&msg, &shared.log) {
                        Action::Forward(msg) => to_node.send(msg).await,
                        Action::Reply(msg) => to_browser.send(msg).await,
                        Action::Nothing => Ok(()),
                    },
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => Ok(()),
                };
                if sent.is_err() {
                    break;
                }
            }
            msg = from_node.next() => {
                let Some(Ok(msg)) = msg else { break };
                let sent = match msg {
                    Message::Close(frame) => {
                        let _ = to_browser.send(Message::Close(frame)).await;
                        break;
                    }
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => Ok(()),
                    msg => to_browser.send(msg).await,
                };
                if sent.is_err() {
                    break;
                }
            }
        }
    }
    let _ = to_browser.close().await;
    let _ = to_node.close().await;
}

enum Action {
    Forward(Message),
    Reply(Message),
    Nothing,
}

/// Per-connection request filter.
struct Filter<'a> {
    encoding: Encoding,
    site: &'a str,
    /// Large requests (> 512 KiB) arrive as `StreamChunk`s, which the node reassembles
    /// before acting on them. We reassemble too (same buffer and bounds as the node)
    /// and judge the whole request: chunks are never forwarded on their own, and an
    /// allowed reassembled request is forwarded as one message. A malformed chunk
    /// sequence is dropped as undecodable.
    chunks: ReassemblyBuffer,
}

impl Filter<'_> {
    fn check(&mut self, msg: &Message, log: &Mutex<ProxyLog>) -> Action {
        let bytes: &[u8] = match msg {
            Message::Binary(b) => b,
            // The node decodes text frames as their UTF-8 bytes, so do we.
            Message::Text(t) => t.as_bytes(),
            _ => unreachable!("relay passes only data frames"),
        };
        let Some(req) = self.decode(bytes) else {
            return self.refuse(log, "undecodable");
        };
        let (req, forward) = match req {
            ClientRequest::StreamChunk {
                stream_id,
                index,
                total,
                data,
            } => match self.chunks.receive_chunk(stream_id, index, total, data) {
                Ok(None) => return Action::Nothing,
                Err(_) => return self.refuse(log, "undecodable"),
                Ok(Some(whole)) => match self.decode(&whole) {
                    Some(req) => (req, Message::Binary(whole.into())),
                    None => return self.refuse(log, "undecodable"),
                },
            },
            req => (req, msg.clone()),
        };
        match classify(&req) {
            Ok(read) => {
                if let Some(id) = read.map(ContractInstanceId::encode)
                    && id != self.site
                {
                    log.lock().expect("proxy log lock").reads.insert(id);
                }
                Action::Forward(forward)
            }
            Err(op) => self.refuse(log, op),
        }
    }

    /// Decode like the node's `decode_client_request`.
    fn decode(&self, bytes: &[u8]) -> Option<ClientRequest<'static>> {
        match self.encoding {
            Encoding::Native => bincode::deserialize::<ClientRequest>(bytes)
                .ok()
                .map(ClientRequest::into_owned),
            Encoding::Flatbuffers => ClientRequest::try_decode_fbs(bytes)
                .ok()
                .map(ClientRequest::into_owned),
        }
    }

    /// Count a refusal; answer with an error unless the message was undecodable (the
    /// node would answer those too, but nothing in the page can act on it).
    fn refuse(&self, log: &Mutex<ProxyLog>, op: &str) -> Action {
        *log.lock()
            .expect("proxy log lock")
            .blocked
            .entry(op.to_owned())
            .or_default() += 1;
        if op == "undecodable" {
            return Action::Nothing;
        }
        let error: ClientError = ErrorKind::OperationError {
            cause: format!("{op} refused: this node is read-only for rendering").into(),
        }
        .into();
        Action::Reply(Message::Binary(error_bytes(self.encoding, error).into()))
    }
}

/// Which requests may reach the node: `Ok(Some(id))` a read of contract `id`,
/// `Ok(None)` a session request, `Err(op)` refused.
///
/// Allowed besides GET/SUBSCRIBE (subscribing only reads updates): `Authenticate`
/// (binds the connection to an app token; apps may send it before their first GET),
/// `Disconnect` and `Close` (end the session). Refused: PUT/UPDATE (writes), delegate
/// operations (run code holding secrets, may sign or write), node queries (expose our
/// node's peers and hosting, which must not end up in an index), and anything newer
/// than this code (fail closed).
fn classify<'r>(
    req: &'r ClientRequest<'_>,
) -> Result<Option<&'r ContractInstanceId>, &'static str> {
    match req {
        ClientRequest::ContractOp(
            ContractRequest::Get { key, .. } | ContractRequest::Subscribe { key, .. },
        ) => Ok(Some(key)),
        ClientRequest::ContractOp(ContractRequest::Put { .. }) => Err("put"),
        ClientRequest::ContractOp(ContractRequest::Update { .. }) => Err("update"),
        ClientRequest::ContractOp(_) => Err("contract_other"),
        ClientRequest::DelegateOp(_) => Err("delegate"),
        ClientRequest::NodeQueries(_) => Err("node_query"),
        ClientRequest::Authenticate { .. }
        | ClientRequest::Disconnect { .. }
        | ClientRequest::Close => Ok(None),
        // Only reachable inside a reassembled stream: the node would not recurse.
        ClientRequest::StreamChunk { .. } => Err("stream_chunk"),
        _ => Err("other"),
    }
}

/// An error response as the node encodes one for this connection's protocol.
fn error_bytes(encoding: Encoding, error: ClientError) -> Vec<u8> {
    match encoding {
        Encoding::Native => bincode::serialize(&Err::<HostResponse, ClientError>(error))
            .expect("bincode encodes a ClientError"),
        Encoding::Flatbuffers => fbs_error(&error.to_string()),
    }
}

/// A flatbuffers `HostResponse` of type `Error` (5) with `Error { msg }`. Built by
/// hand like the node's `encode_client_error_fbs`: stdlib 0.12.2's
/// `ClientError::into_fbs_bytes` tags it `Ok` (4), so clients would ignore it.
fn fbs_error(msg: &str) -> Vec<u8> {
    const HOST_RESPONSE_TYPE_ERROR: u8 = 5;
    let mut fbb = flatbuffers::FlatBufferBuilder::new();
    let msg = fbb.create_string(msg);
    let err_start = fbb.start_table();
    fbb.push_slot_always::<flatbuffers::WIPOffset<_>>(4, msg); // Error::VT_MSG
    let err = fbb.end_table(err_start);
    let resp_start = fbb.start_table();
    fbb.push_slot::<u8>(4, HOST_RESPONSE_TYPE_ERROR, 0); // HostResponse::VT_RESPONSE_TYPE
    fbb.push_slot_always::<flatbuffers::WIPOffset<_>>(6, err); // HostResponse::VT_RESPONSE
    let resp = fbb.end_table(resp_start);
    fbb.finish(resp, None);
    fbb.finished_data().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Request as AxumRequest;
    use freenet_stdlib::client_api::streaming::chunk_request;
    use freenet_stdlib::prelude::{CodeHash, ContractKey, State, UpdateData};
    use tokio::net::TcpStream;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio_tungstenite::MaybeTlsStream;

    type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

    const SITE: [u8; 32] = [7; 32];
    const WAIT: Duration = Duration::from_secs(5);

    struct FakeNode {
        addr: SocketAddr,
        /// URI and headers of each WebSocket handshake.
        upgrades: UnboundedReceiver<(String, HeaderMap)>,
        /// Data messages received on any WebSocket (each is echoed back).
        received: UnboundedReceiver<Message>,
    }

    /// An axum server standing in for the node: `/echo` describes the request it got,
    /// every other path is a recording echo WebSocket.
    async fn fake_node() -> FakeNode {
        let (upgrade_tx, upgrades) = unbounded_channel();
        let (message_tx, received) = unbounded_channel();
        let app = axum::Router::new()
            .route("/echo", axum::routing::any(echo))
            .fallback(move |req| ws_recorder(req, upgrade_tx.clone(), message_tx.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeNode {
            addr,
            upgrades,
            received,
        }
    }

    async fn echo(method: http::Method, headers: HeaderMap, body: String) -> Response<Body> {
        let host = headers[header::HOST].to_str().unwrap().to_owned();
        let origin = headers
            .get(header::ORIGIN)
            .map_or("-", |v| v.to_str().unwrap());
        Response::builder()
            .header(header::LOCATION, format!("http://{host}/next"))
            .header(
                header::CONTENT_SECURITY_POLICY,
                format!("default-src http://{host} 'self'"),
            )
            .body(Body::from(format!(
                "{method} host={host} origin={origin} body={body}"
            )))
            .unwrap()
    }

    async fn ws_recorder(
        mut req: AxumRequest,
        upgrades: UnboundedSender<(String, HeaderMap)>,
        messages: UnboundedSender<Message>,
    ) -> Response<Body> {
        let key = req.headers()[header::SEC_WEBSOCKET_KEY].clone();
        let protocol = req.headers().get(header::SEC_WEBSOCKET_PROTOCOL).cloned();
        upgrades
            .send((req.uri().to_string(), req.headers().clone()))
            .unwrap();
        let on_upgrade = hyper::upgrade::on(&mut req);
        tokio::spawn(async move {
            let upgraded = on_upgrade.await.unwrap();
            let mut ws =
                WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None).await;
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_binary() || msg.is_text() {
                    messages.send(msg.clone()).unwrap();
                    ws.send(msg).await.unwrap();
                }
            }
        });
        let mut response = Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(
                header::SEC_WEBSOCKET_ACCEPT,
                derive_accept_key(key.as_bytes()),
            );
        if let Some(protocol) = protocol {
            response = response.header(header::SEC_WEBSOCKET_PROTOCOL, protocol);
        }
        response.body(Body::empty()).unwrap()
    }

    /// Open `/v1/contract/command{query}` as a browser on the proxy origin would,
    /// offering `protocol` and checking that the upstream's choice comes back.
    async fn connect(
        proxy: &Proxy,
        query: &str,
        protocol: Option<&'static str>,
    ) -> Result<Ws, tungstenite::Error> {
        let mut req = format!("ws://{}/v1/contract/command{query}", proxy.addr())
            .into_client_request()
            .unwrap();
        let headers = req.headers_mut();
        headers.insert(
            header::ORIGIN,
            format!("http://{}", proxy.addr()).parse().unwrap(),
        );
        if let Some(protocol) = protocol {
            headers.insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static(protocol),
            );
        }
        let (ws, response) = tokio_tungstenite::connect_async(req).await?;
        let chosen = response.headers().get(header::SEC_WEBSOCKET_PROTOCOL);
        assert_eq!(chosen.map(|v| v.to_str().unwrap()), protocol);
        Ok(ws)
    }

    async fn next_data(ws: &mut Ws) -> Message {
        loop {
            let msg = tokio::time::timeout(WAIT, ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if msg.is_binary() || msg.is_text() {
                return msg;
            }
        }
    }

    async fn recv<T>(rx: &mut UnboundedReceiver<T>) -> T {
        tokio::time::timeout(WAIT, rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn native(req: &ClientRequest) -> Message {
        Message::Binary(bincode::serialize(req).unwrap().into())
    }

    fn get(id: [u8; 32]) -> ClientRequest<'static> {
        ContractRequest::Get {
            key: ContractInstanceId::new(id),
            return_contract_code: false,
            subscribe: false,
            blocking_subscribe: false,
        }
        .into()
    }

    fn update(len: usize) -> ClientRequest<'static> {
        ContractRequest::Update {
            key: ContractKey::from_id_and_code(
                ContractInstanceId::new([2; 32]),
                CodeHash::new([3; 32]),
            ),
            data: UpdateData::State(State::from(vec![1; len])),
        }
        .into()
    }

    fn id(bytes: [u8; 32]) -> String {
        ContractInstanceId::new(bytes).encode()
    }

    fn assert_native_error(msg: &Message) {
        let reply: Result<HostResponse, ClientError> =
            bincode::deserialize(&msg.clone().into_data()).unwrap();
        let err = reply.unwrap_err();
        assert!(err.to_string().contains("refused"), "{err}");
    }

    #[tokio::test]
    async fn forwards_http_with_node_authority() {
        let node = fake_node().await;
        let proxy = Proxy::start(&format!("http://{}", node.addr), &id(SITE))
            .await
            .unwrap();
        let (p, n) = (proxy.addr(), node.addr);
        let response = reqwest::Client::new()
            .post(format!("http://{p}/echo?x=1"))
            .header(header::ORIGIN, format!("http://{p}"))
            .body("hello")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("http://{p}/next").as_str()
        );
        assert_eq!(
            response.headers()[header::CONTENT_SECURITY_POLICY],
            format!("default-src http://{p} 'self'").as_str()
        );
        assert_eq!(
            response.text().await.unwrap(),
            format!("POST host={n} origin=http://{n} body=hello")
        );
        proxy.shutdown().await;
    }

    #[tokio::test]
    async fn filters_native_websocket_requests() {
        let mut node = fake_node().await;
        let proxy = Proxy::start(&format!("http://{}", node.addr), &id(SITE))
            .await
            .unwrap();
        let mut ws = connect(
            &proxy,
            "?encodingProtocol=native&authToken=tok",
            Some("test-proto"),
        )
        .await
        .unwrap();
        let (uri, headers) = recv(&mut node.upgrades).await;
        assert_eq!(
            uri,
            "/v1/contract/command?encodingProtocol=native&authToken=tok"
        );
        assert_eq!(
            headers[header::ORIGIN],
            format!("http://{}", node.addr).as_str()
        );

        // Reads pass and are logged, except the site itself.
        for read in [get([1; 32]), get(SITE)] {
            ws.send(native(&read)).await.unwrap();
            assert_eq!(recv(&mut node.received).await, native(&read));
            assert_eq!(next_data(&mut ws).await, native(&read));
        }

        // A write is answered by the proxy and never forwarded.
        ws.send(native(&update(3))).await.unwrap();
        assert_native_error(&next_data(&mut ws).await);

        // Garbage is dropped silently.
        ws.send(Message::Binary(vec![0xff; 9].into()))
            .await
            .unwrap();

        // Chunked requests are judged whole: a chunked write is refused once, a
        // chunked read is forwarded reassembled.
        let big_update = bincode::serialize(&update(600 * 1024)).unwrap();
        let chunks = chunk_request(big_update, 1);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            ws.send(native(chunk)).await.unwrap();
        }
        assert_native_error(&next_data(&mut ws).await);
        let get4 = bincode::serialize(&get([4; 32])).unwrap();
        for chunk in &chunk_request(get4, 2) {
            ws.send(native(chunk)).await.unwrap();
        }
        assert_eq!(recv(&mut node.received).await, native(&get([4; 32])));
        assert_eq!(next_data(&mut ws).await, native(&get([4; 32])));

        // Text frames are decoded like binary ones (the node accepts both).
        ws.send(Message::Text("not a request".into()))
            .await
            .unwrap();

        // Nothing refused reached the node: the next thing it sees is this read.
        ws.send(native(&get([5; 32]))).await.unwrap();
        assert_eq!(recv(&mut node.received).await, native(&get([5; 32])));
        next_data(&mut ws).await;

        let log = proxy.log();
        assert_eq!(
            log.reads,
            BTreeSet::from([id([1; 32]), id([4; 32]), id([5; 32])])
        );
        assert_eq!(
            log.blocked,
            BTreeMap::from([("update".into(), 2), ("undecodable".into(), 2)])
        );

        proxy.shutdown().await;
        let end = tokio::time::timeout(WAIT, ws.next()).await.unwrap();
        assert!(
            !matches!(end, Some(Ok(Message::Binary(_) | Message::Text(_)))),
            "{end:?}"
        );
    }

    /// stdlib 0.12.2 has no flatbuffers encoder for requests, so this covers only the
    /// default encoding and undecodable input; GET/UPDATE filtering is shared code.
    #[tokio::test]
    async fn flatbuffers_is_the_default_encoding() {
        let mut node = fake_node().await;
        let proxy = Proxy::start(&format!("http://{}", node.addr), &id(SITE))
            .await
            .unwrap();
        let mut ws = connect(&proxy, "?authToken=tok", Some("test-proto"))
            .await
            .unwrap();
        recv(&mut node.upgrades).await;
        // Native bytes mean nothing to a flatbuffers connection.
        ws.send(native(&get([1; 32]))).await.unwrap();
        tokio::time::timeout(WAIT, async {
            while proxy.log().blocked.get("undecodable") != Some(&1) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(node.received.try_recv().is_err());
        assert!(proxy.log().reads.is_empty());

        let bad = connect(&proxy, "?encodingProtocol=json", None)
            .await
            .unwrap_err();
        assert!(
            matches!(bad, tungstenite::Error::Http(r) if r.status() == StatusCode::BAD_REQUEST)
        );
        proxy.shutdown().await;
    }

    #[test]
    fn fbs_error_is_tagged_error() {
        let bytes = fbs_error("nope");
        // SAFETY: `fbs_error` wrote a root table whose slot 4 is a u8.
        let response_type =
            unsafe { flatbuffers::root_unchecked::<flatbuffers::Table>(&bytes).get::<u8>(4, None) };
        assert_eq!(response_type, Some(5));
    }

    #[test]
    fn rewrites_authority_only_on_port_boundary() {
        let value = HeaderValue::from_static("a http://h:75 ws://h:75/x http://h:750 //h:75");
        assert_eq!(
            rewrite_value(&value, "h:75", "p:1"),
            "a http://p:1 ws://p:1/x http://h:750 //p:1"
        );
    }

    #[test]
    fn encoding_follows_the_node() {
        let mut headers = HeaderMap::new();
        assert_eq!(encoding(&headers, None), Ok(Encoding::Flatbuffers));
        assert_eq!(
            encoding(&headers, Some("a=b&encodingProtocol=native")),
            Ok(Encoding::Native)
        );
        assert!(encoding(&headers, Some("encodingProtocol=json")).is_err());
        headers.insert("encoding-protocol", HeaderValue::from_static("flatbuffers"));
        assert_eq!(
            encoding(&headers, Some("encodingProtocol=native")),
            Ok(Encoding::Flatbuffers)
        );
    }

    #[tokio::test]
    #[ignore = "needs the local node at http://127.0.0.1:7509"]
    async fn live_node_gateway() {
        let site = "933fpshxJ83kA3CAPRqLqqPJge1bbdbZtqLwDAfZsEvN";
        let proxy = Proxy::start("http://127.0.0.1:7509", site).await.unwrap();
        let shell = format!("http://{}/v1/contract/web/{site}/", proxy.addr());
        let client = reqwest::Client::new();
        // The shell (top-level document) and the sandboxed app document.
        for (url, dest) in [
            (shell.clone(), "document"),
            (format!("{shell}?__sandbox=1"), "iframe"),
        ] {
            let response = client
                .get(&url)
                .header("sec-fetch-dest", dest)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{url}");
            for value in response.headers().values() {
                assert!(
                    !value.to_str().unwrap_or_default().contains(":7509"),
                    "{url}: {value:?}"
                );
            }
            let html = response.text().await.unwrap();
            assert!(
                html.contains("<html") || html.contains("<!DOCTYPE"),
                "{url}"
            );
            for node in ["127.0.0.1:7509", "localhost:7509", "[::1]:7509"] {
                assert!(!html.contains(node), "{url} embeds {node}");
            }
        }
        // The node accepts the WebSocket handshake with the rewritten Origin, and a
        // write is answered by the proxy.
        let mut ws = connect(&proxy, "?encodingProtocol=native", None)
            .await
            .unwrap();
        ws.send(native(&update(3))).await.unwrap();
        assert_native_error(&next_data(&mut ws).await);
        assert_eq!(proxy.log().blocked, BTreeMap::from([("update".into(), 1)]));
        proxy.shutdown().await;
    }
}
