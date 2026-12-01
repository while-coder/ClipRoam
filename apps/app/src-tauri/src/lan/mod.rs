//! Account-independent LAN transfer. Discovery is untrusted; data connections pin
//! the certificate obtained during connection setup.
use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path as RoutePath, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
    Json, Router,
};
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::BodyExt;
mod discovery;
pub(crate) mod history;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager};
use tokio::{
    io::AsyncWriteExt,
    sync::{oneshot, Semaphore},
};
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use uuid::Uuid;

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const SERVICE: &str = "_cliproam._tcp.local.";
const MAX_FILE: u64 = 20 * 1024 * 1024 * 1024;
const MAX_TEXT: u64 = 1024 * 1024;
const MAX_TASKS: usize = 8;
const OFFER_TTL: Duration = Duration::from_secs(120);
const TRANSFER_TTL: Duration = Duration::from_secs(1800);
const TRANSFER_CANCELLED: &str = "已取消传输";
const TRANSFER_REJECTED: &str = "对方已拒绝";
const TRANSFER_EXPIRED: &str = "接收确认超时";
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn code(cert: &[u8]) -> String {
    Sha256::digest(cert)[..8]
        .iter()
        .map(|v| format!("{v:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

type ApiError = (StatusCode, String);
fn api_error(message: impl std::fmt::Display) -> ApiError {
    (StatusCode::BAD_REQUEST, message.to_string())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Device {
    id: String,
    name: String,
    protocol: u8,
    code: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Peer {
    id: String,
    address: String,
    name: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Offer {
    sender: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender_id: Option<String>,
    kind: String,
    name: String,
    size: u64,
}
impl Offer {
    fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.sender) {
            return Err("设备名称不合法".into());
        }
        if self
            .sender_id
            .as_deref()
            .is_some_and(|id| Uuid::parse_str(id).is_err())
        {
            return Err("设备 ID 不合法".into());
        }
        if self.kind != "text" && self.kind != "file" {
            return Err("不支持的传输类型".into());
        }
        safe_name(&self.name)?;
        if self.size
            > if self.kind == "text" {
                MAX_TEXT
            } else {
                MAX_FILE
            }
        {
            return Err("内容超过传输大小限制".into());
        }
        Ok(())
    }
}
fn safe_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 240
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c))
        || name.ends_with(['.', ' '])
    {
        return Err("文件名不合法，请重命名后发送".into());
    }
    Ok(())
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    id: String,
    direction: String,
    peer: String,
    #[serde(default)]
    peer_id: Option<String>,
    kind: String,
    name: String,
    size: u64,
    transferred: u64,
    status: String,
    created_at: u64,
    path: Option<String>,
    text: Option<String>,
    error: Option<String>,
}
struct Pending {
    offer: Offer,
    ip: IpAddr,
    expires: Instant,
    decision: Option<oneshot::Sender<bool>>,
    token: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Incoming {
    id: String,
    offer: Offer,
    address: String,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    running: bool,
    device: Option<Device>,
    addresses: Vec<String>,
    peers: Vec<Peer>,
    incoming: Vec<Incoming>,
    records: Vec<Record>,
    cancellable: Vec<String>,
    history_revision: u64,
    discovery_error: Option<String>,
}
#[derive(Clone)]
struct Connection {
    client: reqwest::Client,
    base: String,
    device: Device,
}
#[derive(Default)]
struct Inner {
    peers: HashMap<String, Vec<Peer>>,
    pending: HashMap<String, Pending>,
    records: Vec<Record>,
    connections: HashMap<String, Connection>,
    transfers: HashMap<String, Transfer>,
}
impl Inner {
    fn record(
        &mut self,
        id: &str,
        offer: &Offer,
        direction: &str,
        status: &str,
        text: Option<String>,
    ) {
        // Retain all active jobs, but bound completed session history.
        while self.records.len() >= 100 {
            if let Some(index) = self
                .records
                .iter()
                .rposition(|r| !matches!(r.status.as_str(), "queued" | "waiting" | "transferring"))
            {
                self.records.remove(index);
            } else {
                break;
            }
        }
        self.records.insert(
            0,
            Record {
                id: id.into(),
                direction: direction.into(),
                peer: offer.sender.clone(),
                peer_id: offer.sender_id.as_deref().and_then(device_id),
                kind: offer.kind.clone(),
                name: offer.name.clone(),
                size: offer.size,
                transferred: 0,
                status: status.into(),
                created_at: now(),
                path: None,
                text,
                error: None,
            },
        );
    }
}
struct Transfer {
    cancel: CancellationToken,
    sender: Option<(IpAddr, String)>,
}
struct Receiver {
    code: String,
    port: u16,
    cancel: CancellationToken,
    server: axum_server::Handle,
}

#[derive(Clone)]
struct ReceiveContext {
    service: Arc<Service>,
    receiver: Arc<Receiver>,
}

struct Service {
    id: String,
    name: Mutex<String>,
    root: PathBuf,
    history: Arc<history::HistoryStore>,
    history_location: history::HistoryLocation,
    inner: Mutex<Inner>,
    send_slots: Semaphore,
    receiver: tokio::sync::Mutex<Option<Arc<Receiver>>>,
    cancel: CancellationToken,
    discovery: Mutex<Option<discovery::Discovery>>,
    discovery_error: Mutex<Option<String>>,
}
impl Drop for Service {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(d) = self.discovery.get_mut().unwrap().take() {
            d.shutdown();
        }
    }
}
#[derive(Default)]
pub(crate) struct LanState {
    service: tokio::sync::Mutex<Option<Arc<Service>>>,
    history: Arc<history::HistoryStore>,
}

fn prune(inner: &mut Inner) {
    inner.pending.retain(|_, p| p.expires > Instant::now());
}
impl Service {
    fn new(
        id: String,
        name: String,
        root: PathBuf,
        history: Arc<history::HistoryStore>,
    ) -> Result<Self, String> {
        let history_location = history::HistoryLocation::new(&root, &id)?;
        Ok(Self {
            id,
            name: Mutex::new(name),
            root,
            history,
            history_location,
            inner: Mutex::new(Inner::default()),
            send_slots: Semaphore::new(MAX_TASKS),
            receiver: tokio::sync::Mutex::new(None),
            cancel: CancellationToken::new(),
            discovery: Mutex::new(None),
            discovery_error: Mutex::new(None),
        })
    }

    fn local_device(&self, receiver: &Receiver) -> Device {
        Device {
            id: self.id.clone(),
            name: self.name.lock().unwrap().clone(),
            protocol: 1,
            code: receiver.code.clone(),
        }
    }

    fn advertise(&self, receiver: Option<&Receiver>) {
        if let Some(discovery) = self.discovery.lock().unwrap().as_ref() {
            let name = self.name.lock().unwrap();
            if let Err(e) = discovery.advertise(
                &self.id,
                receiver.map(|receiver| (name.as_str(), receiver.port)),
            ) {
                *self.discovery_error.lock().unwrap() = Some(format!("无法更新设备广播：{e}"));
            }
        }
    }

    fn set_name(&self, name: String, receiver: Option<&Receiver>) {
        let mut current = self.name.lock().unwrap();
        if *current != name {
            *current = name;
            drop(current);
            if receiver.is_some() {
                self.advertise(receiver);
            }
        }
    }

    fn close_receiver(&self, slot: &mut Option<Arc<Receiver>>) {
        if let Some(receiver) = slot.take() {
            {
                let mut inner = self.inner.lock().unwrap();
                receiver.cancel.cancel();
                inner.pending.clear();
            }
            receiver
                .server
                .graceful_shutdown(Some(Duration::from_secs(5)));
            self.advertise(None);
        }
    }

    fn update(&self, id: &str, transferred: u64, status: &str, error: Option<String>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(record) = inner.records.iter_mut().find(|r| r.id == id) {
            record.transferred = transferred;
            record.status = status.into();
            record.error = error;
        }
    }
    fn final_record(&self, id: &str, failure: Option<String>) -> Option<Record> {
        let inner = self.inner.lock().unwrap();
        let mut record = inner.records.iter().find(|r| r.id == id)?.clone();
        record.status = match failure.as_deref() {
            Some(TRANSFER_CANCELLED) => "cancelled",
            Some(TRANSFER_REJECTED) => "rejected",
            Some(TRANSFER_EXPIRED) => "expired",
            Some(_) => "failed",
            None => "completed",
        }
        .into();
        if failure.is_none() {
            record.transferred = record.size;
        }
        record.error = if record.status == "failed" {
            failure
        } else {
            None
        };
        Some(record)
    }
    fn publish_record(&self, record: Record) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(current) = inner.records.iter_mut().find(|r| r.id == record.id) {
            *current = record;
        }
    }
}
fn device_id(id: &str) -> Option<String> {
    Uuid::parse_str(id).ok().map(|id| id.to_string())
}
async fn session(state: &LanState) -> Result<Arc<Service>, String> {
    state
        .service
        .lock()
        .await
        .clone()
        .filter(|service| !service.cancel.is_cancelled())
        .ok_or_else(|| "请先打开局域网传输界面".into())
}
fn addresses(port: Option<u16>) -> Vec<String> {
    let mut result: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(match port {
                Some(port) => format!("{ip}:{port}"),
                None => ip.to_string(),
            }),
            _ => None,
        })
        .collect();
    result.sort();
    result.dedup();
    result
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 80
}

