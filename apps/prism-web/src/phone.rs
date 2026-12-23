//! Private phone camera loopback over a WebSocket. The viewer displays only
//! frames decoded by the Prism SDK receiver.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Cursor, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering::Relaxed},
    mpsc,
};
use std::time::{Duration, Instant};

use axum::{
    Extension, Router,
    body::Bytes,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
    serve::ListenerExt,
};
use axum_server::tls_rustls::RustlsConfig;
use image::{ExtendedColorType, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use prism_sdk::{CodecKind, KeyIdentity, Receiver, SdkError, Sender, StreamConfig, VideoFrame};
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints,
};
use rustls::{
    ServerConfig,
    crypto::ring,
    pki_types::PrivatePkcs8KeyDer,
    sign::{CertifiedKey, SingleCertAndKey},
};
use serde_json::json;
use subtle::ConstantTimeEq;
use time::{Duration as CertDuration, OffsetDateTime};
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::{flags, hex_lower, http, lan_ip, parse_addr, sha256};

const CAMERA_WIDTH: u32 = crate::WIDTH as u32;
const CAMERA_HEIGHT: u32 = crate::HEIGHT as u32;
type PictureSize = (u32, u32);
const CAMERA_FPS: u16 = 30;
const INGRESS_INTERVAL: Duration = Duration::from_millis(25);
const MAX_JPEG: usize = 2 * 1024 * 1024;
const CAMERA_TIMEOUT: Duration = Duration::from_secs(8);
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const VIEW: &str = include_str!("phone/watch.html");
const SEND: &str = include_str!("phone/send.html");
const JS: &str = include_str!("phone/camera.js");
const CSS: &str = include_str!("phone/style.css");

#[derive(Clone)]
struct Preview {
    size: PictureSize,
    generation: u64,
    sequence: u64,
    jpeg: Bytes,
    at: Instant,
    relay_time: Duration,
}

#[derive(Default)]
struct Monitor {
    active: AtomicU64,
    accepted: AtomicU64,
    skipped: AtomicU64,
    sent: AtomicU64,
    decoded: AtomicU64,
    repaired: AtomicU64,
    invalid: AtomicU64,
    latest: watch::Sender<Option<Preview>>,
    error: Mutex<Option<String>>,
}

impl Monitor {
    fn fail(&self, error: String) {
        eprintln!("{error}");
        *self.error.lock().unwrap() = Some(error);
    }
}

struct Capture {
    origin: String,
    token: Zeroizing<String>,
    monitor: Arc<Monitor>,
    queue: CameraQueue,
    lane: tokio::sync::Semaphore,
    next_generation: AtomicU64,
}

struct CameraSession<'a> {
    monitor: &'a Monitor,
}

impl Drop for CameraSession<'_> {
    fn drop(&mut self) {
        self.monitor.latest.send_modify(|latest| {
            self.monitor.active.store(0, Relaxed);
            latest.take();
        });
    }
}

fn browser_response(kind: &'static str, body: impl IntoResponse) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; connect-src 'self'; img-src 'self' blob:; media-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'",
            ),
        ],
        body,
    )
        .into_response()
}

fn capture_router(state: Arc<Capture>) -> Router {
    Router::new()
        .route("/", get(capture_page))
        .route(
            "/camera.js",
            get(|| async { browser_response("text/javascript; charset=utf-8", JS) }),
        )
        .route(
            "/style.css",
            get(|| async { browser_response("text/css; charset=utf-8", CSS) }),
        )
        .route("/camera", get(camera))
        .with_state(state)
}

async fn capture_page(State(capture): State<Arc<Capture>>) -> Response {
    let socket_authority = capture.origin.trim_start_matches("https://");
    let mut response = browser_response("text/html; charset=utf-8", Html(SEND));
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&format!(
            "default-src 'self'; connect-src 'self' wss://{socket_authority}; media-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'"
        ))
        .expect("socket authority is an IP address and optional port"),
    );
    response.headers_mut().insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(self), microphone=()"),
    );
    response
}

