//! A local Prism sender and receiver. Full-resolution pictures stay on the
//! processing threads, and the window samples downscaled previews.

use std::collections::VecDeque;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use prism_hw::{HwDecoder, HwEncoder, HwEncoderConfig, HwProfile, preview_pixel_buffer};
use prism_sdk::{
    CodecKind, ColorMatrix, ColorRange, FrameBuffer, FramePolicy, GeometryId, KeyIdentity,
    NetworkStats, PixelFormat, RateControlConfig, RateRecommendation, Receiver, ReceiverStats,
    SdkError, SendFrameReport, Sender, SenderStats, StreamConfig, VideoFormat, VideoFrame,
};

use crate::{config::Settings, diagnostics::Timing};

const HISTORY: usize = 240;
const PROFILE: HwProfile = HwProfile::HevcMain42210;

pub(crate) struct Preview {
    pub(crate) rgba: Vec<u8>,
    pub(crate) size: [usize; 2],
    pub(crate) frame: u64,
}

#[derive(Clone, Default)]
pub(crate) struct Metrics {
    pub(crate) sent: u64,
    pub(crate) decoded: u64,
    pub(crate) wire_bytes: u64,
    pub(crate) dropped: u64,
    pub(crate) repaired: u64,
    pub(crate) expired: u64,
    pub(crate) loss: u16,
    pub(crate) jitter: u16,
    pub(crate) decode_errors: u64,
    pub(crate) latency: VecDeque<f64>,
    pub(crate) rate: Option<u32>,
    pub(crate) actual_size: Option<(u16, u16)>,
    pub(crate) error: Option<String>,
    pub(crate) debug: DebugMetrics,
}

#[derive(Clone, Default)]
pub(crate) struct DebugMetrics {
    pub(crate) source: Timing,
    pub(crate) encode: Timing,
    pub(crate) send: Timing,
    pub(crate) decode: Timing,
    pub(crate) tx: Option<SenderStats>,
    pub(crate) rx: Option<ReceiverStats>,
    pub(crate) frame: Option<SendFrameReport>,
    pub(crate) rx_frame: Option<(u32, u32)>,
    pub(crate) idr: Option<(u64, bool)>,
    pub(crate) recommendation: Option<RateRecommendation>,
    pub(crate) pacing_mbps: Option<u32>,
    pub(crate) last_unit_pacing_mbps: Option<u32>,
    pub(crate) fec: Option<prism_sdk::FecMode>,
    pub(crate) feedback_at: Option<Instant>,
    pub(crate) deadline_misses: Option<u64>,
    pub(crate) access_unit_limit: Option<usize>,
    pub(crate) input_format: Option<String>,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    metrics: Mutex<Metrics>,
    source: Mutex<Option<Preview>>,
    received: Mutex<Option<Preview>>,
    timestamps: Mutex<VecDeque<(u32, Instant)>>,
}

pub(crate) struct Run {
    shared: Arc<Shared>,
    worker: JoinHandle<()>,
}