// DNS-SD TXT strings have a 255-byte limit, while a shared alias can contain 80 Unicode characters.
fn name_parts(name: &str) -> (&str, &str) {
    let mut boundary = name.len().min(249);
    while !name.is_char_boundary(boundary) {
        boundary -= 1;
    }
    name.split_at(boundary)
}

async fn prepare(
    app: &AppHandle,
    state: &LanState,
    id: &str,
    name: &str,
) -> Result<Arc<Service>, String> {
    let id = device_id(id).ok_or("本机设备 ID 不合法")?;
    if !valid_name(name) {
        return Err("请输入设备名称（最多 80 个字符）".into());
    }
    let mut slot = state.service.lock().await;
    if let Some(service) = slot.as_ref() {
        if service.id != id {
            return Err("本机设备 ID 已更改，请重新启动 App".into());
        }
        return Ok(service.clone());
    }
    let root = app.path().app_local_data_dir().map_err(err)?.join("lan");
    let service = Arc::new(Service::new(
        id,
        name.trim().into(),
        root,
        state.history.clone(),
    )?);
    history::clean_partial_files(&service.history_location).await?;
    match discovery::start(&service) {
        Ok(discovery) => *service.discovery.lock().unwrap() = Some(discovery),
        Err(e) => {
            *service.discovery_error.lock().unwrap() =
                Some(format!("自动发现不可用，可手动连接：{e}"));
        }
    }
    *slot = Some(service.clone());
    Ok(service)
}

