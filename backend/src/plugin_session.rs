//! Plugin-scoped reverse connections. Guests choose a session, while the host
//! owns credentials, sockets and request bodies for their entire lifetime.

use crate::{KeyStore, Store, protocol::Protocol, server::AppState};
use axum::{
    body::Bytes,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use lease::SessionLeaseV1;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    time::timeout,
};

mod lease;

const STORAGE_UNAVAILABLE: &str = "session_storage_unavailable";
const PROTOCOL: &str = "sepia-session-v1";
const CHUNK: usize = 32 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST: u8 = 2;
const DATA: u8 = 3;
const END: u8 = 4;
const RESPONSE: u8 = 5;
const RESPONSE_DATA: u8 = 6;
const COMPLETE: u8 = 7;
const ERROR: u8 = 8;
const CANCEL: u8 = 9;

fn frame(kind: u8, id: u64, data: &[u8]) -> Bytes {
    let mut buffer = Vec::with_capacity(data.len() + 9);
    buffer.push(kind);
    buffer.extend_from_slice(&id.to_be_bytes());
    buffer.extend_from_slice(data);
    buffer.into()
}

fn decode(bytes: Bytes) -> Result<(u8, u64, Bytes), ()> {
    if !(9..=CHUNK + 9).contains(&bytes.len()) {
        return Err(());
    }
    Ok((
        bytes[0],
        u64::from_be_bytes(bytes[1..9].try_into().unwrap()),
        bytes.slice(9..),
    ))
}

#[derive(Deserialize)]
struct Hello {
    version: u8,
    max_concurrency: usize,
    max_request_bytes: usize,
}

#[derive(Deserialize)]
struct ResponseHead {
    status: u16,
    #[serde(default)]
    header: HashMap<String, Vec<String>>,
}

#[derive(Debug)]
enum Part {
    Head(u16, HeaderMap),
    Data(Bytes),
    End,
    Error(&'static str),
}

fn head(data: &[u8]) -> Result<Part, ()> {
    let value: ResponseHead = serde_json::from_slice(data).map_err(|_| ())?;
    if !matches!(value.status, 200..=299 | 400..=599) {
        return Err(());
    }
    let mut headers = HeaderMap::new();
    for key in [
        "content-type",
        "cache-control",
        "retry-after",
        "request-id",
        "x-request-id",
    ] {
        if let Some(values) = value.header.get(key) {
            for v in values {
                headers.append(key, v.parse().map_err(|_| ())?);
            }
        }
    }
    Ok(Part::Head(value.status, headers))
}

struct Job {
    meta: Vec<u8>,
    body: Vec<u8>,
    tx: mpsc::Sender<Part>,
    _slot: OwnedSemaphorePermit,
}

struct Replies {
    rx: mpsc::Receiver<Part>,
    cancelled: Arc<Notify>,
}
impl Drop for Replies {
    fn drop(&mut self) {
        self.rx.close();
        self.cancelled.notify_one();
    }
}
impl Replies {
    async fn next(&mut self) -> Result<Part, &'static str> {
        match self.rx.recv().await {
            None => Err("session disconnected"),
            Some(Part::Error(reason)) => Err(reason),
            Some(part) => Ok(part),
        }
    }
}

struct Peer {
    jobs: mpsc::Sender<Job>,
    slots: Arc<Semaphore>,
    cancelled: Arc<Notify>,
    stop: watch::Sender<bool>,
    connected_at: String,
    latency: AtomicU64,
    max: usize,
    limit: usize,
}
impl Peer {
    fn new(max: usize, limit: usize) -> (Arc<Self>, mpsc::Receiver<Job>) {
        let (jobs, rx) = mpsc::channel(max);
        (
            Arc::new(Self {
                jobs,
                slots: Arc::new(Semaphore::new(max)),
                cancelled: Arc::default(),
                stop: watch::channel(false).0,
                connected_at: chrono::Utc::now().to_rfc3339(),
                latency: AtomicU64::new(u64::MAX),
                max,
                limit,
            }),
            rx,
        )
    }