impl Run {
    pub(crate) fn start(settings: Settings) -> Result<Self, String> {
        settings.validate()?;
        let shared = Arc::new(Shared::default());
        let state = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("prism-demo-tx".into())
            .spawn(move || {
                if let Err(error) = transmit(&settings, &state) {
                    fail(&state, error);
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self { shared, worker })
    }

    pub(crate) fn stop(&self) {
        self.shared.stop.store(true, Relaxed);
    }

    pub(crate) fn stopping(&self) -> bool {
        self.shared.stop.load(Relaxed)
    }

    pub(crate) fn finished(&self) -> bool {
        self.worker.is_finished()
    }

    pub(crate) fn paused(&self) -> bool {
        self.shared.paused.load(Relaxed)
    }

    pub(crate) fn toggle_pause(&self) {
        self.shared.paused.fetch_xor(true, Relaxed);
    }

    pub(crate) fn snapshot(&self) -> Metrics {
        self.shared.metrics.lock().unwrap().clone()
    }

    pub(crate) fn take_previews(&self) -> (Option<Preview>, Option<Preview>) {
        (
            self.shared.source.lock().unwrap().take(),
            self.shared.received.lock().unwrap().take(),
        )
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop();
    }
}

fn fail(state: &Shared, error: String) {
    eprintln!("{error}");
    let mut metrics = state.metrics.lock().unwrap();
    if metrics.error.is_none() {
        metrics.error = Some(error);
    }
    state.stop.store(true, Relaxed);
}

fn transmit(settings: &Settings, shared: &Shared) -> Result<(), String> {
    let (width, height) = settings.resolution.dimensions();
    let fps = settings.fps;
    let target = settings.resolution.target_mbps();
    let mut encoder = if settings.software_codec.is_none() {
        Some(
            HwEncoder::new(HwEncoderConfig {
                width: u32::from(width),
                height: u32::from(height),
                fps_num: fps,
                fps_den: 1,
                profile: PROFILE,
                bitrate_bps: target * 1_000_000,
                keyframe_interval: u32::from(fps),
                require_hardware: true,
            })
            .map_err(|e| format!("{} hardware encoder: {e}", settings.resolution.label()))?,
        )
    } else {
        None
    };
    let mut source = Source::open(
        settings.input.as_deref(),
        width,
        height,
        fps,
        encoder.is_some(),
    )?;
    if let Some(path) = &settings.input {
        shared.metrics.lock().unwrap().debug.input_format = input_format(path);
    }
    let codec = settings.software_codec.unwrap_or(CodecKind::External {
        profile: PROFILE.prism_profile(),
        pixel_format: PROFILE.prism_pixel_format(),
        geometry_id: GeometryId::Standard,
        max_unit_bytes: 2_835_600,
    });
    let tx_id = KeyIdentity::generate().map_err(|e| e.to_string())?;
    let rx_id = KeyIdentity::generate().map_err(|e| e.to_string())?;
    let (tx_pub, rx_pub) = (tx_id.public_key(), rx_id.public_key());
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let configure = |mut config: StreamConfig| {
        config.width = width;
        config.height = height;
        config.fps_num = fps;
        config.handshake_timeout_ms = 1500;
        config
    };
    let bound = Receiver::bind(configure(StreamConfig::default_1080p60(
        bind, rx_id, tx_pub, codec,
    )))
    .map_err(|e| format!("Bind receiver: {e}"))?;
    let mut tx_cfg = configure(StreamConfig::default_1080p60(bind, tx_id, rx_pub, codec));
    tx_cfg.peer_addr = Some(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        bound.local_port().map_err(|e| e.to_string())?,
    )));
    tx_cfg.drop_rate = settings.drop_rate;
    let hardware = encoder.is_some();
    thread::scope(|scope| {
        let receiver = scope.spawn(|| {
            if let Err(error) = receive(bound, hardware, (width, height), fps, shared) {
                fail(shared, error);
            }
        });
        let result = (|| {
            let mut sender = Sender::connect(tx_cfg).map_err(|e| format!("Connect sender: {e}"))?;
            let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
            if encoder.is_some() && settings.adaptive {
                sender
                    .enable_rate_control(RateControlConfig {
                        min_mbps: target / 4,
                        target_mbps: target,
                        max_mbps: target,
                        latency_budget: interval,
                    })
                    .map_err(|e| e.to_string())?;
            }
            let result = send_frames(
                &mut sender,
                encoder.as_mut(),
                &mut source,
                shared,
                fps,
                target,
            );
            sender.close();
            result
        })();
        if result.is_err() {
            shared.stop.store(true, Relaxed);
        }
        receiver
            .join()
            .map_err(|_| "Receiver worker stopped unexpectedly".to_owned())?;
        result
    })
}