#[tauri::command]
pub(crate) async fn native_lan_prepare(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    device_id: String,
    name: String,
) -> Result<(), String> {
    let service = prepare(&app, &state, &device_id, &name).await?;
    let receiver = service.receiver.lock().await;
    service.set_name(name.trim().into(), receiver.as_deref());
    Ok(())
}

#[tauri::command]
pub(crate) async fn native_lan_rescan(state: tauri::State<'_, LanState>) -> Result<(), String> {
    let service = session(&state).await?;
    let receiver = service.receiver.lock().await;
    {
        let mut discovery = service.discovery.lock().unwrap();
        *service.discovery_error.lock().unwrap() = None;
        if discovery
            .as_ref()
            .is_some_and(|current| current.rescan().is_ok())
        {
            return Ok(());
        }
        if let Some(previous) = discovery.take() {
            previous.shutdown();
        }
        service.inner.lock().unwrap().peers.clear();
        *discovery = Some(discovery::start(&service)?);
    }
    service.advertise(receiver.as_deref());
    Ok(())
}

#[tauri::command]
pub(crate) async fn native_lan_start(
    app: AppHandle,
    state: tauri::State<'_, LanState>,
    device_id: String,
    name: String,
) -> Result<(), String> {
    let service = prepare(&app, &state, &device_id, &name).await?;
    let mut slot = service.receiver.lock().await;
    service.set_name(name.trim().into(), slot.as_deref());
    if slot.is_some() {
        return Ok(());
    }
    let cert = rcgen::generate_simple_self_signed(vec!["cliproam.local".into()]).map_err(err)?;
    let der = cert.cert.der().to_vec();
    let tls = axum_server::tls_rustls::RustlsConfig::from_der(
        vec![der.clone()],
        cert.key_pair.serialize_der(),
    )
    .await
    .map_err(err)?;
    // Prefer a memorable port; DNS-SD advertises the actual fallback port.
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, 53319))
        .or_else(|_| std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)))
        .map_err(err)?;
    start_receiver(&service, &mut slot, code(&der), listener, tls)
}

fn start_receiver(
    service: &Arc<Service>,
    slot: &mut Option<Arc<Receiver>>,
    code: String,
    listener: std::net::TcpListener,
    tls: axum_server::tls_rustls::RustlsConfig,
) -> Result<(), String> {
    listener.set_nonblocking(true).map_err(err)?;
    let receiver = Arc::new(Receiver {
        code,
        port: listener.local_addr().map_err(err)?.port(),
        cancel: CancellationToken::new(),
        server: axum_server::Handle::new(),
    });
    let context = ReceiveContext {
        service: service.clone(),
        receiver: receiver.clone(),
    };
    let routes = router(context.clone());
    service.advertise(Some(&receiver));
    *slot = Some(receiver);
    tokio::spawn(async move {
        let result = axum_server::from_tcp_rustls(listener, tls)
            .handle(context.receiver.server.clone())
            .serve(routes.into_make_service_with_connect_info::<SocketAddr>())
            .await;
        if let Err(e) = result {
            log::error!("[lan] server failed: {e}");
        }
        let mut slot = context.service.receiver.lock().await;
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &context.receiver))
        {
            context.service.close_receiver(&mut slot);
        }
    });
    Ok(())
}

