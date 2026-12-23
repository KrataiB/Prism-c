//! Multi-device video hub with an HTTP control page.
//!
//! One process on the LAN runs:
//!
//! - an **axum HTTP server** on `IP:PORT` that lists every device slot with
//!   its UDP ports, keys and copy-paste commands,
//! - **Prism slots**: each slot has one *sender* port (a device sends video to
//!   the hub) and one *viewer* port (a device receives from the hub). Every
//!   complete frame received on any sender port is re-sent to every connected
//!   viewer, so N devices share one 1080p 4:2:2 stream, and
//! - on macOS, a native **egui window** (eframe) with the live slot state and
//!   copyable commands; `--no-window` keeps the hub headless.
//!
//! ```text
//!  sender device --UDP:base+i-->  hub  --UDP:base+slots+i-->  viewer device
//!        ^                          |                              ^
//!        +----------------- HTTP page IP:PORT --------------------+
//! ```
//!
//! Prism sessions are one-directional: the dialer sends, the binder receives.
//! So senders dial the hub, while viewers bind a UDP port, announce it to the
//! HTTP server (`POST /api/join`), and the hub dials them. Prism's Noise IK
//! handshake also needs both static public keys up front, so the hub generates
//! one identity per direction and the page hands each device its key.
//!
//! ```text
//! prism-web hub  [--port 9000] [--http 127.0.0.1:8080] [--slots 4] [--tls] [--no-window]
//! prism-web send --peer IP:PORT --key HEX --peer-pub HEX [--input FILE.pxv] [--frames N]
//! prism-web view --hub IP:PORT --key HEX --peer-pub HEX --slot N [--output DIR] [--frames N]
//! ```

mod http;
mod phone;
#[cfg(target_os = "macos")]
mod ui;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use prism_sdk::{
    CodecKind, KeyIdentity, Receiver, Sender, StreamConfig, VideoFrame, parse_public_key_hex,
};

/// Snapshot of one slot's counters for the HTTP JSON and the egui window.
fn status_fields(st: &SlotStatus) -> (bool, bool, u64, u64) {
    (
        st.sender_connected.load(Ordering::Relaxed),
        st.viewer_connected.load(Ordering::Relaxed),
        st.frames_in.load(Ordering::Relaxed),
        st.frames_out.load(Ordering::Relaxed),
    )
}

const WIDTH: u16 = 1920;
const HEIGHT: u16 = 1080;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("hub") => cmd_hub(&args[1..]),
        Some("phone") => phone::run(&args[1..]),
        Some("send") => cmd_send(&args[1..]),
        Some("view") => cmd_view(&args[1..]),
        _ => {
            usage();
            return;
        }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn usage() {
    println!(
        "Usage:\n  \
         prism-web phone [--listen LAN_IP:8443] [--watch-port 8091] [--out NEW_DIR]\n  \
         prism-web hub  [--port 9000] [--http 127.0.0.1:8080] [--slots 4] [--keys-dir DIR] [--tls] [--no-window]\n  \
         prism-web send --peer IP:PORT --key-file PATH --peer-pub PUB_HEX [--input FILE.pxv] [--frames N]\n  \
         prism-web view --hub IP:PORT --key-file PATH --peer-pub PUB_HEX --slot N [--output FILE.pxv|DIR] [--frames N] [--tls [--hub-cert SHA256]] [--show]\n\n\
         phone shares a phone camera to a Mac-only Prism monitor over local Wi-Fi\n\
         hub   HTTP(S) page + UDP slots that relay video between devices\n\
               (--tls serves self-signed HTTPS, required for the phone camera)\n\
         send  plays a .pxv file or the synthetic test pattern to the hub\n\
         view  receives video from the hub (announces itself over HTTP, media over UDP);\n\
               --show displays it in a window instead of only writing files"
    );
}

/// Parses `--flag value` pairs; a bare `--flag` (or one followed by another
/// flag) is a boolean switch stored as an empty value.
fn flags(args: &[String]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        if let Some(flag) = args[i].strip_prefix("--") {
            let value = args
                .get(i + 1)
                .filter(|v| !v.starts_with("--"))
                .cloned()
                .unwrap_or_default();
            i += if value.is_empty() { 1 } else { 2 };
            map.insert(flag.to_owned(), value);
        } else {
            i += 1;
        }
    }
    map
}

fn parse_addr(s: &str) -> Result<SocketAddr, String> {
    s.parse().map_err(|_| format!("invalid IP:PORT: {s}"))
}