    async fn fetch(
        &self,
        meta: Value,
        body: Vec<u8>,
        budget: Duration,
        stream: bool,
    ) -> Result<reqwest::Response, String> {
        if body.len() > self.limit {
            return Err("session request too large".into());
        }
        let meta = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
        if meta.len() > 16 * 1024 {
            return Err("session metadata too large".into());
        }
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "session busy")?;
        let (tx, rx) = mpsc::channel(32);
        let mut replies = Replies {
            rx,
            cancelled: self.cancelled.clone(),
        };
        self.jobs
            .try_send(Job {
                meta,
                body,
                tx,
                _slot: slot,
            })
            .map_err(|_| "session unavailable")?;
        let deadline = tokio::time::Instant::now() + budget;
        let Part::Head(status, headers) = timeout(budget, replies.next())
            .await
            .map_err(|_| "session header timeout")??
        else {
            return Err("session missing response headers".into());
        };
        let chunks = async_stream::stream! {
            loop {
                let part = if stream && status < 300 {
                    replies.next().await
                } else {
                    tokio::time::timeout_at(deadline, replies.next()).await.unwrap_or(Err("session response timeout"))
                };
                match part {
                    Ok(Part::End) => break,
                    Ok(Part::Data(data)) => yield Ok(data),
                    Err(e) => { yield Err(std::io::Error::other(e)); break; }
                    _ => { yield Err(std::io::Error::other("invalid session response")); break; }
                }
            }
        };
        let mut response = http::Response::new(reqwest::Body::wrap_stream(chunks));
        *response.status_mut() = StatusCode::from_u16(status).map_err(|e| e.to_string())?;
        *response.headers_mut() = headers;
        Ok(response.into())
    }
}

async fn send(socket: &mut WebSocket, message: Message) -> Result<(), ()> {
    timeout(IO_TIMEOUT, socket.send(message))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

struct Pending {
    tx: mpsc::Sender<Part>,
    started: bool,
    _slot: OwnedSemaphorePermit,
}

// Assign ids in actual send order. Interleave upload chunks with reads and
// cancellation so a large prompt can't starve an unrelated streaming reply.
async fn serve(
    socket: &mut WebSocket,
    peer: &Peer,
    mut jobs: mpsc::Receiver<Job>,
) -> Result<(), ()> {
    let mut active = HashMap::<u64, Pending>::new();
    let mut last = 0u64;
    let mut upload: Option<(Vec<u8>, usize)> = None;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ping: Option<(Bytes, Instant)> = None;
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if ping.is_some() { return Err(()); }
                let nonce = Bytes::copy_from_slice(&rand::random::<[u8; 8]>());
                send(socket, Message::Ping(nonce.clone())).await?;
                ping = Some((nonce, Instant::now()));
            }
            _ = peer.cancelled.notified() => {
                let dropped: Vec<_> = active.iter().filter_map(|(&id, pending)| pending.tx.is_closed().then_some(id)).collect();
                for id in dropped {
                    active.remove(&id);
                    if id == last { upload = None; }
                    send(socket, Message::Binary(frame(CANCEL, id, &[]))).await?;
                }
            }
            Some(job) = jobs.recv(), if upload.is_none() => {
                if job.tx.is_closed() { continue; }
                last = last.checked_add(1).ok_or(())?;
                send(socket, Message::Binary(frame(REQUEST, last, &job.meta))).await?;
                active.insert(last, Pending { tx: job.tx, started: false, _slot: job._slot });
                upload = Some((job.body, 0));
            }
            _ = std::future::ready(()), if upload.is_some() => {
                let (body, offset) = upload.as_mut().unwrap();
                if *offset == body.len() {
                    upload = None;
                    send(socket, Message::Binary(frame(END, last, &[]))).await?;
                } else {
                    let end = (*offset + CHUNK).min(body.len());
                    send(socket, Message::Binary(frame(DATA, last, &body[*offset..end]))).await?;
                    *offset = end;
                }
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Ping(_))) => (),
                Some(Ok(Message::Pong(nonce))) => {
                    if let Some((expected, start)) = &ping && expected == &nonce {
                        peer.latency.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
                        ping = None;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let (kind, id, data) = decode(bytes)?;
                    if id == 0 || id > last { return Err(()); }
                    let Some(pending) = active.get_mut(&id) else { continue; }; // late, cancelled
                    let part = match kind {
                        RESPONSE if !pending.started && (id != last || upload.is_none()) => {
                            pending.started = true;
                            head(&data)?
                        }
                        RESPONSE_DATA if pending.started && !data.is_empty() => Part::Data(data),
                        COMPLETE if pending.started && data.is_empty() => Part::End,
                        ERROR => Part::Error(match data.as_ref() {
                            b"deadline" => "session upstream timeout",
                            b"local_authentication" => "local gateway authentication failed",
                            b"invalid_models" => "invalid local model list",
                            _ => "local gateway request failed",
                        }),
                        _ => return Err(()),
                    };
                    let done = matches!(part, Part::End | Part::Error(_));
                    // A stalled consumer may lose its own stream, never the whole socket.
                    let stalled = !matches!(timeout(Duration::from_secs(1), pending.tx.send(part)).await, Ok(Ok(())));
                    if done || stalled {
                        active.remove(&id);
                        if id == last { upload = None; }
                        if stalled && !done { send(socket, Message::Binary(frame(CANCEL, id, &[]))).await?; }
                    }
                }
                _ => return Err(()),
            }
        }
    }
}