#[tauri::command]
pub(crate) async fn native_lan_stop(state: tauri::State<'_, LanState>) -> Result<(), String> {
    let service = state.service.lock().await.clone();
    if let Some(service) = service {
        let mut slot = service.receiver.lock().await;
        service.close_receiver(&mut slot);
    }
    Ok(())
}
#[tauri::command]
pub(crate) async fn native_lan_snapshot(
    state: tauri::State<'_, LanState>,
) -> Result<Snapshot, String> {
    let service = state.service.lock().await.clone();
    let Some(s) = service else {
        return Ok(Snapshot {
            running: false,
            device: None,
            addresses: addresses(None),
            peers: vec![],
            incoming: vec![],
            records: vec![],
            cancellable: vec![],
            history_revision: state.history.revision(),
            discovery_error: None,
        });
    };
    let receiver = s.receiver.lock().await;
    let mut inner = s.inner.lock().unwrap();
    prune(&mut inner);
    let discovery_error = s.discovery_error.lock().unwrap().clone();
    let mut offers: Vec<_> = inner
        .pending
        .iter()
        .filter(|(_, pending)| pending.decision.is_some())
        .collect();
    offers.sort_by(|(id_a, a), (id_b, b)| a.expires.cmp(&b.expires).then_with(|| id_a.cmp(id_b)));
    Ok(Snapshot {
        running: receiver.is_some(),
        device: receiver.as_ref().map(|receiver| s.local_device(receiver)),
        addresses: addresses(receiver.as_ref().map(|receiver| receiver.port)),
        peers: inner.peers.values().flatten().cloned().collect(),
        incoming: offers
            .into_iter()
            .map(|(id, pending)| Incoming {
                id: id.clone(),
                offer: pending.offer.clone(),
                address: pending.ip.to_string(),
            })
            .collect(),
        records: inner.records.clone(),
        cancellable: inner.transfers.keys().cloned().collect(),
        history_revision: state.history.revision(),
        discovery_error,
    })
}
fn router(context: ReceiveContext) -> Router {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/offers", post(offer))
        .route("/v1/upload/{id}", put(upload).delete(cancel_upload))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(context)
}
async fn info(State(context): State<ReceiveContext>) -> Result<Json<Device>, ApiError> {
    if context.receiver.cancel.is_cancelled() {
        return Err((StatusCode::SERVICE_UNAVAILABLE, "已关闭接收".into()));
    }
    Ok(Json(context.service.local_device(&context.receiver)))
}

struct PendingOffer {
    service: Arc<Service>,
    id: String,
    keep: bool,
}
impl Drop for PendingOffer {
    fn drop(&mut self) {
        if !self.keep {
            self.service.inner.lock().unwrap().pending.remove(&self.id);
        }
    }
}
async fn offer(
    State(ReceiveContext {
        service: s,
        receiver,
    }): State<ReceiveContext>,
    ConnectInfo(source): ConnectInfo<SocketAddr>,
    Json(offer): Json<Offer>,
) -> Result<Json<Permit>, ApiError> {
    offer.validate().map_err(api_error)?;
    let id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let expires = Instant::now() + OFFER_TTL;
    {
        let mut inner = s.inner.lock().unwrap();
        if receiver.cancel.is_cancelled() {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "已关闭接收".into()));
        }
        prune(&mut inner);
        let active = inner
            .records
            .iter()
            .filter(|r| r.direction == "receive" && r.status == "transferring")
            .count();
        if inner.pending.len() + active >= MAX_TASKS {
            return Err((StatusCode::TOO_MANY_REQUESTS, "接收任务已满".into()));
        }
        inner.pending.insert(
            id.clone(),
            Pending {
                offer,
                ip: source.ip(),
                expires,
                decision: Some(tx),
                token: None,
            },
        );
    }
    let mut cleanup = PendingOffer {
        service: s.clone(),
        id: id.clone(),
        keep: false,
    };
    let decision = tokio::select! {
        _ = receiver.cancel.cancelled() => return Err((StatusCode::SERVICE_UNAVAILABLE, "已关闭接收".into())),
        result = tokio::time::timeout(OFFER_TTL, rx) => result,
    };
    match decision {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            let rejected = s.inner.lock().unwrap().pending.remove(&id);
            if let Some(pending) = rejected {
                s.inner.lock().unwrap().record(
                    &id,
                    &pending.offer,
                    "receive",
                    "transferring",
                    None,
                );
                history::finish(&s, &id, None, None, Some(TRANSFER_REJECTED.into())).await;
            }
            return Err((StatusCode::FORBIDDEN, TRANSFER_REJECTED.into()));
        }
        Ok(Err(_)) if Instant::now() < expires => {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "接收确认已中断".into()))
        }
        Ok(Err(_)) | Err(_) => return Err((StatusCode::REQUEST_TIMEOUT, TRANSFER_EXPIRED.into())),
    }
    let mut inner = s.inner.lock().unwrap();
    let pending = inner
        .pending
        .get_mut(&id)
        .ok_or_else(|| (StatusCode::REQUEST_TIMEOUT, TRANSFER_EXPIRED.into()))?;
    let token = Uuid::new_v4().to_string();
    pending.token = Some(token.clone());
    pending.expires = Instant::now() + Duration::from_secs(600);
    cleanup.keep = true;
    Ok(Json(Permit { id, token }))
}
#[derive(Serialize, Deserialize)]
struct Permit {
    id: String,
    token: String,
}
#[tauri::command]
pub(crate) async fn native_lan_decide(
    state: tauri::State<'_, LanState>,
    id: String,
    accept: bool,
) -> Result<(), String> {
    let s = session(&state).await?;
    let mut inner = s.inner.lock().unwrap();
    prune(&mut inner);
    let pending = inner.pending.get_mut(&id).ok_or("请求已过期")?;
    pending
        .decision
        .take()
        .ok_or("已处理此请求")?
        .send(accept)
        .map_err(|_| "发送方已断开连接".to_string())
}

