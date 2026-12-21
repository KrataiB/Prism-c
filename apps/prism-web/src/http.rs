//! axum HTTP control plane: the page, the status JSON, the viewer join and the
//! browser camera feed, plus the optional HTTPS listener.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{StatusCode, header::CONTENT_TYPE};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use prism_sdk::VideoFrame;
use serde_json::json;

use crate::{Hub, page, status_fields};

pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/api/status", get(status))
        .route("/api/join", post(join))
        .route("/api/cam", get(camera))
        .with_state(hub)
}

/// Serves the router over HTTPS with the given certificate and key (PEM).
/// Browsers only allow camera access on secure origins, so the phone camera
/// feed needs this; plain HTTP uses `axum::serve` instead.
pub async fn serve_https(
    listener: std::net::TcpListener,
    app: Router,
    cert_pem: Vec<u8>,
    key_pem: Vec<u8>,
) -> Result<(), String> {
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(cert_pem, key_pem)
        .await
        .map_err(|e| e.to_string())?;
    serve_rustls(listener, app, config).await
}

pub(crate) async fn serve_rustls(
    listener: std::net::TcpListener,
    app: Router,
    config: axum_server::tls_rustls::RustlsConfig,
) -> Result<(), String> {
    let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(config)
        .acceptor(axum_server::accept::NoDelayAcceptor::new());
    axum_server::from_tcp(listener)
        .map_err(|e| e.to_string())?
        .acceptor(acceptor)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .map_err(|e| e.to_string())
}

async fn index(State(hub): State<Arc<Hub>>) -> Html<String> {
    Html(page(&hub))
}

async fn status(State(hub): State<Arc<Hub>>) -> Response {
    let slots: Vec<_> = hub
        .slots
        .iter()
        .zip(&hub.status)
        .map(|(s, st)| {
            let (sender, viewer, fin, fout) = status_fields(st);
            json!({
                "slot": s.index,
                "send_port": s.send_port,
                "view_port": s.view_port,
                "sender_connected": sender,
                "viewer_connected": viewer,
                "frames_in": fin,
                "frames_out": fout,
            })
        })
        .collect();
    let body = json!({
        "http_port": hub.http_port,
        "uptime_s": hub.started.elapsed().as_secs(),
        "slots": slots,
    });
    (
        [(CONTENT_TYPE, "application/json; charset=utf-8")],
        body.to_string(),
    )
        .into_response()
}

/// Phone camera source: the page captures frames from `getUserMedia`, draws
/// them on a canvas, and streams raw RGBA as `{"slot":N,"w":W,"h":H,"rgba"}`
/// text messages. Each frame is converted to 4:2:2 and relayed like a UDP
/// sender, so every connected Prism viewer receives it.
async fn camera(ws: WebSocketUpgrade, State(hub): State<Arc<Hub>>) -> Response {
    ws.on_upgrade(move |socket| camera_socket(socket, hub))
}

async fn camera_socket(mut socket: WebSocket, hub: Arc<Hub>) {
    let mut pts: u32 = 0;
    while let Some(Ok(msg)) = socket.recv().await {
        let Message::Text(text) = msg else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let slot = v["slot"].as_u64().unwrap_or(0) as usize;
        let (Some(w), Some(h), Some(rgba)) = (
            v["w"].as_u64(),
            v["h"].as_u64(),
            v["rgba"].as_str().and_then(|b| BASE64.decode(b).ok()),
        ) else {
            continue;
        };
        let (Ok(w), Ok(h)) = (u16::try_from(w), u16::try_from(h)) else {
            continue;
        };
        let frame = tokio::task::spawn_blocking(move || rgba_to_frame(w, h, &rgba, pts))
            .await
            .ok()
            .flatten();
        let Some(frame) = frame else {
            continue;
        };
        pts = pts.wrapping_add(1_500); // 60 fps in 90 kHz units
        if let Some(tx) = hub.camera_txs.get(slot) {
            let _ = tx.try_send(frame);
        }
    }
}