fn send_frames(
    tx: &mut Sender,
    mut encoder: Option<&mut HwEncoder>,
    source: &mut Source,
    state: &Shared,
    fps: u16,
    target: u32,
) -> Result<(), String> {
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let origin = Instant::now();
    let mut next = origin;
    let mut preview_clock = PreviewCadence::new(origin, fps);
    let mut index = 0_u64;
    while !state.stop.load(Relaxed) {
        if state.paused.load(Relaxed) {
            tx.poll_feedback().map_err(|e| e.to_string())?;
            thread::sleep(Duration::from_millis(15));
            next = Instant::now();
            continue;
        }
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            thread::sleep(wait.min(Duration::from_millis(15)));
            continue;
        }
        next = (next + interval).max(Instant::now());
        let read_started = Instant::now();
        source.update(index)?;
        let captured = Instant::now();
        let pts = capture_pts(captured.duration_since(origin));
        source.set_timestamp(pts);
        let frame = &source.frame;
        let source_elapsed = captured.duration_since(read_started);
        {
            let mut timeline = state.timestamps.lock().unwrap();
            if timeline.len() == HISTORY {
                timeline.pop_front();
            }
            timeline.push_back((pts, captured));
        }
        let (report, active_rate, idr, encode_elapsed, send_elapsed) =
            if let Some(enc) = encoder.as_deref_mut() {
                let force = tx.prepare_access_unit().map_err(|e| e.to_string())?;
                let rate = tx
                    .rate_recommendation()
                    .map_or(target, |rate| rate.bitrate_mbps);
                enc.set_bitrate_bps(rate * 1_000_000)
                    .map_err(|e| format!("Set encoder rate: {e}"))?;
                let unit = match &source.native {
                    Some(native) => enc.encode_buffer(native, force),
                    None => enc.encode_frame(frame, force),
                }
                .map_err(|e| format!("Encode frame: {e}"))?;
                let send_started = Instant::now();
                let report = tx
                    .send_access_unit(&unit.data, unit.pts_90khz, unit.is_idr)
                    .map_err(|e| format!("Send HEVC frame: {e}"))?;
                (
                    report,
                    Some(rate),
                    Some(unit.is_idr),
                    Duration::from_nanos(unit.encode_ns),
                    send_started.elapsed(),
                )
            } else {
                let send_started = Instant::now();
                let report = tx
                    .send_frame(frame)
                    .map_err(|e| format!("Send frame: {e}"))?;
                (
                    report,
                    None,
                    None,
                    Duration::from_nanos(report.encode_ns),
                    send_started.elapsed(),
                )
            };
        if preview_clock.take(captured) {
            *state.source.lock().unwrap() = Some(preview(frame, index));
        }
        let counters = tx.stats();
        let network = tx.network_stats();
        let mut metrics = state.metrics.lock().unwrap();
        metrics.sent = metrics.sent.max(counters.frames_sent);
        metrics.wire_bytes = counters.wire_payload_bytes + counters.packets_sent * 28;
        metrics.dropped = counters.packets_dropped;
        metrics.loss = network.loss_permille;
        metrics.jitter = network.jitter_us;
        metrics.rate = active_rate;
        let debug = &mut metrics.debug;
        debug.source.push(source_elapsed);
        debug.encode.push(encode_elapsed);
        debug.send.push(send_elapsed);
        debug.tx = Some(counters);
        debug.frame = Some(report);
        if let Some(idr) = idr {
            let count = debug.idr.map_or(0, |(count, _)| count);
            debug.idr = Some((count + u64::from(idr), idr));
        }
        debug.recommendation = tx.rate_recommendation();
        debug.pacing_mbps = tx.active_pacing_mbps();
        debug.last_unit_pacing_mbps = tx.last_access_unit_pacing_mbps();
        debug.fec = Some(tx.fec_mode());
        update_network(
            debug,
            network,
            active_rate.map(|_| tx.max_access_unit_bytes()),
        );

        index += 1;
    }
    Ok(())
}

fn update_network(
    debug: &mut DebugMetrics,
    network: NetworkStats,
    access_unit_limit: Option<usize>,
) {
    debug.feedback_at = network
        .feedback_age
        .and_then(|age| Instant::now().checked_sub(age));
    debug.deadline_misses = debug.recommendation.map(|_| network.deadline_misses);
    debug.access_unit_limit = access_unit_limit;
}