/// One hub per enabled installation. No connection or authentication state is
/// shared by different plugins, gateway instances or replacement packages.
pub(crate) struct Hub {
    pub sha256: String,
    pub rpc: Mutex<()>,
    peers: Mutex<HashMap<String, Arc<Peer>>>,
    credentials: Mutex<()>,
    handshakes: Arc<Semaphore>,
}
impl Hub {
    pub fn new(sha256: String) -> Self {
        Self {
            sha256,
            rpc: Mutex::new(()),
            peers: Mutex::default(),
            credentials: Mutex::new(()),
            handshakes: Arc::new(Semaphore::new(32)),
        }
    }
    pub async fn close(&self) {
        for (_, peer) in self.peers.lock().await.drain() {
            peer.stop.send_replace(true);
        }
    }
    pub async fn capability(
        &self,
        store: &Store,
        keys: &KeyStore,
        plugin: &str,
        op: &str,
        payload: Value,
        write: bool,
    ) -> Result<Value, String> {
        if op == "session.list" {
            let peers = self.peers.lock().await;
            let sessions: Vec<_> = peers.iter().map(|(id,p)| {
                let latency = p.latency.load(Ordering::Relaxed);
                json!({"id":id,"connected_at":p.connected_at,"latency_ms":(latency != u64::MAX).then_some(latency),
                    "max_concurrency":p.max,"in_flight":p.max-p.slots.available_permits()})
            }).collect();
            return Ok(json!({"sessions":sessions}));
        }
        if !write {
            return Err("session credentials require writable admin RPC".into());
        }
        let id = payload["id"]
            .as_str()
            .filter(|s| is_hex(s, 32))
            .ok_or("invalid session id")?;
        let key = format!("session:{id}");
        let _guard = self.credentials.lock().await;
        let out = match op {
            "session.issue" => {
                let token = format!("{id}.{}", hex::encode(rand::random::<[u8; 32]>()));
                let lease = SessionLeaseV1::issue(Utc::now(), payload.get("ttl_seconds"), &token)?;
                let saved = serde_json::to_string(&lease).map_err(|_| STORAGE_UNAVAILABLE)?;
                let (nonce, secret) = keys.encrypt(&saved).map_err(|_| STORAGE_UNAVAILABLE)?;
                store
                    .plugin_secret_set(plugin, &key, &nonce, &secret)
                    .await
                    .map_err(|_| STORAGE_UNAVAILABLE)?;
                json!({"token":token, "expires_at":lease.expires_at})
            }
            "session.revoke" => {
                store
                    .plugin_secret_delete(plugin, &key)
                    .await
                    .map_err(|_| STORAGE_UNAVAILABLE)?;
                json!({})
            }
            _ => return Err("unknown session capability".into()),
        };
        if let Some(peer) = self.peers.lock().await.remove(id) {
            peer.stop.send_replace(true);
        }
        Ok(out)
    }