#[cfg(test)]
struct PartialDirectory {
    path: PathBuf,
    committed: bool,
}
#[cfg(test)]
impl Drop for PartialDirectory {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}
#[tauri::command]
pub(crate) async fn native_lan_cancel(
    state: tauri::State<'_, LanState>,
    id: String,
) -> Result<(), String> {
    let service = session(&state).await?;
    let inner = service.inner.lock().unwrap();
    let transfer = inner.transfers.get(&id).ok_or("传输已结束")?;
    transfer.cancel.cancel();
    Ok(())
}

fn authorized(source: IpAddr, token: &str, address: IpAddr, headers: &HeaderMap) -> bool {
    source == address
        && headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            == Some(format!("Bearer {token}").as_str())
}

async fn cancel_upload(
    State(ReceiveContext { service, .. }): State<ReceiveContext>,
    ConnectInfo(source): ConnectInfo<SocketAddr>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let mut inner = service.inner.lock().unwrap();
    prune(&mut inner);
    if let Some(transfer) = inner.transfers.get(&id) {
        if let Some((ip, token)) = &transfer.sender {
            if authorized(*ip, token, source.ip(), &headers) {
                transfer.cancel.cancel();
                return Ok(StatusCode::NO_CONTENT);
            }
        }
    } else if inner.pending.get(&id).is_some_and(|pending| {
        pending.offer.kind == "file"
            && pending
                .token
                .as_deref()
                .is_some_and(|token| authorized(pending.ip, token, source.ip(), &headers))
    }) {
        inner.pending.remove(&id);
        return Ok(StatusCode::NO_CONTENT);
    }
    Err((StatusCode::FORBIDDEN, "传输已结束或凭证无效".into()))
}

async fn upload(
    State(ReceiveContext {
        service: s,
        receiver,
    }): State<ReceiveContext>,
    ConnectInfo(source): ConnectInfo<SocketAddr>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<bool>, ApiError> {
    let cancel = CancellationToken::new();
    let offer = {
        let mut inner = s.inner.lock().unwrap();
        if receiver.cancel.is_cancelled() {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "已关闭接收".into()));
        }
        prune(&mut inner);
        let pending = inner
            .pending
            .get(&id)
            .ok_or((StatusCode::FORBIDDEN, "传输凭证无效或已过期".into()))?;
        if !pending
            .token
            .as_deref()
            .is_some_and(|token| authorized(pending.ip, token, source.ip(), &headers))
        {
            return Err((StatusCode::FORBIDDEN, "传输凭证无效".into()));
        }
        let pending = inner.pending.remove(&id).unwrap();
        if pending.offer.kind == "file" {
            inner.transfers.insert(
                id.clone(),
                Transfer {
                    cancel: cancel.clone(),
                    sender: pending.token.map(|token| (pending.ip, token)),
                },
            );
        }
        inner.record(&id, &pending.offer, "receive", "transferring", None);
        pending.offer
    };
    tokio::spawn(async move { process_upload(&s, &receiver, id, offer, body, cancel).await })
        .await
        .map_err(api_error)?
}