fn receive(
    bound: prism_sdk::BoundReceiver,
    hardware: bool,
    expected: (u16, u16),
    fps: u16,
    state: &Shared,
) -> Result<(), String> {
    let mut rx = bound
        .accept()
        .map_err(|e| format!("Accept receiver: {e}"))?;
    rx.set_frame_policy(FramePolicy::DropIncomplete, Duration::from_millis(100));
    let mut decoder = hardware.then(|| HwDecoder::new(PROFILE));
    let mut preview_clock = PreviewCadence::new(Instant::now(), fps);
    while !state.stop.load(Relaxed) {
        let (id, pts, actual, decode_finished, decode_elapsed, picture) =
            if let Some(dec) = &mut decoder {
                match rx.recv_access_unit(30) {
                    Ok(Some(unit)) => {
                        let decode_started = Instant::now();
                        let result = dec.decode_pixel_buffer(&unit.payload, unit.pts_90khz);
                        let finished = Instant::now();
                        let (id, pts) = (unit.frame_id, unit.pts_90khz);
                        let ok = result.as_ref().is_ok_and(Option::is_some);
                        rx.report_decode(id, 0, ok)
                            .map_err(|e| format!("Decode feedback: {e}"))?;
                        rx.recycle_access_unit(unit);
                        if let Ok(Some(buffer)) = result {
                            let picture = if preview_clock.take(finished) {
                                let frame = preview_pixel_buffer(&buffer, pts, 960)
                                    .map_err(|e| format!("Preview decoded picture: {e}"))?;
                                Some(preview(&frame, u64::from(id)))
                            } else {
                                None
                            };
                            (
                                id,
                                pts,
                                (buffer.width(), buffer.height()),
                                finished,
                                finished.duration_since(decode_started),
                                picture,
                            )
                        } else {
                            state.metrics.lock().unwrap().decode_errors += 1;
                            continue;
                        }
                    }
                    Ok(None) => {
                        update_rx(state, &rx);
                        continue;
                    }
                    Err(SdkError::Closed) => break,
                    Err(e) => return Err(format!("Receive access unit: {e}")),
                }
            } else {
                match rx.recv_frame(30) {
                    Ok(Some(incoming)) => {
                        let finished = Instant::now();
                        let frame = &incoming.frame;
                        let picture = (preview_clock.take(finished))
                            .then(|| preview(frame, u64::from(incoming.frame_id)));
                        (
                            incoming.frame_id,
                            frame.pts_90khz,
                            (usize::from(frame.width), usize::from(frame.height)),
                            finished,
                            Duration::from_nanos(incoming.total_decode_ns),
                            picture,
                        )
                    }
                    Ok(None) => {
                        update_rx(state, &rx);
                        continue;
                    }
                    Err(SdkError::Closed) => break,
                    Err(e) => return Err(format!("Receive picture: {e}")),
                }
            };
        if actual != (usize::from(expected.0), usize::from(expected.1)) {
            return Err(format!(
                "Decoded {} × {}; expected {} × {}",
                actual.0, actual.1, expected.0, expected.1
            ));
        }
        let started = state
            .timestamps
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|&(stamp, started)| (stamp == pts).then_some(started));
        {
            let mut metrics = state.metrics.lock().unwrap();
            // A picture can arrive before send_frame returns its report.
            metrics.sent = metrics.sent.max(u64::from(id) + 1);
            metrics.decoded += 1;
            metrics.actual_size = Some(expected);
            metrics.debug.rx_frame = Some((id, pts));
            metrics.debug.decode.push(decode_elapsed);
            if let Some(started) = started {
                if metrics.latency.len() == HISTORY {
                    metrics.latency.pop_front();
                }
                metrics.latency.push_back(
                    decode_finished
                        .saturating_duration_since(started)
                        .as_secs_f64()
                        * 1000.0,
                );
            }
        }
        update_rx(state, &rx);
        if let Some(picture) = picture {
            *state.received.lock().unwrap() = Some(picture);
        }
    }
    Ok(())
}

fn update_rx(state: &Shared, rx: &Receiver) {
    let counters = rx.stats();
    let mut metrics = state.metrics.lock().unwrap();
    metrics.repaired = counters.strips_repaired;
    metrics.expired = counters.strips_expired;
    metrics.debug.rx = Some(counters);
}

fn capture_pts(elapsed: Duration) -> u32 {
    (elapsed.as_nanos() * 90_000 / 1_000_000_000) as u32
}

struct PreviewCadence {
    next: Instant,
    interval: Duration,
}