/// Converts a 4:2:2 frame to tightly packed RGBA for display (BT.601 limited
/// range, nearest-neighbour chroma upsampling).
#[cfg(target_os = "macos")]
pub fn frame_to_rgba(frame: &VideoFrame) -> Vec<u8> {
    let (w, h) = (usize::from(frame.width), usize::from(frame.height));
    let cw = w / 2;
    let mut out = vec![255u8; w * h * 4];
    for row in 0..h {
        for col in 0..w {
            let y = 1.164 * (f32::from(frame.y[row * w + col]) - 16.0);
            let ci = row * cw + col / 2;
            let u = f32::from(frame.u[ci]) - 128.0;
            let v = f32::from(frame.v[ci]) - 128.0;
            let o = (row * w + col) * 4;
            out[o] = (y + 1.596 * v).clamp(0.0, 255.0) as u8;
            out[o + 1] = (y - 0.392 * u - 0.813 * v).clamp(0.0, 255.0) as u8;
            out[o + 2] = (y + 2.017 * u).clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Converts tightly packed RGBA to 8-bit 4:2:2 (BT.601 limited range),
/// scaling it to the hub's fixed 1080p stream geometry (nearest neighbour).
pub(crate) fn rgba_to_frame(w: u16, h: u16, rgba: &[u8], pts_90khz: u32) -> Option<VideoFrame> {
    let (sw, sh) = (usize::from(w), usize::from(h));
    if w == 0 || h == 0 || rgba.len() != sw * sh * 4 {
        return None;
    }
    let (width, height) = (crate::WIDTH, crate::HEIGHT);
    let (w, h) = (usize::from(width), usize::from(height));
    let cw = w / 2;
    let (mut y, mut u, mut v) = (vec![0u8; w * h], vec![0u8; cw * h], vec![0u8; cw * h]);
    for row in 0..h {
        let src_row = (row * sh / h).min(sh - 1) * sw;
        let pixel = |col: usize| {
            let i = (src_row + col * sw / w) * 4;
            [rgba[i], rgba[i + 1], rgba[i + 2]].map(i32::from)
        };
        let luma = |[r, g, b]: [i32; 3]| (16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)) as u8;
        for pair in 0..cw {
            let col = pair * 2;
            let left = pixel(col);
            let right = pixel(col + 1);
            y[row * w + col] = luma(left);
            y[row * w + col + 1] = luma(right);
            // Each 4:2:2 chroma sample represents both adjacent pixels.
            let [r, g, b] = std::array::from_fn(|i| left[i] + right[i]);
            let ci = row * cw + pair;
            u[ci] = (128 + ((-38 * r - 74 * g + 112 * b + 256) >> 9)) as u8;
            v[ci] = (128 + ((112 * r - 94 * g - 18 * b + 256) >> 9)) as u8;
        }
    }
    VideoFrame::from_planes(width, height, y, u, v, pts_90khz).ok()
}

async fn join(
    State(hub): State<Arc<Hub>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let slot: usize = q.get("slot").and_then(|s| s.parse().ok()).unwrap_or(0);
    let udp_port: Option<u16> = q.get("port").and_then(|p| p.parse().ok());
    let text = |code: StatusCode, body: String| {
        (code, [(CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
    };
    match (udp_port, hub.join_txs.get(slot)) {
        (Some(port), Some(tx)) => {
            // Dial back the TCP peer, never a client-supplied address.
            let addr = SocketAddr::new(peer.ip(), port);
            let _ = tx.send(addr);
            text(StatusCode::OK, format!("joined slot {slot} as {addr}"))
        }
        (None, _) => text(StatusCode::BAD_REQUEST, "missing port".to_owned()),
        (_, None) => text(StatusCode::NOT_FOUND, "no such slot".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::mpsc;
    use std::sync::{Arc, atomic::AtomicU64};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::{SlotInfo, SlotStatus};

    fn test_hub() -> (Arc<Hub>, mpsc::Receiver<SocketAddr>) {
        let (tx, rx) = mpsc::channel();
        let slot = |index: usize| SlotInfo {
            index,
            send_port: 9000 + u16::try_from(index).unwrap(),
            view_port: 9100 + u16::try_from(index).unwrap(),
            hub_rx_public: "aa".to_owned(),
            hub_rx_secret: "11".repeat(32),
            hub_tx_public: "bb".to_owned(),
            hub_tx_secret: "22".repeat(32),
            device_send_public: "cc".to_owned(),
            device_send_secret: "33".repeat(32),
            device_view_public: "dd".to_owned(),
            device_view_secret: "44".repeat(32),
        };
        let hub = Hub {
            http_host: "127.0.0.1".to_owned(),
            slots: vec![slot(0)],
            status: vec![Arc::new(SlotStatus {
                sender_connected: std::sync::atomic::AtomicBool::new(false),
                viewer_connected: std::sync::atomic::AtomicBool::new(false),
                frames_in: AtomicU64::new(0),
                frames_out: AtomicU64::new(0),
            })],
            join_txs: vec![tx],
            camera_txs: vec![mpsc::sync_channel(2).0],
            http_port: 8080,
            https: false,
            started: std::time::Instant::now(),
        };
        (Arc::new(hub), rx)
    }

    fn request(uri: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9)),
            5555,
        )));
        req
    }

    #[tokio::test]
    async fn status_lists_every_slot() {
        let (hub, _rx) = test_hub();
        let res = router(hub)
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["http_port"], 8080);
        assert_eq!(v["slots"][0]["send_port"], 9000);
    }

    #[tokio::test]
    async fn join_dials_back_the_tcp_peer_not_a_supplied_ip() {
        let (hub, rx) = test_hub();
        let res = router(hub)
            .oneshot(request("/api/join?slot=0&port=4444&ip=8.8.8.8"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let addr = rx.try_recv().unwrap();
        assert_eq!(addr, "192.168.1.9:4444".parse().unwrap());
    }

    #[test]
    fn camera_preserves_shadow_and_highlight_detail() {
        let rgba = [
            0, 0, 0, 255, 12, 12, 12, 255, 240, 240, 240, 255, 255, 255, 255, 255,
        ];
        let frame = rgba_to_frame(4, 1, &rgba, 0).unwrap();
        assert_eq!(
            [frame.y[0], frame.y[480], frame.y[960], frame.y[1440]],
            [16, 26, 222, 235]
        );
    }

    #[test]
    fn rgba_converts_to_gray_yuv422() {
        // Opaque mid-gray 4x2: Y stays mid, chroma sits at neutral 128.
        let rgba = [128u8, 128, 128, 255].repeat(8);
        let frame = rgba_to_frame(4, 2, &rgba, 0).unwrap();
        assert_eq!((frame.width, frame.height), (crate::WIDTH, crate::HEIGHT));
        assert!(frame.y.iter().all(|&y| (120..=135).contains(&y)));
        assert!(frame.u.iter().chain(&frame.v).all(|&c| c == 128));
    }

    #[tokio::test]
    async fn join_rejects_a_missing_port() {
        let (hub, _rx) = test_hub();
        let res = router(hub)
            .oneshot(request("/api/join?slot=0"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn web_page_never_contains_secret_key() {
        let (hub, _rx) = test_hub();
        let secrets = [
            hub.slots[0].hub_rx_secret.clone(),
            hub.slots[0].hub_tx_secret.clone(),
            hub.slots[0].device_send_secret.clone(),
            hub.slots[0].device_view_secret.clone(),
        ];
        let res = router(hub)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = String::from_utf8(
            axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        for secret in secrets {
            assert!(!body.contains(&secret), "HTML leaked a secret key");
        }
    }
}