fn viewer_router(state: Arc<Monitor>, origin: String) -> Router {
    Router::new()
        .route("/", get(viewer_page))
        .route(
            "/camera.js",
            get(|| async { browser_response("text/javascript; charset=utf-8", JS) }),
        )
        .route(
            "/style.css",
            get(|| async { browser_response("text/css; charset=utf-8", CSS) }),
        )
        .route("/status", get(status))
        .route("/frame.jpg", get(still))
        .route("/preview", get(preview_stream))
        .layer(Extension(origin))
        .with_state(state)
}

async fn viewer_page(Extension(origin): Extension<String>) -> Response {
    let mut response = browser_response("text/html; charset=utf-8", Html(VIEW));
    let authority = origin.trim_start_matches("http://");
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&format!(
            "default-src 'self'; connect-src 'self' ws://{authority}; img-src 'self' blob:; frame-ancestors 'none'; base-uri 'none'"
        ))
        .expect("viewer authority is a loopback IP and port"),
    );
    response
}

async fn preview_stream(
    State(monitor): State<Arc<Monitor>>,
    Extension(origin): Extension<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        != Some(&origin)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let frames = monitor.latest.subscribe();
    ws.max_frame_size(32)
        .max_message_size(32)
        .on_upgrade(move |socket| view_socket(socket, frames))
}

async fn view_socket(mut socket: WebSocket, mut frames: watch::Receiver<Option<Preview>>) {
    let mut last: Option<(u64, u64)> = None;
    let mut ready = false;
    loop {
        let latest = frames.borrow_and_update().clone();
        let generation = latest.as_ref().map(|frame| frame.generation);
        if last.is_some_and(|(previous, _)| Some(previous) != generation) {
            if !reply(&mut socket, "clear").await {
                break;
            }
            last = None;
        }
        if let Some(frame) = latest {
            let key = (frame.generation, frame.sequence);
            if ready && last != Some(key) {
                if !send_message(&mut socket, Message::Binary(frame.jpeg)).await {
                    break;
                }
                last = Some(key);
                ready = false;
            }
        }
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) if text == "next" => ready = true,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => break,
            },
            changed = frames.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }
}