async fn process_upload(
    s: &Service,
    receiver: &Receiver,
    id: String,
    offer: Offer,
    body: Body,
    cancel: CancellationToken,
) -> Result<Json<bool>, ApiError> {
    let received = tokio::select! {
        _ = cancel.cancelled() => Err(TRANSFER_CANCELLED.into()),
        _ = receiver.cancel.cancelled() => Err("已关闭接收".into()),
        result = tokio::time::timeout(TRANSFER_TTL, receive(s, &id, &offer, body)) => result.unwrap_or_else(|_| Err("传输超时".into())),
    };
    let cancelled = {
        let mut inner = s.inner.lock().unwrap();
        inner.transfers.remove(&id);
        cancel.is_cancelled()
    };
    let received = if cancelled {
        Err(TRANSFER_CANCELLED.into())
    } else {
        received
    };
    let result = match received {
        Ok((record, payload)) => history::commit_received(s, record, payload).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(record) => {
            s.publish_record(record);
            Ok(Json(true))
        }
        Err(e) => {
            history::finish(s, &id, None, None, Some(e.clone())).await;
            if e == TRANSFER_CANCELLED {
                Err((StatusCode::CONFLICT, e))
            } else {
                Err(api_error(e))
            }
        }
    }
}
struct PartialFile {
    path: PathBuf,
    committed: bool,
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

enum ReceivedPayload {
    Text(String),
    File(PartialFile),
}

async fn receive(
    s: &Service,
    id: &str,
    offer: &Offer,
    body: Body,
) -> Result<(Record, ReceivedPayload), String> {
    let mut staged = if offer.kind == "file" {
        let directory = s.history_location.partial();
        tokio::fs::create_dir_all(&directory).await.map_err(err)?;
        let path = directory.join(format!("{id}.part"));
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await
            .map_err(err)?;
        Some((
            file,
            PartialFile {
                path,
                committed: false,
            },
        ))
    } else {
        None
    };
    let mut text = Vec::new();
    let mut stream = body.into_data_stream();
    let mut transferred = 0u64;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(30), stream.next())
        .await
        .map_err(|_| "连接空闲超时")?
    {
        let chunk = chunk.map_err(err)?;
        transferred = transferred
            .checked_add(chunk.len() as u64)
            .ok_or("内容大小溢出")?;
        if transferred > offer.size {
            return Err("发送内容超过声明大小".into());
        }
        if let Some((file, _)) = staged.as_mut() {
            file.write_all(&chunk).await.map_err(err)?;
        } else {
            text.extend_from_slice(&chunk);
        }
        s.update(id, transferred, "transferring", None);
    }
    if transferred != offer.size {
        return Err("内容未接收完整，请重新发送".into());
    }
    let payload = if let Some((mut file, partial)) = staged {
        file.flush().await.map_err(err)?;
        file.sync_all().await.map_err(err)?;
        drop(file);
        ReceivedPayload::File(partial)
    } else {
        ReceivedPayload::Text(String::from_utf8(text).map_err(err)?)
    };
    let record = s.final_record(id, None).ok_or("传输记录不存在")?;
    Ok((record, payload))
}