    async fn register(
        self: &Arc<Self>,
        state: &AppState,
        plugin: &str,
        id: &str,
        token: &str,
        peer: &Arc<Peer>,
        now: impl Fn() -> DateTime<Utc>,
    ) -> Result<(), AuthError> {
        // An upgrade may finish after revocation, rotation or a plugin reload.
        let runtime = state.plugins.read().await;
        if !runtime
            .sessions
            .get(plugin)
            .is_some_and(|current| Arc::ptr_eq(current, self))
        {
            return Err(AuthError::Denied);
        }
        let _activity = state
            .maintenance()
            .try_activity()
            .ok_or(AuthError::Unavailable)?;
        let _guard = self.credentials.lock().await;
        let lease = authenticated(state, plugin, id, token, &now).await?;
        let mut peers = self.peers.lock().await;
        if !lease.is_current(now()) || peers.contains_key(id) {
            return Err(AuthError::Denied);
        }
        peers.insert(id.to_owned(), peer.clone());
        Ok(())
    }

    async fn disconnect(&self, id: &str, peer: &Arc<Peer>) {
        let mut peers = self.peers.lock().await;
        if peers.get(id).is_some_and(|p| Arc::ptr_eq(p, peer)) {
            peers.remove(id);
        }
    }

    pub async fn request(
        &self,
        id: &str,
        protocol: Option<Protocol>,
        body: Option<Value>,
        headers: &[(String, String)],
        budget: Duration,
        stream: bool,
    ) -> Result<reqwest::Response, String> {
        let peer = self
            .peers
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("session offline")?;
        let path = match protocol {
            None => "/v1/models",
            Some(Protocol::OpenAI) => "/v1/chat/completions",
            Some(Protocol::OpenAIResponses) => "/v1/responses",
            Some(Protocol::Anthropic) => "/v1/messages",
            Some(Protocol::Gemini) => return Err("unsupported session protocol".into()),
        };
        let mut header = json!({"content-type":["application/json"]});
        if matches!(protocol, Some(Protocol::Anthropic)) {
            header["anthropic-version"] = json!(["2023-06-01"]);
        }
        for (name, value) in headers {
            let name = name.to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "accept" | "anthropic-version" | "anthropic-beta" | "openai-beta" | "user-agent"
            ) {
                header[name] = json!([value]);
            }
        }
        let method = if protocol.is_some() { "POST" } else { "GET" };
        let data = body
            .map(|value| serde_json::to_vec(&value))
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        peer.fetch(
            json!({"method":method,"path":path,"header":header}),
            data,
            budget,
            stream,
        )
        .await
    }
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

#[derive(Debug, PartialEq, Eq)]
enum AuthError {
    Denied,
    Unavailable,
}