async fn camera(
    State(capture): State<Arc<Capture>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(&capture.origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_frame_size(MAX_JPEG)
        .max_message_size(MAX_JPEG)
        .on_upgrade(move |socket| camera_socket(socket, capture))
}

async fn camera_socket(mut socket: WebSocket, capture: Arc<Capture>) {
    let Ok(Some(Ok(Message::Text(token)))) =
        tokio::time::timeout(REPLY_TIMEOUT, socket.recv()).await
    else {
        return;
    };
    let valid = token.len() == capture.token.len()
        && bool::from(token.as_bytes().ct_eq(capture.token.as_bytes()));
    if !valid {
        reply(&mut socket, "bad-link").await;
        return;
    }
    let Ok(_lane) = capture.lane.try_acquire() else {
        reply(&mut socket, "busy").await;
        return;
    };
    if capture.monitor.error.lock().unwrap().is_some() {
        reply(&mut socket, "relay-error").await;
        return;
    }
    let generation = capture.next_generation.fetch_add(1, Relaxed) + 1;
    capture.monitor.active.store(generation, Relaxed);
    let _session = CameraSession {
        monitor: &capture.monitor,
    };
    if !reply(&mut socket, "ready").await {
        return;
    }
    let mut due = Instant::now();
    while let Ok(Some(Ok(message))) = tokio::time::timeout(CAMERA_TIMEOUT, socket.recv()).await {
        let Message::Binary(jpeg) = message else {
            if matches!(message, Message::Close(_)) {
                break;
            }
            continue;
        };
        if capture.monitor.error.lock().unwrap().is_some() {
            reply(&mut socket, "relay-error").await;
            break;
        }
        let now = Instant::now();
        if due > now + INGRESS_INTERVAL {
            capture.monitor.skipped.fetch_add(1, Relaxed);
            if !reply(&mut socket, "skip").await {
                break;
            }
            continue;
        }
        due = due.max(now) + INGRESS_INTERVAL;
        if !jpeg_reader(&jpeg)
            .and_then(|reader| reader.into_dimensions().ok())
            .is_some_and(camera_size)
        {
            capture.monitor.invalid.fetch_add(1, Relaxed);
            reply(&mut socket, "bad-frame").await;
            break;
        }
        let Ok(replaced) = capture.queue.offer(CameraFrame {
            generation,
            arrived: now,
            jpeg,
        }) else {
            reply(&mut socket, "relay-error").await;
            break;
        };
        capture.monitor.accepted.fetch_add(1, Relaxed);
        if replaced {
            capture.monitor.skipped.fetch_add(1, Relaxed);
        }
        if !reply(&mut socket, "accepted").await {
            break;
        }
    }
}

async fn reply(socket: &mut WebSocket, message: &'static str) -> bool {
    send_message(socket, Message::text(message)).await
}

async fn send_message(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        tokio::time::timeout(REPLY_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

fn jpeg_reader(jpeg: &[u8]) -> Option<ImageReader<Cursor<&[u8]>>> {
    if jpeg.len() > MAX_JPEG {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(jpeg), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(CAMERA_WIDTH);
    limits.max_image_height = Some(CAMERA_WIDTH);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    Some(reader)
}

fn camera_size((w, h): PictureSize) -> bool {
    matches!(
        (w.max(h), w.min(h)),
        (CAMERA_WIDTH, CAMERA_HEIGHT) | (1280, 720) | (960, 540) | (640, 360)
    )
}

fn decode_jpeg(jpeg: &[u8], pts: u32) -> Option<(VideoFrame, PictureSize)> {
    let size = jpeg_reader(jpeg)?.into_dimensions().ok()?;
    if !camera_size(size) {
        return None;
    }
    // Rotate portrait pictures into the SDK's landscape geometry without letterboxing.
    let image = jpeg_reader(jpeg)?.decode().ok()?;
    let rgba = if size.1 > size.0 {
        image.rotate90()
    } else {
        image
    }
    .into_rgba8();
    let frame = http::rgba_to_frame(
        rgba.width() as u16,
        rgba.height() as u16,
        rgba.as_raw(),
        pts,
    )?;
    Some((frame, size))
}

fn encode_preview(
    frame: &VideoFrame,
    (width, height): PictureSize,
) -> Result<Bytes, image::ImageError> {
    let cols = width.max(height) as usize;
    let rows = width.min(height) as usize;
    let mut rgb = Vec::with_capacity(cols * rows * 3);
    let w = usize::from(frame.width);
    let h = usize::from(frame.height);
    for row in 0..rows {
        let y_row = (row * h).div_ceil(rows);
        for col in 0..cols {
            let x = (col * w).div_ceil(cols);
            let luma = (i32::from(frame.y[y_row * w + x]) - 16) * 298;
            let index = y_row * (w / 2) + x / 2;
            let u = i32::from(frame.u[index]) - 128;
            let v = i32::from(frame.v[index]) - 128;
            let sample = |n: i32| ((n + 128) >> 8).clamp(0, 255) as u8;
            rgb.extend([
                sample(luma + 409 * v),
                sample(luma - 100 * u - 208 * v),
                sample(luma + 516 * u),
            ]);
        }
    }
    if height > width {
        let landscape = image::RgbImage::from_raw(height, width, rgb).expect("packed RGB");
        rgb = image::imageops::rotate270(&landscape).into_raw();
    }
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 94).encode(
        &rgb,
        width,
        height,
        ExtendedColorType::Rgb8,
    )?;
    Ok(Bytes::from(bytes))
}

async fn status(State(monitor): State<Arc<Monitor>>) -> Response {
    let latest = monitor.latest.borrow();
    let generation = monitor.active.load(Relaxed);
    let shown = latest
        .as_ref()
        .filter(|frame| generation != 0 && generation == frame.generation);
    let body = json!({
        "active": generation != 0,
        "sequence": shown.map(|frame| frame.sequence),
        "size": shown.map(|frame| frame.size),
        "age_ms": shown.map(|frame| frame.at.elapsed().as_millis() as u64),
        "relay_ms": shown.map(|frame| frame.relay_time.as_millis() as u64),
        "accepted": monitor.accepted.load(Relaxed),
        "skipped": monitor.skipped.load(Relaxed),
        "sent": monitor.sent.load(Relaxed),
        "decoded": monitor.decoded.load(Relaxed),
        "repaired": monitor.repaired.load(Relaxed),
        "invalid": monitor.invalid.load(Relaxed),
        "error": *monitor.error.lock().unwrap(),
    });
    browser_response("application/json", axum::Json(body))
}

async fn still(State(monitor): State<Arc<Monitor>>) -> Response {
    let latest = monitor.latest.borrow();
    let generation = monitor.active.load(Relaxed);
    if let Some(frame) = latest
        .as_ref()
        .filter(|frame| generation != 0 && frame.generation == generation)
    {
        return browser_response("image/jpeg", frame.jpeg.clone());
    }
    browser_response("image/jpeg", StatusCode::NO_CONTENT)
}

struct CameraFrame {
    generation: u64,
    arrived: Instant,
    jpeg: Bytes,
}

struct CameraQueue {
    pending: Arc<Mutex<Option<CameraFrame>>>,
    wake: mpsc::SyncSender<()>,
}

impl CameraQueue {
    fn new() -> (Self, mpsc::Receiver<()>) {
        let (wake, receiver) = mpsc::sync_channel(1);
        let queue = Self {
            pending: Arc::default(),
            wake,
        };
        (queue, receiver)
    }

    fn offer(&self, frame: CameraFrame) -> Result<bool, ()> {
        let mut pending = self.pending.lock().unwrap();
        let replaced = pending.replace(frame).is_some();
        match self.wake.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => Ok(replaced),
            Err(mpsc::TrySendError::Disconnected(())) => {
                pending.take();
                Err(())
            }
        }
    }
}

#[derive(Clone, Copy)]
struct FrameOrigin {
    size: PictureSize,
    pts: u32,
    generation: u64,
    arrived: Instant,
}

fn bridge(monitor: &Arc<Monitor>) -> Result<CameraQueue, String> {
    let tx_key = KeyIdentity::generate().map_err(|e| e.to_string())?;
    let rx_key = KeyIdentity::generate().map_err(|e| e.to_string())?;
    let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let config = |key, peer| {
        let mut cfg = StreamConfig::default_1080p60(loopback, key, peer, CodecKind::Lossless);
        cfg.fps_num = CAMERA_FPS;
        cfg
    };
    let mut tx_cfg = config(tx_key, rx_key.public_key());
    let bound = Receiver::bind(config(rx_key, tx_cfg.local_identity.public_key()))
        .map_err(|e| e.to_string())?;
    tx_cfg.peer_addr = Some(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        bound.local_port().map_err(|e| e.to_string())?,
    )));

    let (writer, wake) = CameraQueue::new();
    let pending = Arc::clone(&writer.pending);
    let ids = Arc::new(Mutex::new(
        std::collections::VecDeque::<FrameOrigin>::with_capacity(8),
    ));
    let rx_monitor = Arc::clone(monitor);
    let rx_ids = Arc::clone(&ids);
    std::thread::Builder::new()
        .name("prism-phone-rx".into())
        .spawn(move || {
            let receive = || -> Result<(), String> {
                let mut receiver = bound.accept().map_err(|e| e.to_string())?;
                loop {
                    match receiver.recv_frame(100) {
                        Ok(Some(picture)) => {
                            let sequence = rx_monitor.decoded.fetch_add(1, Relaxed) + 1;
                            rx_monitor
                                .repaired
                                .store(receiver.stats().strips_repaired, Relaxed);
                            let origin = rx_ids
                                .lock()
                                .unwrap()
                                .iter()
                                .rev()
                                .find(|entry| entry.pts == picture.pts_90khz)
                                .copied();
                            if let Some(origin) = origin
                                .filter(|entry| entry.generation == rx_monitor.active.load(Relaxed))
                            {
                                let jpeg = encode_preview(&picture.frame, origin.size)
                                    .map_err(|e| e.to_string())?;
                                let at = Instant::now();
                                rx_monitor.latest.send_if_modified(|latest| {
                                    if origin.generation != rx_monitor.active.load(Relaxed) {
                                        return false;
                                    }
                                    *latest = Some(Preview {
                                        size: origin.size,
                                        generation: origin.generation,
                                        sequence,
                                        jpeg,
                                        at,
                                        relay_time: at.duration_since(origin.arrived),
                                    });
                                    true
                                });
                            }
                        }
                        Ok(None) => {}
                        Err(SdkError::Closed) => return Ok(()),
                        Err(e) => return Err(e.to_string()),
                    }
                }
            };
            if let Err(e) = receive() {
                rx_monitor.fail(format!("Prism receiver: {e}"));
            }
        })
        .map_err(|e| e.to_string())?;

    let tx_monitor = Arc::clone(monitor);
    std::thread::Builder::new()
        .name("prism-phone-tx".into())
        .spawn(move || {
            let send = || -> Result<(), String> {
                let started = Instant::now();
                let mut sender = Sender::connect(tx_cfg).map_err(|e| e.to_string())?;
                loop {
                    match wake.recv_timeout(Duration::from_millis(100)) {
                        Ok(()) => {
                            let Some(input) = pending.lock().unwrap().take() else {
                                continue;
                            };
                            if input.generation != tx_monitor.active.load(Relaxed) {
                                continue;
                            }
                            let pts = (input.arrived.saturating_duration_since(started).as_micros()
                                * 90
                                / 1000) as u32;
                            let Some((frame, size)) = decode_jpeg(&input.jpeg, pts) else {
                                tx_monitor.invalid.fetch_add(1, Relaxed);
                                continue;
                            };
                            if input.generation != tx_monitor.active.load(Relaxed) {
                                continue;
                            }
                            let mut in_flight = ids.lock().unwrap();
                            if in_flight.len() == 8 {
                                in_flight.pop_front();
                            }
                            in_flight.push_back(FrameOrigin {
                                size,
                                pts,
                                generation: input.generation,
                                arrived: input.arrived,
                            });
                            drop(in_flight);
                            sender.send_frame(&frame).map_err(|e| e.to_string())?;
                            tx_monitor.sent.fetch_add(1, Relaxed);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            sender.poll_feedback().map_err(|e| e.to_string())?;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    }
                }
            };
            if let Err(e) = send() {
                tx_monitor.fail(format!("Prism sender: {e}"));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(writer)
}

struct PhoneTls {
    root_der: Vec<u8>,
    root_pem: String,
    config: RustlsConfig,
}

fn tls(ip: Ipv4Addr) -> Result<PhoneTls, Box<dyn std::error::Error>> {
    let now = OffsetDateTime::now_utc();
    let mut ca = CertificateParams::default();
    ca.not_before = now - CertDuration::minutes(5);
    ca.not_after = now + CertDuration::days(1);
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    ca.name_constraints = Some(NameConstraints {
        permitted_subtrees: vec![GeneralSubtree::IpAddress(CidrSubnet::V4(
            ip.octets(),
            [255; 4],
        ))],
        excluded_subtrees: vec![],
    });
    ca.distinguished_name
        .push(DnType::CommonName, format!("Prism phone test {ip}"));
    let ca_key = Zeroizing::new(KeyPair::generate()?);
    let root = ca.self_signed(&*ca_key)?;
    let issuer = Issuer::from_params(&ca, &*ca_key);
    let mut server = CertificateParams::new(vec![ip.to_string()])?;
    server
        .distinguished_name
        .push(DnType::CommonName, ip.to_string());
    server.not_before = now - CertDuration::minutes(5);
    server.not_after = now + CertDuration::hours(12);
    server.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    server.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = Zeroizing::new(KeyPair::generate()?);
    let leaf = server.signed_by(&*key, &issuer)?;
    let signing_key =
        ring::sign::any_supported_type(&PrivatePkcs8KeyDer::from(key.serialized_der()).into())?;
    let certified = CertifiedKey::new(vec![leaf.der().clone()], signing_key);
    // Use the application's existing rustls ring provider for the local demo.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(certified)));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(PhoneTls {
        root_der: root.der().to_vec(),
        root_pem: root.pem(),
        config: RustlsConfig::from_config(Arc::new(config)),
    })
}

fn create_run_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn write_new(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file: File = options.open(path)?;
    file.write_all(content)
}

pub(crate) fn run(args: &[String]) -> Result<(), String> {
    let options = flags(args);
    let listen = match options.get("listen") {
        Some(addr) => parse_addr(addr)?,
        None => SocketAddr::new(lan_ip(), 8443),
    };
    let IpAddr::V4(ip) = listen.ip() else {
        return Err("Phone demo uses a private IPv4 listen address".into());
    };
    if !(ip.is_private() || ip.is_loopback()) {
        return Err(
            "Phone demo uses a private IPv4 listen address, not a public or wildcard address"
                .into(),
        );
    }
    let watch_port = options
        .get("watch-port")
        .map_or(Ok(8091), |port| port.parse::<u16>())
        .map_err(|_| "Invalid --watch-port".to_owned())?;
    let out = Path::new(
        options
            .get("out")
            .map_or("prism-phone-session", String::as_str),
    );
    let phone_listener = TcpListener::bind(listen).map_err(|e| format!("Bind phone: {e}"))?;
    let watch_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, watch_port))
        .map_err(|e| format!("Bind local viewer: {e}"))?;
    let port = phone_listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();
    let origin = if port == 443 {
        format!("https://{ip}")
    } else {
        format!("https://{ip}:{port}")
    };
    let watch_addr = watch_listener.local_addr().map_err(|e| e.to_string())?;
    let tls = tls(ip).map_err(|e| e.to_string())?;
    let mut random = Zeroizing::new([0; 24]);
    getrandom::fill(&mut *random).map_err(|e| e.to_string())?;
    let token = Zeroizing::new(hex_lower(&*random));
    create_run_dir(out).map_err(|e| format!("Create new run directory {}: {e}", out.display()))?;
    write_new(&out.join("prism-phone-ca.cer"), &tls.root_der).map_err(|e| e.to_string())?;
    write_new(&out.join("prism-phone-ca.pem"), tls.root_pem.as_bytes())
        .map_err(|e| e.to_string())?;
    let share_link = Zeroizing::new(format!("{origin}/#{}\n", token.as_str()));
    write_new(&out.join("phone-link.txt"), share_link.as_bytes()).map_err(|e| e.to_string())?;
    drop(share_link);
    println!("Phone link file: {}", out.join("phone-link.txt").display());
    println!("Local video: http://{watch_addr}/");
    println!(
        "Transfer this CA certificate to the phone over a trusted channel: {}",
        out.join("prism-phone-ca.cer").display()
    );
    println!("CA SHA-256: {}", hex_lower(&sha256(&tls.root_der)));

    let monitor = Arc::new(Monitor::default());
    let queue = bridge(&monitor)?;
    let phone = capture_router(Arc::new(Capture {
        origin,
        token,
        monitor: Arc::clone(&monitor),
        queue,
        lane: tokio::sync::Semaphore::new(1),
        next_generation: AtomicU64::new(0),
    }));
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        watch_listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let watch_listener = tokio::net::TcpListener::from_std(watch_listener).map_err(|e| e.to_string())?
            .tap_io(|stream| {
                let _ = stream.set_nodelay(true);
            });
        tokio::select! {
            result = http::serve_rustls(phone_listener, phone, tls.config) => result,
            result = axum::serve(watch_listener, viewer_router(monitor, format!("http://{watch_addr}"))) => result.map_err(|e| e.to_string()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 80)
            .encode(
                &vec![120; width as usize * height as usize * 3],
                width,
                height,
                ExtendedColorType::Rgb8,
            )
            .unwrap();
        bytes
    }

    #[test]
    fn camera_rejects_bad_frame_dimensions_before_the_sdk() {
        assert!(decode_jpeg(&jpeg(20, 20), 0).is_none());
        assert!(decode_jpeg(&jpeg(1024, 540), 0).is_none());
        assert!(decode_jpeg(&[0; 32], 0).is_none());
    }

    #[test]
    fn hd_preview_preserves_fine_detail_and_orientation() {
        // Two-pixel stripes disappear when a portrait is fitted into a 540p box.
        let stripes = [32, 32, 224, 224].repeat(1080 * 1920 / 4);
        let mut input = Vec::new();
        JpegEncoder::new_with_quality(&mut input, 92)
            .encode(&stripes, 1080, 1920, ExtendedColorType::L8)
            .unwrap();
        let (frame, size) = decode_jpeg(&input, 0).unwrap();
        assert_eq!(size, (1080, 1920));
        let jpeg = encode_preview(&frame, size).unwrap();
        let output = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
            .unwrap()
            .into_luma8();
        assert_eq!(output.dimensions(), size);
        for x in 0..1080 {
            assert!(output.get_pixel(x, 900)[0].abs_diff(stripes[x as usize]) < 10);
        }
    }

    #[test]
    fn reduced_camera_input_keeps_the_sdk_geometry() {
        let (frame, _) = decode_jpeg(&jpeg(640, 360), 123).unwrap();
        assert_eq!((frame.width, frame.height), (1920, 1080));
        assert_eq!(frame.pts_90khz, 123);
        assert!(decode_jpeg(&jpeg(640, 480), 123).is_none());
        assert!(decode_jpeg(&jpeg(1920, 1920), 123).is_none());
        for size in [(1280, 720), (720, 1280), (960, 540)] {
            assert!(camera_size(size));
        }
    }

    #[test]
    fn camera_queue_replaces_unsent_frames_under_load() {
        let (input, wake) = CameraQueue::new();
        let pending = Arc::clone(&input.pending);
        let offer = |label| {
            input.offer(CameraFrame {
                generation: 1,
                arrived: Instant::now(),
                jpeg: Bytes::from_static(label),
            })
        };
        assert_eq!(offer(b"old"), Ok(false));
        assert_eq!(offer(b"newest"), Ok(true));
        wake.try_recv().unwrap();
        assert_eq!(pending.lock().unwrap().take().unwrap().jpeg, b"newest"[..]);
        assert!(wake.try_recv().is_err());
        drop(wake);
        assert_eq!(offer(b"closed"), Err(()));
    }

    #[tokio::test]
    async fn the_lan_page_does_not_expose_the_link_secret_or_monitor() {
        let monitor = Arc::new(Monitor::default());
        let (queue, _) = CameraQueue::new();
        let token = "a".repeat(48);
        let app = capture_router(Arc::new(Capture {
            origin: "https://192.168.1.2:8443".into(),
            token: Zeroizing::new(token.clone()),
            monitor: Arc::clone(&monitor),
            queue,
            lane: tokio::sync::Semaphore::new(1),
            next_generation: AtomicU64::new(0),
        }));
        let request = |path: &str| Request::builder().uri(path).body(Body::empty()).unwrap();
        let page = app.clone().oneshot(request("/")).await.unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()[header::CACHE_CONTROL], "no-store");
        let html = axum::body::to_bytes(page.into_body(), 4096).await.unwrap();
        assert!(!String::from_utf8_lossy(&html).contains(&token));
        for path in ["/status", "/frame.jpg", "/preview"] {
            let response = app.clone().oneshot(request(path)).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        let still = viewer_router(monitor, "http://127.0.0.1:8091".into())
            .oneshot(request("/frame.jpg"))
            .await
            .unwrap();
        assert_eq!(still.status(), StatusCode::NO_CONTENT);
        assert_eq!(still.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[test]
    fn phone_jpeg_can_complete_a_real_prism_round_trip() {
        let monitor = Arc::new(Monitor::default());
        let input = bridge(&monitor).unwrap();
        monitor.active.store(1, Relaxed);
        input
            .offer(CameraFrame {
                generation: 1,
                arrived: Instant::now(),
                jpeg: Bytes::from(jpeg(CAMERA_WIDTH, CAMERA_HEIGHT)),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(frame) = monitor.latest.borrow().as_ref() {
                let output =
                    image::load_from_memory_with_format(&frame.jpeg, ImageFormat::Jpeg).unwrap();
                assert_eq!(
                    (CAMERA_WIDTH, CAMERA_HEIGHT),
                    (output.width(), output.height())
                );
                assert_eq!(1, frame.generation);
                assert_eq!(1, monitor.decoded.load(Relaxed));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no frame returned from Prism receiver"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