// Parse literal IPs only: a manual address must never become an arbitrary URL.
fn address(value: &str) -> Result<SocketAddr, String> {
    let addr = value
        .trim()
        .parse::<SocketAddr>()
        .or_else(|_| {
            value
                .trim()
                .parse::<std::net::Ipv4Addr>()
                .map(|ip| SocketAddr::new(ip.into(), 53319))
        })
        .map_err(|_| "请输入 IPv4 地址及端口，例如 192.168.1.10:53319".to_string())?;
    if !addr.is_ipv4()
        || addr.ip().is_unspecified()
        || addr.ip().is_multicast()
        || addr.port() == 0
        || addr.ip() == IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
    {
        return Err("无效的 IPv4 地址或端口".into());
    }
    Ok(addr)
}
fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(OFFER_TTL + Duration::from_secs(15))
}
async fn small_json<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
) -> Result<T, String> {
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(err)? {
        if bytes.len() + chunk.len() > 16 * 1024 {
            return Err("对方返回数据过大".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let detail: String = String::from_utf8_lossy(&bytes)
            .trim()
            .chars()
            .take(160)
            .collect();
        return Err(if detail.is_empty() {
            format!("对方返回错误（{status}）")
        } else {
            format!("对方返回错误（{status}）：{detail}")
        });
    }
    serde_json::from_slice(&bytes).map_err(err)
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Connected {
    connection_id: String,
    device: Device,
}
#[tauri::command]
pub(crate) async fn native_lan_connect(
    state: tauri::State<'_, LanState>,
    target: String,
) -> Result<Connected, String> {
    connect(&session(&state).await?, target).await
}
async fn connect(s: &Arc<Service>, target: String) -> Result<Connected, String> {
    let addr = address(&target)?;
    // The unauthenticated probe carries no user content or credentials.
    let response = client_builder()
        .danger_accept_invalid_certs(true)
        .tls_info(true)
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(err)?
        .get(format!("https://{addr}/v1/info"))
        .send()
        .await
        .map_err(err)?;
    let certificate = response
        .extensions()
        .get::<reqwest::tls::TlsInfo>()
        .and_then(|info| info.peer_certificate())
        .ok_or("无法获取设备证书")?
        .to_vec();
    let mut device: Device = small_json(response).await?;
    if device.protocol != 1 || device.code != code(&certificate) || !valid_name(&device.name) {
        return Err("对方不是兼容的 ClipRoam 设备".into());
    }
    device.id = device_id(&device.id).ok_or("对方设备 ID 不合法")?;
    if device.id == s.id {
        return Err("不能连接本机".into());
    }
    let client = client_builder()
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_der(&certificate).map_err(err)?)
        .resolve("cliproam.local", addr)
        .build()
        .map_err(err)?;
    let connection_id = Uuid::new_v4().to_string();
    let mut inner = s.inner.lock().unwrap();
    for peer in inner
        .peers
        .values_mut()
        .flatten()
        .filter(|peer| peer.id == device.id)
    {
        peer.name.clone_from(&device.name);
    }
    if inner.connections.len() >= 32 {
        inner.connections.clear();
    }
    inner.connections.insert(
        connection_id.clone(),
        Connection {
            client,
            base: format!("https://cliproam.local:{}", addr.port()),
            device: device.clone(),
        },
    );
    Ok(Connected {
        connection_id,
        device,
    })
}
#[tauri::command]
pub(crate) async fn native_lan_send(
    state: tauri::State<'_, LanState>,
    connection_id: String,
    text: Option<String>,
    path: Option<String>,
) -> Result<(), String> {
    send(&session(&state).await?, connection_id, text, path).await
}
async fn send(
    s: &Arc<Service>,
    connection_id: String,
    text: Option<String>,
    path: Option<String>,
) -> Result<(), String> {
    let connection = s
        .inner
        .lock()
        .unwrap()
        .connections
        .get(&connection_id)
        .cloned()
        .ok_or("请重新连接目标设备")?;
    let source_path = path
        .as_deref()
        .filter(|path| {
            let path = Path::new(path);
            path.is_absolute()
                && !path.starts_with(s.root.join("outbox"))
                && !s
                    .root
                    .parent()
                    .is_some_and(|app| path.starts_with(app.join("histories/lan/files/picked")))
        })
        .map(str::to_owned);
    let sender = s.name.lock().unwrap().clone();
    let offer = match (text.as_deref(), path.as_deref()) {
        (Some(text), None) => Offer {
            sender,
            sender_id: Some(s.id.clone()),
            kind: "text".into(),
            name: "文本.txt".into(),
            size: text.len() as u64,
        },
        (None, Some(path)) => {
            let metadata = tokio::fs::metadata(path).await.map_err(err)?;
            if !metadata.is_file() {
                return Err("仅支持普通文件，请将文件夹打包后发送".into());
            }
            Offer {
                sender,
                sender_id: Some(s.id.clone()),
                kind: "file".into(),
                name: Path::new(path)
                    .file_name()
                    .and_then(|v| v.to_str())
                    .ok_or("文件名无效")?
                    .into(),
                size: metadata.len(),
            }
        }
        _ => return Err("请选择文本或文件".into()),
    };
    offer.validate()?;
    let id = Uuid::new_v4().to_string();
    let mut local_offer = offer.clone();
    local_offer.sender = connection.device.name.clone();
    local_offer.sender_id = Some(connection.device.id.clone());
    s.inner.lock().unwrap().record(
        &id,
        &local_offer,
        "send",
        "queued",
        text.as_deref()
            .map(|text| text.chars().take(2000).collect()),
    );
    let cancel = CancellationToken::new();
    let result = tokio::select! {
        _ = s.cancel.cancelled() => Err("已关闭局域网传输".into()),
        result = async {
            let _permit = s.send_slots.acquire().await.map_err(err)?;
            let body = if let Some(path) = path.as_deref() {
                let file = tokio::fs::File::open(path).await.map_err(err)?;
                let metadata = file.metadata().await.map_err(err)?;
                if !metadata.is_file() || metadata.len() != offer.size {
                    return Err("文件已更改，请重新选择后发送".into());
                }
                reqwest::Body::wrap_stream(ReaderStream::new(file))
            } else {
                reqwest::Body::from(text.as_deref().unwrap_or_default().to_owned())
            };
            s.update(&id, 0, "waiting", None);
            tokio::time::timeout(TRANSFER_TTL, upload_to_peer(s, &connection, &id, &offer, body, &cancel))
                .await.unwrap_or_else(|_| Err("传输超时".into()))
        } => result,
    };
    s.inner.lock().unwrap().transfers.remove(&id);
    let source_path = result.is_ok().then_some(source_path).flatten();
    history::finish(
        s,
        &id,
        text.as_deref(),
        source_path,
        result.as_ref().err().cloned(),
    )
    .await;
    result
}

async fn upload_to_peer(
    s: &Arc<Service>,
    connection: &Connection,
    id: &str,
    offer: &Offer,
    body: reqwest::Body,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let response = connection
        .client
        .post(format!("{}/v1/offers", connection.base))
        .timeout(OFFER_TTL + Duration::from_secs(10))
        .json(&offer)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() && !e.is_connect() {
                TRANSFER_EXPIRED.into()
            } else {
                err(e)
            }
        })?;
    let permit: Permit = match response.status() {
        StatusCode::FORBIDDEN => return Err(TRANSFER_REJECTED.into()),
        StatusCode::REQUEST_TIMEOUT => return Err(TRANSFER_EXPIRED.into()),
        StatusCode::SERVICE_UNAVAILABLE => return Err("对方已关闭接收或确认已中断".into()),
        _ => small_json(response).await?,
    };
    if Uuid::parse_str(&permit.id).is_err() || Uuid::parse_str(&permit.token).is_err() {
        return Err("对方返回无效的传输凭证".into());
    }
    if offer.kind == "file" {
        s.inner.lock().unwrap().transfers.insert(
            id.to_owned(),
            Transfer {
                cancel: cancel.clone(),
                sender: None,
            },
        );
    }
    s.update(id, 0, "transferring", None);
    // Track streamed bytes without buffering the file in memory.
    let weak = Arc::downgrade(s);
    let progress_id = id.to_owned();
    let mut sent = 0u64;
    let stream = body.into_data_stream().map_ok(move |chunk| {
        sent += chunk.len() as u64;
        if let Some(s) = weak.upgrade() {
            s.update(&progress_id, sent, "transferring", None);
        }
        chunk
    });
    let url = format!("{}/v1/upload/{}", connection.base, permit.id);
    let upload = async {
        let response = connection
            .client
            .put(&url)
            .bearer_auth(&permit.token)
            .header(reqwest::header::CONTENT_LENGTH, offer.size)
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await
            .map_err(err)?;
        if response.status() == StatusCode::CONFLICT {
            return Err(TRANSFER_CANCELLED.into());
        }
        let _: bool = small_json(response).await?;
        Ok::<(), String>(())
    };
    tokio::pin!(upload);
    tokio::select! {
        result = &mut upload => result,
        _ = cancel.cancelled() => {
            let request = connection.client.delete(&url).bearer_auth(&permit.token).timeout(Duration::from_secs(3)).send();
            tokio::select! {
                result = &mut upload => result,
                response = request => match response {
                    Ok(response) if response.status() == StatusCode::FORBIDDEN => upload.await,
                    _ => Err(TRANSFER_CANCELLED.into()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_names_cannot_escape_inbox() {
        for name in [
            "../a", "..", "/tmp/a", "a\\b", "a\nb", "a:b", "a.", "a ", "",
        ] {
            assert!(safe_name(name).is_err(), "{name:?}");
        }
        assert!(safe_name("报告 2026.pdf").is_ok());
    }
    #[test]
    fn addresses_are_literal_and_have_valid_ports() {
        assert_eq!(address("192.168.1.2").unwrap().port(), 53319);
        assert_eq!(address("192.168.1.2:1234").unwrap().port(), 1234);
        for invalid in [
            "https://example.com",
            "example.com:443",
            "0.0.0.0:1",
            "224.0.0.1:1",
            "192.168.1.1:0",
            "255.255.255.255:42",
        ] {
            assert!(address(invalid).is_err());
        }
    }
    #[test]
    fn offers_are_bounded() {
        let mut offer = Offer {
            sender: "Test".into(),
            sender_id: None,
            kind: "text".into(),
            name: "文本.txt".into(),
            size: MAX_TEXT,
        };
        assert!(offer.validate().is_ok());
        offer.size += 1;
        assert!(offer.validate().is_err());
        offer.kind = "file".into();
        offer.size = MAX_FILE;
        assert!(offer.validate().is_ok());
        offer.size += 1;
        assert!(offer.validate().is_err());
        offer.kind = "folder".into();
        assert!(offer.validate().is_err());
    }

    #[test]
    fn shared_device_name_fits_discovery_fields() {
        let name = "🚀".repeat(80);
        assert!(valid_name(&name));
        let (first, second) = name_parts(&name);
        assert!("name=".len() + first.len() <= u8::MAX as usize);
        assert!("name2=".len() + second.len() <= u8::MAX as usize);
        assert_eq!(format!("{first}{second}"), name);
    }
}

#[cfg(test)]
mod tests_network;