impl AuthError {
    fn status(&self) -> StatusCode {
        match self {
            Self::Denied => StatusCode::UNAUTHORIZED,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn close_frame(&self) -> CloseFrame {
        CloseFrame {
            code: match self {
                Self::Denied => close_code::POLICY,
                Self::Unavailable => close_code::ERROR,
            },
            reason: Default::default(),
        }
    }
}

async fn authenticated(
    state: &AppState,
    plugin: &str,
    id: &str,
    token: &str,
    now: impl FnOnce() -> DateTime<Utc>,
) -> Result<SessionLeaseV1, AuthError> {
    let key = format!("session:{id}");
    let (nonce, cipher) = state
        .store
        .plugin_secret_get(plugin, &key)
        .await
        .map_err(|_| AuthError::Unavailable)?
        .ok_or(AuthError::Denied)?;
    let saved = state
        .keys
        .decrypt(&nonce, &cipher)
        .map_err(|_| AuthError::Denied)?;
    let lease = SessionLeaseV1::decode(&saved).ok_or(AuthError::Denied)?;
    let now = now();
    if !lease.is_current(now) {
        // Only remove a well-formed expired record. Existing streams may finish.
        if now >= lease.expires_at {
            let _ = state
                .store
                .plugin_secret_delete_if_unchanged(plugin, &key, &nonce, &cipher)
                .await;
        }
        return Err(AuthError::Denied);
    }
    if !lease.matches(token) {
        return Err(AuthError::Denied);
    }
    Ok(lease)
}

pub(crate) async fn connect(
    State(state): State<AppState>,
    Path(plugin): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(token) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some((id, _)) = token
        .split_once('.')
        .filter(|(id, s)| is_hex(id, 32) && is_hex(s, 64))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if headers.contains_key("origin")
        || headers
            .get("sec-websocket-protocol")
            .and_then(|s| s.to_str().ok())
            != Some(PROTOCOL)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(hub) = state.plugins.read().await.sessions.get(&plugin).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(slot) = hub.handshakes.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let Some(_activity) = state.maintenance().try_activity() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if let Err(error) = authenticated(&state, &plugin, id, token, Utc::now).await {
        return error.status().into_response();
    }
    let id = id.to_owned();
    let token = zeroize::Zeroizing::new(token.to_owned());
    ws.protocols([PROTOCOL])
        .max_message_size(CHUNK + 9)
        .max_frame_size(CHUNK + 9)
        .on_upgrade(move |mut socket| async move {
            let Ok(Some(Ok(Message::Binary(bytes)))) = timeout(IO_TIMEOUT, socket.recv()).await
            else {
                return;
            };
            let Ok((1, 0, data)) = decode(bytes) else {
                return;
            };
            let Ok(Hello {
                version: 1,
                max_concurrency,
                max_request_bytes,
            }) = serde_json::from_slice(&data)
            else {
                return;
            };
            if !(1..=32).contains(&max_concurrency) || max_request_bytes == 0 {
                return;
            }
            let (peer, jobs) = Peer::new(max_concurrency, max_request_bytes.min(MAX_BODY));
            let mut stop = peer.stop.subscribe();
            let registered = hub
                .register(&state, &plugin, &id, &token, &peer, Utc::now)
                .await;
            drop(slot);
            drop(token);
            if let Err(error) = registered {
                let _ = timeout(
                    Duration::from_secs(1),
                    socket.send(Message::Close(Some(error.close_frame()))),
                )
                .await;
                return;
            }
            tokio::select! {
                biased;
                _ = stop.changed() => (),
                _ = async {
                    notify(&state,&plugin,&hub,"session.connected",&id).await;
                    let _ = serve(&mut socket,&peer,jobs).await;
                } => (),
            }
            drop(socket);
            hub.disconnect(&id, &peer).await;
            notify(&state, &plugin, &hub, "session.disconnected", &id).await;
        })
}

async fn notify(state: &AppState, plugin: &str, hub: &Arc<Hub>, event: &str, id: &str) {
    let Some(_activity) = state.maintenance().try_activity() else {
        return;
    };
    let runtime = state.plugins.read().await;
    if !runtime
        .sessions
        .get(plugin)
        .is_some_and(|current| Arc::ptr_eq(current, hub))
    {
        return;
    }
    let Ok(Some(record)) = state.store.plugin(plugin).await else {
        return;
    };
    if record.enabled && record.manifest.has_event(event) {
        let selection = crate::plugin::host_http_client(state).await;
        if let Err(error) = crate::plugin::invoke_with_selection(
            state,
            &runtime,
            &selection,
            &record,
            event,
            json!({"id":id}),
            None,
        )
        .await
        {
            eprintln!("plugin {plugin} {event} failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLUGIN: &str = "demo";

    async fn load_installation(store: Store) -> (AppState, Arc<Hub>) {
        let state = AppState::for_testing(store).await;
        state.plugins.reload_from_store(&state.store).await.unwrap();
        let hub = state.plugins.read().await.sessions[PLUGIN].clone();
        (state, hub)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_readers_continue_while_retired_hub_close_waits() {
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = installation(&dir).await;
        let peers = hub.peers.lock().await;
        state
            .store
            .set_plugin_enabled(PLUGIN, false, "disabled")
            .await
            .unwrap();
        let plugins = state.plugins.clone();
        let store = state.store.clone();
        let reload = tokio::spawn(async move { plugins.reload_from_store(&store).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !state.plugins.read().await.sessions.contains_key(PLUGIN) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retired hub close held the runtime write lock");
        drop(peers);
        reload.await.unwrap().unwrap();
    }

    async fn installation(dir: &tempfile::TempDir) -> (AppState, Arc<Hub>, String) {
        let store = Store::connect(&dir.path().join("sessions.db"))
            .await
            .unwrap();
        let now = Utc::now().to_rfc3339();
        let manifest: crate::plugin::Manifest = serde_json::from_value(json!({
            "id": PLUGIN, "name": "Demo", "version": "1.0.0", "permissions": ["session"]
        }))
        .unwrap();
        store
            .insert_plugin(
                &crate::store::PluginRecord {
                    id: PLUGIN.into(),
                    name: manifest.name.clone(),
                    version: manifest.version.clone(),
                    manifest,
                    enabled: true,
                    status: "enabled".into(),
                    config: json!({}),
                    wasm: b"\0asm\x01\0\0\0".to_vec(),
                    ui_bundle: json!({}),
                    sha256: String::new(),
                    installed_at: now.clone(),
                    updated_at: now,
                },
                false,
            )
            .await
            .unwrap();
        let (state, hub) = load_installation(store).await;
        (state, hub, uuid::Uuid::new_v4().simple().to_string())
    }

    #[tokio::test]
    async fn reconnect_does_not_renew_and_expiry_only_blocks_new_peers() {
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, id) = installation(&dir).await;
        let issued = hub
            .capability(
                &state.store,
                &state.keys,
                PLUGIN,
                "session.issue",
                json!({"id":id,"ttl_seconds":60}),
                true,
            )
            .await
            .unwrap();
        let token = issued["token"].as_str().unwrap();
        let end: DateTime<Utc> = serde_json::from_value(issued["expires_at"].clone()).unwrap();
        let before = end - chrono::TimeDelta::seconds(1);
        state.store.pool.raw().close().await;
        let store = Store::connect(&dir.path().join("sessions.db"))
            .await
            .unwrap();
        let (state, hub) = load_installation(store).await;
        let check = |at| authenticated(&state, PLUGIN, &id, token, move || at);
        let (first, _) = Peer::new(1, MAX_BODY);
        assert_eq!(check(before).await.unwrap().expires_at, end);
        // Cross the boundary while waiting for the peer map after HELLO.
        let clock = std::cell::Cell::new(before);
        let result = hub
            .register(&state, PLUGIN, &id, token, &first, || clock.replace(end))
            .await;
        assert_eq!(result, Err(AuthError::Denied));
        assert!(hub.peers.lock().await.is_empty());
        hub.register(&state, PLUGIN, &id, token, &first, || before)
            .await
            .unwrap();
        hub.disconnect(&id, &first).await;
        let (second, _) = Peer::new(1, MAX_BODY);
        hub.register(&state, PLUGIN, &id, token, &second, || before)
            .await
            .unwrap();
        assert_eq!(check(before).await.unwrap().expires_at, end);
        let error = check(end).await.err().unwrap();
        assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(error.close_frame().code, 1008);
        assert!(!*second.stop.borrow());
        assert!(
            state
                .store
                .plugin_secret_get(PLUGIN, &format!("session:{id}"))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn rotation_and_revocation_cannot_be_undone_by_a_late_handshake_or_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, id) = installation(&dir).await;
        let call = |op| {
            hub.capability(
                &state.store,
                &state.keys,
                PLUGIN,
                op,
                json!({"id":id}),
                true,
            )
        };
        let first = call("session.issue").await.unwrap();
        let old = first["token"].as_str().unwrap();
        let key = format!("session:{id}");
        let (nonce, cipher) = state
            .store
            .plugin_secret_get(PLUGIN, &key)
            .await
            .unwrap()
            .unwrap();
        let (a, _) = Peer::new(1, MAX_BODY);
        hub.register(&state, PLUGIN, &id, old, &a, Utc::now)
            .await
            .unwrap();
        let second = call("session.issue").await.unwrap();
        let current = second["token"].as_str().unwrap();
        assert!(*a.stop.borrow());
        assert_eq!(
            hub.register(&state, PLUGIN, &id, old, &a, Utc::now).await,
            Err(AuthError::Denied)
        );
        state
            .store
            .plugin_secret_delete_if_unchanged(PLUGIN, &key, &nonce, &cipher)
            .await
            .unwrap();
        let (b, _) = Peer::new(1, MAX_BODY);
        hub.register(&state, PLUGIN, &id, current, &b, Utc::now)
            .await
            .unwrap();
        hub.disconnect(&id, &a).await;
        assert!(Arc::ptr_eq(&hub.peers.lock().await[&id], &b));
        call("session.revoke").await.unwrap();
        call("session.revoke").await.unwrap();
        assert!(*b.stop.borrow());
        assert_eq!(
            hub.register(&state, PLUGIN, &id, current, &b, Utc::now)
                .await,
            Err(AuthError::Denied)
        );
        assert!(hub.peers.lock().await.is_empty());
    }

    #[tokio::test]
    async fn invalid_ttl_and_storage_failures_leave_the_peer_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, id) = installation(&dir).await;
        let call =
            |op, payload| hub.capability(&state.store, &state.keys, PLUGIN, op, payload, true);
        let issued = call("session.issue", json!({"id":id})).await.unwrap();
        let token = issued["token"].as_str().unwrap();
        let (peer, _) = Peer::new(1, MAX_BODY);
        hub.register(&state, PLUGIN, &id, token, &peer, Utc::now)
            .await
            .unwrap();
        let invalid = call("session.issue", json!({"id":id, "ttl_seconds":0})).await;
        assert_eq!(invalid.err().as_deref(), Some("session_invalid_ttl"));
        assert!(
            authenticated(&state, PLUGIN, &id, token, Utc::now)
                .await
                .is_ok()
        );
        state.store.pool.raw().close().await;
        let error = authenticated(&state, PLUGIN, &id, token, Utc::now)
            .await
            .err()
            .unwrap();
        assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.close_frame().code, 1011);
        for op in ["session.issue", "session.revoke"] {
            assert_eq!(
                call(op, json!({"id":id})).await.err().as_deref(),
                Some(STORAGE_UNAVAILABLE)
            );
        }
        assert!(!*peer.stop.borrow());
        assert!(hub.peers.lock().await.contains_key(&id));
    }

    #[tokio::test]
    async fn cancel_before_headers_and_after_first_chunk_releases_capacity() {
        let (peer, mut requests) = Peer::new(1, MAX_BODY);
        for read_chunk in [false, true] {
            let p = peer.clone();
            let request = tokio::spawn(async move {
                p.fetch(json!({}), vec![], Duration::from_secs(5), true)
                    .await
            });
            let job = requests.recv().await.unwrap();
            assert!(
                peer.fetch(json!({}), vec![], Duration::from_secs(1), false)
                    .await
                    .is_err()
            );
            if read_chunk {
                job.tx
                    .send(Part::Head(200, HeaderMap::new()))
                    .await
                    .unwrap();
                job.tx
                    .send(Part::Data(Bytes::from_static(b"chunk")))
                    .await
                    .unwrap();
                let mut response = request.await.unwrap().unwrap();
                assert_eq!(response.chunk().await.unwrap().unwrap(), "chunk");
                drop(response);
            } else {
                request.abort();
                assert!(request.await.unwrap_err().is_cancelled());
            }
            assert!(job.tx.is_closed());
            drop(job);
            assert_eq!(peer.slots.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn missing_terminal_frame_is_not_a_clean_eof() {
        let (peer, mut requests) = Peer::new(1, MAX_BODY);
        let request = tokio::spawn(async move {
            peer.fetch(json!({}), vec![], Duration::from_secs(1), true)
                .await
        });
        let job = requests.recv().await.unwrap();
        job.tx
            .send(Part::Head(200, HeaderMap::new()))
            .await
            .unwrap();
        drop(job);
        assert!(request.await.unwrap().unwrap().chunk().await.is_err());
    }

    #[test]
    fn invalid_frames_and_unsafe_headers_do_not_cross_the_boundary() {
        assert!(decode(Bytes::from_static(b"short")).is_err());
        assert!(decode(frame(6, 1, &[0; CHUNK + 1])).is_err());
        let Part::Head(status, headers) = head(br#"{"status":429,"header":{"retry-after":["2"],"set-cookie":["private"],"content-length":["1"]}}"#).unwrap() else { panic!() };
        assert_eq!(status, 429);
        assert_eq!(headers["retry-after"], "2");
        assert!(!headers.contains_key("set-cookie"));
        assert!(!headers.contains_key("content-length"));
        assert!(head(br#"{"status":302}"#).is_err());
    }
}