impl PreviewCadence {
    fn new(now: Instant, fps: u16) -> Self {
        Self {
            next: now,
            interval: Duration::from_nanos(1_000_000_000 / u64::from(fps.min(60))),
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        // A frame arriving just before a preview tick can use that tick.
        if now + Duration::from_micros(500) < self.next {
            return false;
        }
        self.next = if self.next + self.interval <= now {
            now + self.interval
        } else {
            self.next + self.interval
        };
        true
    }
}

fn preview(frame: &VideoFrame, number: u64) -> Preview {
    let (w, h) = (usize::from(frame.width), usize::from(frame.height));
    let out_w = w.min(960);
    let out_h = h * out_w / w;
    let mut rgba = Vec::with_capacity(out_w * out_h * 4);
    let columns: Vec<_> = (0..out_w).map(|x| x * w / out_w).collect();
    for oy in 0..out_h {
        let row = oy * h / out_h;
        for &col in &columns {
            let ci = row * (w / 2) + col / 2;
            let y = (i32::from(frame.y[row * w + col]) - 16) * 298;
            let u = i32::from(frame.u[ci]) - 128;
            let v = i32::from(frame.v[ci]) - 128;
            let channel = |component: i32| ((component + 128) >> 8).clamp(0, 255) as u8;
            rgba.extend_from_slice(&[
                channel(y + 409 * v),
                channel(y - 100 * u - 208 * v),
                channel(y + 516 * u),
                255,
            ]);
        }
    }
    Preview {
        rgba,
        size: [out_w, out_h],
        frame: number,
    }
}

fn input_format(path: &str) -> Option<String> {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,r_frame_rate",
            "-of",
            "csv=p=0",
            "-i",
            path,
        ])
        .output()
        .ok()?;
    if !probe.status.success() {
        return None;
    }
    let text = String::from_utf8(probe.stdout).ok()?;
    let mut fields = text.lines().next()?.split(',');
    let width: u32 = fields.next()?.parse().ok()?;
    let height: u32 = fields.next()?.parse().ok()?;
    let (num, den) = fields.next()?.split_once('/')?;
    let den: f64 = den.parse().ok()?;
    let fps = num.parse::<f64>().ok()? / den;
    (width > 0 && height > 0 && fps.is_finite() && fps > 0.0)
        .then(|| format!("{width} × {height} · {fps:.2} FPS"))
}

struct Source {
    frame: VideoFrame,
    file: Option<Child>,
    native: Option<FrameBuffer>,
    previous_index: Option<u64>,
}

impl Source {
    fn open(
        path: Option<&str>,
        width: u16,
        height: u16,
        fps: u16,
        hardware: bool,
    ) -> Result<Self, String> {
        let native = (hardware && path.is_none())
            .then(|| native_pattern(width, height, fps))
            .transpose()?;
        let preview_width = if native.is_some() {
            width.min(960)
        } else {
            width
        };
        let preview_height =
            (u32::from(height) * u32::from(preview_width) / u32::from(width)) as u16;
        let mut frame =
            VideoFrame::blank(preview_width, preview_height, 0).map_err(|e| e.to_string())?;
        let file = if let Some(path) = path {
            Some(
                Command::new("ffmpeg")
                    .args([
                        "-nostdin",
                        "-v",
                        "error",
                        "-stream_loop",
                        "-1",
                        "-i",
                        path,
                        "-vf",
                        &format!("scale={width}:{height},fps={fps}"),
                        "-map",
                        "0:v:0",
                        "-an",
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "yuv422p",
                        "-",
                    ])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("Launch FFmpeg: {e}"))?,
            )
        } else {
            test_pattern(&mut frame);
            None
        };
        Ok(Self {
            frame,
            file,
            native,
            previous_index: None,
        })
    }

    fn set_timestamp(&mut self, pts: u32) {
        self.frame.pts_90khz = pts;
        if let Some(native) = &mut self.native {
            native.set_pts_90khz(pts);
        }
    }

    fn update(&mut self, index: u64) -> Result<(), String> {
        if let Some(file) = &mut self.file {
            let stdout = file.stdout.as_mut().unwrap();
            stdout
                .read_exact(&mut self.frame.y)
                .and_then(|()| stdout.read_exact(&mut self.frame.u))
                .and_then(|()| stdout.read_exact(&mut self.frame.v))
                .map_err(|e| format!("Read input video: {e}"))?;
        } else {
            let w = usize::from(self.frame.width);
            let h = usize::from(self.frame.height);
            marker(
                &mut self.frame.y,
                w,
                h,
                self.previous_index,
                index,
                [42],
                [224],
            );
            if let Some(native) = &mut self.native {
                let format = native.format();
                marker(
                    native.luma_mut(),
                    usize::from(format.width),
                    usize::from(format.height),
                    self.previous_index,
                    index,
                    [0, 42],
                    [0, 224],
                );
            }
            self.previous_index = Some(index);
        }
        Ok(())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Some(file) = &mut self.file {
            let _ = file.kill();
            let _ = file.wait();
        }
    }
}