/// The local IP the OS would use to reach `target` (a UDP connect sends no
/// packets), falling back to the primary LAN address.
fn route_ip(target: IpAddr) -> IpAddr {
    let probe = || -> std::io::Result<IpAddr> {
        let s = UdpSocket::bind("0.0.0.0:0")?;
        s.connect(SocketAddr::new(target, 53))?;
        Ok(s.local_addr()?.ip())
    };
    probe().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// Primary LAN address, found by asking the OS which local IP reaches a
/// public address.
fn lan_ip() -> IpAddr {
    route_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
}

// ------------------------------------------------------------------ hub -----

/// One device slot: ports and the identities used on each side.
struct SlotInfo {
    index: usize,
    send_port: u16,
    view_port: u16,
    /// Hub identity that accepts the sending device.
    hub_rx_public: String,
    hub_rx_secret: String,
    /// Hub identity that serves the viewing device.
    hub_tx_public: String,
    hub_tx_secret: String,
    /// Identity the sending device must use (never sent over HTTP).
    #[cfg(test)]
    device_send_secret: String,
    device_send_public: String,
    /// Identity the viewing device must use (never sent over HTTP).
    #[cfg(test)]
    device_view_secret: String,
    device_view_public: String,
}

/// Live per-slot counters shown on the page.
#[derive(Default)]
struct SlotStatus {
    sender_connected: AtomicBool,
    viewer_connected: AtomicBool,
    frames_in: AtomicU64,
    frames_out: AtomicU64,
}

struct Hub {
    /// The HTTP address clients should use: the LAN IP when bound to a
    /// wildcard, otherwise exactly the address the server bound.
    http_host: String,
    slots: Vec<SlotInfo>,
    status: Vec<Arc<SlotStatus>>,
    /// Where the HTTP `/api/join` handler delivers a viewer's UDP address.
    join_txs: Vec<mpsc::Sender<SocketAddr>>,
    /// Where the browser camera feed (`/api/cam`) delivers frames per slot.
    camera_txs: Vec<mpsc::SyncSender<VideoFrame>>,
    http_port: u16,
    /// Whether the page is served over HTTPS (needed for the phone camera).
    https: bool,
    started: std::time::Instant,
}

fn cmd_hub(args: &[String]) -> Result<(), String> {
    let f = flags(args);
    let base_port: u16 = f
        .get("port")
        .map(|p| p.parse().map_err(|_| "invalid --port".to_owned()))
        .transpose()?
        .unwrap_or(9000);
    let http_addr = parse_addr(f.get("http").map_or("127.0.0.1:8080", String::as_str))?;
    if !f.contains_key("tls") && !http_addr.ip().is_loopback() {
        return Err(
            "--tls is required when --http binds a non-loopback address (the hub \
             page and slot keys must not be exposed over plain HTTP)"
                .to_owned(),
        );
    }
    let slot_count: usize = f
        .get("slots")
        .map(|n| n.parse().map_err(|_| "invalid --slots".to_owned()))
        .transpose()?
        .unwrap_or(4);
    if slot_count == 0 || usize::from(base_port) + 2 * slot_count > usize::from(u16::MAX) {
        return Err("--slots and --port out of range".to_owned());
    }

    let keys_dir = f.get("keys-dir").map(std::path::PathBuf::from);
    if let Some(dir) = &keys_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let mut slots = Vec::with_capacity(slot_count);
    for i in 0..slot_count {
        let fresh = || KeyIdentity::generate().map_err(|e| e.to_string());
        let (hub_rx, hub_tx, dev_send, dev_view) = (fresh()?, fresh()?, fresh()?, fresh()?);
        if let Some(dir) = &keys_dir {
            dev_send
                .save(dir.join(format!("slot-{i}-sender.key")), true)
                .map_err(|e| e.to_string())?;
            dev_view
                .save(dir.join(format!("slot-{i}-viewer.key")), true)
                .map_err(|e| e.to_string())?;
        }
        let port = |n: usize| base_port + u16::try_from(n).unwrap_or(u16::MAX);
        slots.push(SlotInfo {
            index: i,
            send_port: port(i),
            view_port: port(slot_count + i),
            hub_rx_public: hub_rx.public_hex(),
            hub_rx_secret: hub_rx.secret_hex().to_string(),
            hub_tx_public: hub_tx.public_hex(),
            hub_tx_secret: hub_tx.secret_hex().to_string(),
            device_send_public: dev_send.public_hex(),
            #[cfg(test)]
            device_send_secret: dev_send.secret_hex().to_string(),
            device_view_public: dev_view.public_hex(),
            #[cfg(test)]
            device_view_secret: dev_view.secret_hex().to_string(),
        });
    }

    let listener =
        std::net::TcpListener::bind(http_addr).map_err(|e| format!("bind {http_addr}: {e}"))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    let http_port = local.port();
    let http_host = if local.ip().is_unspecified() {
        lan_ip().to_string()
    } else {
        local.ip().to_string()
    };

    let mut join_txs = Vec::with_capacity(slot_count);
    let mut join_queues = Vec::with_capacity(slot_count);
    for _ in 0..slot_count {
        let (tx, rx) = mpsc::channel::<SocketAddr>();
        join_txs.push(tx);
        join_queues.push(rx);
    }

    // Phone cameras stream here; bounded queues prevent OOM when viewers lag.
    let mut camera_txs = Vec::with_capacity(slot_count);
    let mut camera_queues = Vec::with_capacity(slot_count);
    for _ in 0..slot_count {
        let (tx, rx) = mpsc::sync_channel::<VideoFrame>(2);
        camera_txs.push(tx);
        camera_queues.push(rx);
    }

    // HTTPS is optional (`--tls`): browsers only allow camera access on a
    // secure origin, but plain HTTP keeps working for everything else.
    let tls = if f.contains_key("tls") {
        Some(
            rcgen::generate_simple_self_signed(vec![http_host.clone()])
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };

    let hub = Arc::new(Hub {
        http_host,
        slots,
        status: (0..slot_count)
            .map(|_| Arc::new(SlotStatus::default()))
            .collect(),
        join_txs,
        camera_txs,
        http_port,
        https: tls.is_some(),
        started: std::time::Instant::now(),
    });

    let scheme = if hub.https { "https" } else { "http" };
    println!("HTTP page: {scheme}://{}:{http_port}/", hub.http_host);
    if let Some(key) = &tls {
        println!(
            "TLS certificate sha256: {} (pass it to view as --hub-cert)",
            hex_lower(&sha256(key.cert.der()))
        );
    }
    let last_send = base_port + u16::try_from(slot_count - 1).unwrap_or(0);
    let first_view = base_port + u16::try_from(slot_count).unwrap_or(0);
    let last_view = base_port + u16::try_from(2 * slot_count - 1).unwrap_or(0);
    println!(
        "UDP slots: {slot_count} (sender ports {base_port}..={last_send}, viewer ports {first_view}..={last_view})"
    );

    // Each slot has its own isolated bounded relay channel so multiple cameras
    // never interleave colliding frame_ids into a single viewer stream.
    let mut viewer_txs: Vec<mpsc::SyncSender<VideoFrame>> = Vec::with_capacity(slot_count);
    let mut viewer_queues = Vec::with_capacity(slot_count);
    for _ in 0..slot_count {
        let (tx, rx) = mpsc::sync_channel::<VideoFrame>(2);
        viewer_txs.push(tx);
        viewer_queues.push(rx);
    }

    for (i, rx) in viewer_queues.into_iter().enumerate() {
        let slot = &hub.slots[i];
        let view_port = slot.view_port;
        let hub_tx_secret = slot.hub_tx_secret.clone();
        let device_view_public = slot.device_view_public.clone();
        let join_rx = join_queues.remove(0);
        let status = Arc::clone(&hub.status[i]);
        thread::spawn(move || {
            viewer_loop(
                view_port,
                &hub_tx_secret,
                &device_view_public,
                &join_rx,
                &rx,
                &status,
            );
        });
    }

    for i in 0..slot_count {
        let slot = &hub.slots[i];
        let send_port = slot.send_port;
        let hub_rx_secret = slot.hub_rx_secret.clone();
        let device_send_public = slot.device_send_public.clone();
        let slot_tx = viewer_txs[i].clone();
        let status = Arc::clone(&hub.status[i]);
        thread::spawn(move || {
            sender_loop(
                send_port,
                &hub_rx_secret,
                &device_send_public,
                &slot_tx,
                &status,
            );
        });
    }

    // Camera frames from the phone page enter only their matching slot relay.
    for (i, cam_rx) in camera_queues.into_iter().enumerate() {
        let slot_tx = viewer_txs[i].clone();
        let status = Arc::clone(&hub.status[i]);
        thread::spawn(move || {
            while let Ok(frame) = cam_rx.recv() {
                status.frames_in.fetch_add(1, Ordering::Relaxed);
                let _ = slot_tx.try_send(frame);
            }
        });
    }

    // The egui window owns the main thread (winit requirement), so the axum
    // server runs on its own tokio runtime in a background thread. The UDP
    // slots above stay plain OS threads: the Prism SDK is not async.
    let app = http::router(Arc::clone(&hub));
    let url = format!("{}:{http_port}", local.ip());
    thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Runtime::new() else {
            eprintln!("HTTP server: cannot start tokio runtime");
            return;
        };
        rt.block_on(async move {
            if let Some(key) = tls {
                http::serve_https(
                    listener,
                    app,
                    key.cert.pem().into_bytes(),
                    key.signing_key.serialize_pem().into_bytes(),
                )
                .await
            } else {
                listener.set_nonblocking(true).map_err(|e| e.to_string())?;
                axum::serve(
                    tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .map_err(|e| e.to_string())
            }
        })
        .unwrap_or_else(|e| eprintln!("HTTP server on {url}: {e}"));
    });

    // Keep serving until the process is killed; on macOS closing the hub window
    // exits cleanly instead of leaving a headless zombie process behind.
    #[cfg(target_os = "macos")]
    let window = !f.contains_key("no-window");
    #[cfg(target_os = "macos")]
    if window {
        match ui::run(Arc::clone(&hub)) {
            Ok(()) => std::process::exit(0),
            Err(e) => eprintln!("hub window unavailable ({e}); serving headless"),
        }
    }
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

/// Accepts sending devices repeatedly and relays every complete frame to this
/// slot's viewer channel without blocking or exhausting memory.
fn sender_loop(
    port: u16,
    hub_rx_secret: &str,
    device_send_public: &str,
    viewer_tx: &mpsc::SyncSender<VideoFrame>,
    status: &SlotStatus,
) {
    println!("slot sender: waiting for a device on UDP {port}");
    loop {
        let run = || -> Result<(), String> {
            let id = KeyIdentity::from_secret_hex(hub_rx_secret).map_err(|e| e.to_string())?;
            let peer = parse_public_key_hex(device_send_public).map_err(|e| e.to_string())?;
            let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
            let cfg = StreamConfig::default_1080p60(bind, id, peer, CodecKind::Lossless);
            let mut rx = Receiver::bind_and_accept(cfg).map_err(|e| e.to_string())?;
            status.sender_connected.store(true, Ordering::Relaxed);
            println!("slot sender: device connected on UDP {port}");
            loop {
                match rx.recv_frame(1000) {
                    Ok(Some(frame)) => {
                        status.frames_in.fetch_add(1, Ordering::Relaxed);
                        if frame.is_complete() {
                            let _ = viewer_tx.try_send(frame.frame);
                        }
                    }
                    Ok(None) => {}
                    Err(prism_sdk::SdkError::Closed) => break,
                    Err(e) => return Err(e.to_string()),
                }
            }
            rx.close();
            Ok(())
        };
        if let Err(e) = run() {
            eprintln!("slot sender on {port}: {e}");
        }
        status.sender_connected.store(false, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(200));
    }
}

/// Serves viewing devices: each announces its UDP address over HTTP, then the
/// hub dials it and sends every frame arriving on the relay channel.
fn viewer_loop(
    port: u16,
    hub_tx_secret: &str,
    device_view_public: &str,
    joins: &mpsc::Receiver<SocketAddr>,
    frames: &mpsc::Receiver<VideoFrame>,
    status: &SlotStatus,
) {
    println!("slot viewer: waiting for a device to join via HTTP (UDP {port})");
    while let Ok(addr) = joins.recv() {
        let run = || -> Result<(), String> {
            let id = KeyIdentity::from_secret_hex(hub_tx_secret).map_err(|e| e.to_string())?;
            let peer = parse_public_key_hex(device_view_public).map_err(|e| e.to_string())?;
            let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
            let mut cfg = StreamConfig::default_1080p60(bind, id, peer, CodecKind::Lossless);
            cfg.peer_addr = Some(addr);
            let mut tx = Sender::connect(cfg).map_err(|e| e.to_string())?;
            status.viewer_connected.store(true, Ordering::Relaxed);
            println!("slot viewer: device {addr} connected on UDP {port}");
            // Drain until the viewer goes away (send error); the next join
            // starts a fresh session. While no camera frame arrives, keep
            // polling the session so keepalives, feedback and close are served.
            loop {
                match frames.recv_timeout(Duration::from_millis(250)) {
                    Ok(frame) => {
                        if let Err(e) = tx.send_frame(&frame) {
                            eprintln!("slot viewer on {port}: send failed: {e}");
                            break;
                        }
                        status.frames_out.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Err(e) = tx.poll_feedback() {
                            eprintln!("slot viewer on {port}: session poll failed: {e}");
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            tx.close();
            Ok(())
        };
        if let Err(e) = run() {
            eprintln!("slot viewer on {port}: {e}");
        }
        status.viewer_connected.store(false, Ordering::Relaxed);
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn page(hub: &Hub) -> String {
    let http = hub.http_port;
    let http_host = &hub.http_host;
    let mut slot_cards = String::new();
    for (s, st) in hub.slots.iter().zip(&hub.status) {
        let sender_ok = if st.sender_connected.load(Ordering::Relaxed) {
            "connected"
        } else {
            "waiting"
        };
        let viewer_ok = if st.viewer_connected.load(Ordering::Relaxed) {
            "connected"
        } else {
            "waiting"
        };
        let _ = std::fmt::Write::write_fmt(
            &mut slot_cards,
            format_args!(
                r#"<div class="card">
  <h2>Device slot {i}</h2>
  <p class="state">Sender: <b>{sender_ok}</b> &middot; Viewer: <b>{viewer_ok}</b> &middot;
     frames in/out: {fin}/{fout}</p>
  <p><b>Send video to this slot</b> (UDP {sp}; private keys are never served over HTTP):</p>
  <code>prism-web send --peer {http_host}:{sp} --key-file &lt;sender.key&gt; --peer-pub {hrxpub}</code>
  <p><b>View video from this slot</b> (announces itself, then receives on UDP {vp}):</p>
  <code>prism-web view --hub {http_host}:{http} --slot {slot} --key-file &lt;viewer.key&gt; --peer-pub {htxpub} --output ./stream.pxv</code>
</div>"#,
                i = s.index + 1,
                slot = s.index,
                sp = s.send_port,
                vp = s.view_port,
                hrxpub = html_escape(&s.hub_rx_public),
                htxpub = html_escape(&s.hub_tx_public),
                fin = st.frames_in.load(Ordering::Relaxed),
                fout = st.frames_out.load(Ordering::Relaxed),
            ),
        );
    }

    let template = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Prism video hub</title>
<style>
  :root { color-scheme: light dark; --fg:#111; --bg:#fff; --card:#f4f5f7; --muted:#777; --accent:#0a7a4a; }
  @media (prefers-color-scheme: dark) { :root { --fg:#eee; --bg:#111; --card:#1c1e22; --muted:#999; --accent:#3d8; } }
  body { font: 16px/1.5 system-ui, sans-serif; color: var(--fg); background: var(--bg); margin: 0 auto; max-width: 780px; padding: 24px 16px 64px; }
  h1 { font-size: 1.6rem; margin: 0 0 4px; }
  h2 { font-size: 1.1rem; margin: 0 0 8px; }
  .sub { color: var(--muted); margin-bottom: 20px; }
  .card { background: var(--card); border-radius: 12px; padding: 16px 20px; margin: 16px 0; }
  code { display: block; font: 13px ui-monospace, monospace; margin: 4px 0 12px; padding: 8px 10px; background: #8881; border-radius: 8px; word-break: break-all; }
  .state { color: var(--muted); }
  .state b { color: var(--accent); }
  button { font: inherit; padding: 10px 16px; border-radius: 8px; border: 0; background: var(--accent); color: #fff; }
  button:disabled { opacity: .5; }
  video { width: 100%; max-width: 480px; border-radius: 8px; background: #000; }
</style>
</head>
<body>
<h1>Prism video hub</h1>
<div class="sub">Share one 1080p 4:2:2 video stream between devices on this network.</div>
<div class="card">
  <b>Open this page on every device:</b>
  <code>__SCHEME__://__HTTP_HOST__:__HTTP__/</code>
  Each device gets its own slot below; a sender in any slot reaches every connected viewer.
  <div id="live" class="state"></div>
</div>
<div class="card">
  <h2>Share this device's camera</h2>
  <p class="state">Your phone sends its camera to slot
  <select id="slot">__SLOT_OPTIONS__</select>, and every connected viewer receives it.</p>
  <video id="preview" playsinline muted></video>
  <p><button id="cam">Start camera</button> <button id="stop" disabled>Stop</button></p>
  <p id="camstate" class="state"></p>
</div>
__SLOTS__
<script>
const $ = (id) => document.getElementById(id);
const setState = (el, text) => { el.textContent = text; };
async function refresh() {
  try {
    const s = await (await fetch('api/status')).json();
    const rows = s.slots.map((x) =>
      `slot ${x.slot + 1}: sender ${x.sender_connected ? 'connected' : 'waiting'}, ` +
      `viewer ${x.viewer_connected ? 'connected' : 'waiting'}, ` +
      `frames in/out ${x.frames_in}/${x.frames_out}`).join(' · ');
    setState($('live'), `up ${s.uptime_s}s · ${rows}`);
  } catch (e) { setState($('live'), 'hub unreachable'); }
}
refresh();
setInterval(refresh, 2000);

let stream = null, socket = null, timer = null;
const canvas = document.createElement('canvas');
$('cam').onclick = async () => {
  try {
    stream = await navigator.mediaDevices.getUserMedia({ video: { width: 640, height: 480 }, audio: false });
  } catch (e) {
    setState($('camstate'), `camera unavailable: ${e.message} (needs HTTPS)`);
    return;
  }
  $('preview').srcObject = stream;
  await $('preview').play();
  const proto = location.protocol === 'https:' ? 'wss' : 'ws';
  socket = new WebSocket(`${proto}://${location.host}/api/cam`);
  socket.binaryType = 'arraybuffer';
  socket.onopen = () => {
    setState($('camstate'), 'streaming');
    $('cam').disabled = true; $('stop').disabled = false;
    timer = setInterval(capture, 66);
  };
  socket.onclose = () => stop();
  socket.onerror = () => setState($('camstate'), 'camera socket error');
};
function capture() {
  if (!socket || socket.readyState !== WebSocket.OPEN) return;
  const v = $('preview');
  if (!v.videoWidth) return;
  canvas.width = v.videoWidth & ~1;
  canvas.height = v.videoHeight & ~1;
  const g = canvas.getContext('2d');
  g.drawImage(v, 0, 0, canvas.width, canvas.height);
  const px = g.getImageData(0, 0, canvas.width, canvas.height).data;
  let bin = '';
  for (let i = 0; i < px.length; i += 0x8000) {
    bin += String.fromCharCode.apply(null, px.subarray(i, i + 0x8000));
  }
  socket.send(JSON.stringify({
    slot: Number($('slot').value),
    w: canvas.width, h: canvas.height, rgba: btoa(bin),
  }));
}
function stop() {
  clearInterval(timer); timer = null;
  if (socket) { socket.close(); socket = null; }
  if (stream) { stream.getTracks().forEach((t) => t.stop()); stream = null; }
  $('preview').srcObject = null;
  $('cam').disabled = false; $('stop').disabled = true;
  setState($('camstate'), 'stopped');
}
$('stop').onclick = stop;
</script>
</body>
</html>"#;
    let mut slot_options = String::new();
    for s in &hub.slots {
        let _ = std::fmt::Write::write_fmt(
            &mut slot_options,
            format_args!(
                r#"<option value="{slot}">{n}</option>"#,
                slot = s.index,
                n = s.index + 1
            ),
        );
    }
    template
        .replace("__SCHEME__", if hub.https { "https" } else { "http" })
        .replace("__HTTP_HOST__", http_host)
        .replace("__HTTP__", &http.to_string())
        .replace("__SLOT_OPTIONS__", &slot_options)
        .replace("__SLOTS__", &slot_cards)
}

// ---------------------------------------------------------- send / view -----

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(data).into()
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Parses a 64-character hex SHA-256 fingerprint (colons and spaces allowed).
fn parse_fingerprint(text: &str) -> Result<[u8; 32], String> {
    let hex: String = text
        .chars()
        .filter(|c| !matches!(c, ':' | ' '))
        .collect::<String>()
        .to_ascii_lowercase();
    let valid = hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit());
    if !valid {
        return Err("--hub-cert must be a 64-character hex SHA-256 fingerprint".to_owned());
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Posts this viewer's UDP port to the hub so it dials back. With `tls` the
/// request goes over HTTPS; `cert_fingerprint` pins the hub certificate.
fn announce(
    hub_http: &str,
    slot: usize,
    port: u16,
    tls: bool,
    cert_fingerprint: Option<&str>,
) -> Result<(), String> {
    let addr = parse_addr(hub_http)?;
    let tcp = TcpStream::connect(addr).map_err(|e| format!("connect {hub_http}: {e}"))?;
    let request = format!(
        "POST /api/join?slot={slot}&port={port} HTTP/1.1\r\nHost: {hub_http}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let mut reader: Box<dyn BufRead> = if tls {
        // The hub's certificate is self-signed, so no chain verification; the
        // join carries no secrets and the media session is authenticated
        // separately by the Prism Noise handshake. A --hub-cert fingerprint
        // pins the certificate when the caller wants to check it.
        // The ring provider is the one this workspace links; its deprecation
        // only concerns new post-quantum suites.
        let pinned = cert_fingerprint.map(parse_fingerprint).transpose()?;
        if pinned.is_none() {
            eprintln!(
                "note: --tls without --hub-cert does not verify the hub certificate (the video session is still authenticated)"
            );
        }
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(HubCert { pinned }))
            .with_no_client_auth();
        let host = addr.ip().to_string();
        let name = rustls::pki_types::ServerName::try_from(host).map_err(|e| e.to_string())?;
        let mut conn =
            rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
        // StreamOwned does not handshake on its own; complete it before
        // writing, or the request goes out as plaintext and gets an alert.
        let mut tcp = tcp;
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp).map_err(|e| e.to_string())?;
        }
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        stream
            .write_all(request.as_bytes())
            .map_err(|e| e.to_string())?;
        Box::new(BufReader::new(stream))
    } else {
        let mut stream = tcp;
        stream
            .write_all(request.as_bytes())
            .map_err(|e| e.to_string())?;
        Box::new(BufReader::new(stream))
    };
    let mut response = String::new();
    reader.read_line(&mut response).map_err(|e| e.to_string())?;
    if response.contains(" 200 ") {
        Ok(())
    } else {
        Err(format!("hub rejected join: {}", response.trim()))
    }
}

/// Hub certificate policy for the `--tls` join (see `announce`): when a
/// pinned SHA-256 fingerprint is given (`--hub-cert`), only that certificate
/// is accepted; otherwise any certificate is (the join carries no secrets and
/// the media session is authenticated by the Prism Noise handshake).
#[derive(Debug)]
struct HubCert {
    pinned: Option<[u8; 32]>,
}

#[allow(deprecated)] // ring is this workspace's rustls provider; PQ suites are irrelevant here
impl rustls::client::danger::ServerCertVerifier for HubCert {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match self.pinned {
            None => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            Some(expected) if sha256(end_entity) == expected => {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
            Some(_) => Err(rustls::Error::General(
                "hub certificate fingerprint does not match --hub-cert".to_owned(),
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
        .map_err(|_| rustls::Error::General("bad TLS 1.2 handshake signature".to_owned()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
        .map_err(|_| rustls::Error::General("bad TLS 1.3 handshake signature".to_owned()))
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn build_cfg(
    f: &HashMap<String, String>,
    bind: SocketAddr,
    peer: Option<SocketAddr>,
) -> Result<StreamConfig, String> {
    let id = if let Some(path) = f.get("key-file") {
        KeyIdentity::load(path).map_err(|e| e.to_string())?
    } else if let Some(key) = f.get("key") {
        KeyIdentity::from_secret_hex(key).map_err(|e| e.to_string())?
    } else {
        return Err("--key-file PATH (or --key PRIV_HEX) missing".to_owned());
    };
    let peer_pub = f.get("peer-pub").ok_or("--peer-pub PUB_HEX missing")?;
    let pubkey = parse_public_key_hex(peer_pub).map_err(|e| e.to_string())?;
    let mut cfg = StreamConfig::default_1080p60(bind, id, pubkey, CodecKind::Lossless);
    cfg.peer_addr = peer;
    Ok(cfg)
}

fn cmd_send(args: &[String]) -> Result<(), String> {
    let f = flags(args);
    let peer = parse_addr(f.get("peer").ok_or("--peer IP:PORT missing")?)?;
    let cfg = build_cfg(
        &f,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        Some(peer),
    )?;
    let frames: u32 = f
        .get("frames")
        .map(|n| n.parse().map_err(|_| "invalid --frames".to_owned()))
        .transpose()?
        .unwrap_or(30);

    let mut input = f
        .get("input")
        .map(|p| prism_sdk::PxvReader::open(p).map_err(|e| e.to_string()))
        .transpose()?;

    let mut tx = Sender::connect(cfg).map_err(|e| e.to_string())?;
    let mut sent = 0u32;
    while sent < frames {
        let frame = match input.as_mut() {
            Some(reader) => match reader.read_frame().map_err(|e| e.to_string())? {
                Some(frame) => frame,
                None => break,
            },
            None => VideoFrame::synthetic_1080p(sent),
        };
        tx.send_frame(&frame).map_err(|e| e.to_string())?;
        sent += 1;
        thread::sleep(Duration::from_millis(16));
    }
    let st = tx.stats();
    tx.close();
    println!(
        "sent {sent} frames ({} packets, {} bytes)",
        st.packets_sent, st.wire_payload_bytes
    );
    Ok(())
}

fn cmd_view(args: &[String]) -> Result<(), String> {
    let f = flags(args);
    let hub_http = f
        .get("hub")
        .ok_or("--hub IP:PORT missing (hub HTTP address)")?;
    let slot: usize = f
        .get("slot")
        .map(|n| n.parse().map_err(|_| "invalid --slot".to_owned()))
        .transpose()?
        .unwrap_or(0);
    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    let cfg = build_cfg(&f, bind, None)?;
    let out_dir = f.get("output").cloned();
    let max: u64 = f
        .get("frames")
        .map(|n| n.parse().map_err(|_| "invalid --frames".to_owned()))
        .transpose()?
        .unwrap_or(u64::MAX);

    // Bind first so the hub knows the exact UDP port to dial.
    let bound = Receiver::bind(cfg).map_err(|e| e.to_string())?;
    let udp_port = bound.local_port().map_err(|e| e.to_string())?;
    announce(
        hub_http,
        slot,
        udp_port,
        f.contains_key("tls"),
        f.get("hub-cert").map(String::as_str),
    )?;
    println!("announced slot {slot} on UDP {udp_port}; waiting for the hub");
    let mut rx = bound.accept().map_err(|e| e.to_string())?;

    // `--show` renders frames in an egui window. The SDK receiver is !Send,
    // so it moves into the window and is polled there; on other platforms
    // the flag is ignored and frames are only written.
    #[cfg(target_os = "macos")]
    if f.contains_key("show") {
        let source = ui::StreamSource { rx, max, got: 0 };
        ui::show_stream(source).map_err(|e| e.to_string())?;
        return Ok(());
    }

    let mut writer = match out_dir.as_deref() {
        Some(path) => {
            let p = std::path::Path::new(path);
            let target = if p.is_dir() {
                p.join("stream.pxv")
            } else {
                p.to_path_buf()
            };
            Some(
                prism_sdk::PxvWriter::create(target, WIDTH, HEIGHT, 60, 1)
                    .map_err(|e| e.to_string())?,
            )
        }
        None => None,
    };
    let mut got = 0u64;
    while got < max {
        match rx.recv_frame(1000) {
            Ok(Some(frame)) => {
                got += 1;
                if let Some(w) = writer.as_mut() {
                    w.write_frame(&frame.frame).map_err(|e| e.to_string())?;
                }
                println!("frame {got} received (complete: {})", frame.is_complete());
            }
            Ok(None) => {
                if got > 0 {
                    break;
                }
            }
            Err(prism_sdk::SdkError::Closed) => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    if let Some(w) = writer {
        w.finish().map_err(|e| e.to_string())?;
    }
    rx.close();
    println!("received {got} frames");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_reads_pairs_and_ignores_positionals() {
        let args: Vec<String> = ["pos", "--peer", "1.2.3.4:9", "--frames", "7"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let f = flags(&args);
        assert_eq!(f.get("peer").map(String::as_str), Some("1.2.3.4:9"));
        assert_eq!(f.get("frames").map(String::as_str), Some("7"));
        assert!(!f.contains_key("pos"));
    }

    #[test]
    fn flags_reads_bare_switches() {
        let args: Vec<String> = ["--tls", "--peer", "1.2.3.4:9", "--no-window"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let f = flags(&args);
        assert_eq!(f.get("tls").map(String::as_str), Some(""));
        assert_eq!(f.get("peer").map(String::as_str), Some("1.2.3.4:9"));
        assert!(f.contains_key("no-window"));
    }

    #[test]
    fn fingerprint_parsing_accepts_colons_and_rejects_short_input() {
        let hex = "ab".repeat(32);
        let spaced = hex
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(parse_fingerprint(&spaced).unwrap(), [0xab; 32]);
        assert_eq!(parse_fingerprint(&hex).unwrap(), [0xab; 32]);
        assert!(parse_fingerprint("ab:cd").is_err());
    }

    #[test]
    fn parse_addr_rejects_garbage() {
        assert!(parse_addr("not-an-address").is_err());
        assert!(parse_addr("127.0.0.1:9000").is_ok());
    }

    #[test]
    fn html_escape_neutralizes_markup() {
        assert_eq!(html_escape("<b>&</b>"), "&lt;b&gt;&amp;&lt;/b&gt;");
    }
}