fn marker<const BYTES: usize>(
    luma: &mut [u8],
    w: usize,
    h: usize,
    previous: Option<u64>,
    index: u64,
    background: [u8; BYTES],
    white: [u8; BYTES],
) {
    let position = |index: u64| (index as usize % 148) * (w - w / 12) / 148;
    let x = position(index);
    for r in h * 7 / 8..h * 15 / 16 {
        let row = &mut luma[r * w * BYTES..][..w * BYTES];
        if let Some(old) = previous {
            row[position(old) * BYTES..][..w / 12 * BYTES]
                .as_chunks_mut::<BYTES>()
                .0
                .fill(background);
        }
        row[x * BYTES..][..w / 12 * BYTES]
            .as_chunks_mut::<BYTES>()
            .0
            .fill(white);
    }
}

fn pattern_sample(w: usize, h: usize, row: usize, px: usize) -> (u8, u8, u8) {
    let bars = [
        (180, 128, 128),
        (170, 60, 146),
        (145, 156, 58),
        (128, 88, 77),
        (111, 164, 179),
        (94, 187, 100),
        (72, 99, 192),
        (53, 181, 151),
    ];
    let (y, u, v) = if row < h * 3 / 4 {
        bars[px * bars.len() / w]
    } else if row < h * 7 / 8 {
        ((16 + px * 219 / w) as u8, 128, 128)
    } else {
        (42, 128, 128)
    };
    if row < h * 3 / 4 && (px % (w / 8) < w / 320 || row % (h / 8) < h / 320) {
        (y / 2, u, v)
    } else {
        (y, u, v)
    }
}

fn test_pattern(frame: &mut VideoFrame) {
    let (w, h) = (usize::from(frame.width), usize::from(frame.height));
    for row in 0..h {
        for x in 0..w / 2 {
            let px = x * 2;
            let (y, u, v) = pattern_sample(w, h, row, px);
            frame.y[row * w + px..][..2].fill(y);
            frame.u[row * (w / 2) + x] = u;
            frame.v[row * (w / 2) + x] = v;
        }
    }
}

fn native_pattern(width: u16, height: u16, fps: u16) -> Result<FrameBuffer, String> {
    let (w, h) = (usize::from(width), usize::from(height));
    let mut pixels = vec![0; w * h * 4];
    let (luma, chroma) = pixels.split_at_mut(w * h * 2);
    for row in 0..h {
        let y_row = &mut luma[row * w * 2..][..w * 2];
        let uv_row = &mut chroma[row * w * 2..][..w * 2];
        for (x, (y_pair, uv_pair)) in y_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(uv_row.as_chunks_mut::<4>().0)
            .enumerate()
        {
            let (y, u, v) = pattern_sample(w, h, row, x * 2);
            *y_pair = [0, y, 0, y];
            *uv_pair = [0, u, 0, v];
        }
    }
    FrameBuffer::new(
        VideoFormat {
            width,
            height,
            fps_num: fps,
            fps_den: 1,
            pixel_format: PixelFormat::P210Le,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
        },
        0,
        pixels,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_timestamps_follow_elapsed_time_and_wrap_at_32_bits() {
        assert_eq!(3_600, capture_pts(Duration::from_millis(40)));
        assert_eq!(45_000, capture_pts(Duration::from_millis(500)));
        assert_eq!(0, capture_pts(Duration::from_secs(1 << 29)));
    }

    #[test]
    fn preview_accepts_frames_close_to_the_requested_cadence() {
        let now = Instant::now();
        let mut preview = PreviewCadence::new(now, 60);
        assert!(preview.take(now));
        assert!(!preview.take(now + Duration::from_millis(5)));
        assert!(preview.take(now + Duration::from_micros(16_500)));
        assert!(preview.take(now + Duration::from_micros(33_150)));
        assert!(preview.take(now + Duration::from_secs(1)));
        assert!(!preview.take(now + Duration::from_secs(1)));
    }

    #[test]
    fn preview_rescales_transport_frames_and_keeps_their_frame_number() {
        let mut source = Source::open(None, 1920, 1080, 60, true).unwrap();
        source.update(0).unwrap();
        source.set_timestamp(0);
        let first = preview(&source.frame, 0);
        source.update(15).unwrap();
        source.set_timestamp(22_500);
        let second = preview(&source.frame, 15);
        assert_eq!(22_500, source.native.as_ref().unwrap().pts_90khz());
        assert_eq!([960, 540], first.size);
        assert_eq!(15, second.frame);
        assert_ne!(first.rgba, second.rgba);
    }
}
