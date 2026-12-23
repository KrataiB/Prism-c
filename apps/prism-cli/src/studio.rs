//! Streaming multi-camera switcher simulation with bounded queues.
//!
//! Frames flow from each camera's `FrameSource` through Prism's encrypted UDP
//! transport into a bounded `sync_channel` (constant memory even for long
//! clips) and directly into the live `program` output sink.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use prism_sdk::{CodecKind, FecMode, KeyIdentity, Receiver, Sender, StreamConfig, VideoFrame};
use serde_json::json;

use crate::args::CameraSpec;
use crate::media_io::{FrameSource, VideoSink, build_multiview_mp4};

pub struct StudioOpts {
    pub cameras: Vec<CameraSpec>,
    pub codec: CodecKind,
    pub fec: FecMode,
    pub fps: u16,
    pub fps_explicit: bool,
    pub frames: usize,
    pub switch_every: usize,
    pub program_out: Option<String>,
    pub multiview_out: Option<String>,
    pub record_dir: Option<String>,
    pub json: bool,
}

const STANDARD_STRIP_ROWS: [usize; 10] = [0, 16, 144, 288, 416, 544, 688, 816, 944, 1080];
const SHORT_TAIL_STRIP_ROWS: [usize; 10] = [0, 16, 165, 313, 462, 610, 759, 907, 1056, 1080];

fn conceal_missing_strips(
    frame: &mut VideoFrame,
    last_good: &mut VideoFrame,
    completed_mask: u64,
    supports_radix10_runs: bool,
) {
    let rows = if supports_radix10_runs {
        &SHORT_TAIL_STRIP_ROWS
    } else {
        &STANDARD_STRIP_ROWS
    };
    let w = usize::from(frame.width);
    let cw = w / 2;
    for (b, span) in rows.windows(2).enumerate() {
        let r0 = span[0];
        let h = span[1] - r0;
        let (y_off, y_len) = (r0 * w, h * w);
        let (c_off, c_len) = (r0 * cw, h * cw);
        if (completed_mask >> b) & 1 == 0 {
            frame.y[y_off..][..y_len].copy_from_slice(&last_good.y[y_off..][..y_len]);
            frame.u[c_off..][..c_len].copy_from_slice(&last_good.u[c_off..][..c_len]);
            frame.v[c_off..][..c_len].copy_from_slice(&last_good.v[c_off..][..c_len]);
        } else {
            last_good.y[y_off..][..y_len].copy_from_slice(&frame.y[y_off..][..y_len]);
            last_good.u[c_off..][..c_len].copy_from_slice(&frame.u[c_off..][..c_len]);
            last_good.v[c_off..][..c_len].copy_from_slice(&frame.v[c_off..][..c_len]);
        }
    }
}

fn pace_frame(origin: Instant, frame_idx: usize, fps_num: u16, fps_den: u16) {
    let target = Duration::from_nanos(
        (frame_idx as u64) * 1_000_000_000 * u64::from(fps_den) / u64::from(fps_num),
    );
    while let Some(rem) = target.checked_sub(origin.elapsed()) {
        if let Some(sleep_dur) = rem.checked_sub(Duration::from_micros(150))
            && rem > Duration::from_micros(250)
        {
            thread::sleep(sleep_dur);
        } else {
            std::hint::spin_loop();
        }
    }
}

pub fn run_studio(opts: &StudioOpts) -> Result<ExitCode, String> {
    if opts.cameras.is_empty() || opts.cameras.len() > 4 {
        return Err("studio expects 1 to 4 --cam entries".to_owned());
    }
    if let Some(ref dir) = opts.record_dir {
        fs::create_dir_all(dir).map_err(|e| format!("failed creating {dir}: {e}"))?;
    }

    let num_cams = opts.cameras.len();
    let (fps_num, fps_den) = if opts.fps_explicit || opts.cameras[0].input == "test" {
        (opts.fps, 1)
    } else {
        FrameSource::open(Some(&opts.cameras[0].input), opts.fps, false, Some(1))?.fps()
    };

    let mut program_sink = match opts.program_out.as_deref() {
        Some(p) => Some(VideoSink::create(p, 1920, 1080, fps_num, fps_den)?),
        None => None,
    };

    let start_barrier = Arc::new(Barrier::new(num_cams * 2));
    let mut cam_rxs = Vec::with_capacity(num_cams);
    let mut handles = Vec::with_capacity(num_cams);

    for cam in &opts.cameras {
        let tx_id = KeyIdentity::generate().map_err(|e| e.to_string())?;
        let rx_id = KeyIdentity::generate().map_err(|e| e.to_string())?;
        let (tx_pub, rx_pub) = (tx_id.public_key(), rx_id.public_key());

        let lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let mut rx_cfg = StreamConfig::default_1080p60(lo, rx_id, tx_pub, opts.codec);
        rx_cfg.fec = opts.fec;
        rx_cfg.fps_num = fps_num;
        rx_cfg.fps_den = fps_den;
        let bound = Receiver::bind(rx_cfg).map_err(|e| e.to_string())?;
        let rx_addr = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            bound.local_port().map_err(|e| e.to_string())?,
        );

        let mut tx_cfg = StreamConfig::default_1080p60(lo, tx_id, rx_pub, opts.codec);
        tx_cfg.peer_addr = Some(rx_addr);
        tx_cfg.fec = opts.fec;
        tx_cfg.fps_num = fps_num;
        tx_cfg.fps_den = fps_den;
        tx_cfg.drop_rate = cam.drop_rate;

        let record_path = opts.record_dir.as_ref().map(|dir| {
            Path::new(dir)
                .join(format!("{}.mp4", cam.name))
                .to_string_lossy()
                .into_owned()
        });
        // Bounded channel keeps studio RAM constant regardless of clip length.
        let (frame_tx, frame_rx) = mpsc::sync_channel::<VideoFrame>(4);
        cam_rxs.push(frame_rx);

        let tx_barrier = Arc::clone(&start_barrier);
        let rx_barrier = Arc::clone(&start_barrier);
        let cam_input = (cam.input != "test").then(|| cam.input.clone());
        let max_frames = opts.frames;
        let supports_radix10_runs = matches!(opts.codec, CodecKind::Lossless);
        let rec_clone = record_path.clone();

        let rx_handle = thread::spawn(move || -> Result<_, String> {
            let mut rec_sink = match rec_clone.as_deref() {
                Some(p) => Some(VideoSink::create(p, 1920, 1080, fps_num, fps_den)?),
                None => None,
            };
            let mut last_good = VideoFrame::blank(1920, 1080, 0).map_err(|e| e.to_string())?;
            last_good.u.fill(128);
            last_good.v.fill(128);
            let mut rx = bound.accept().map_err(|e| e.to_string())?;
            rx_barrier.wait();
            let mut received = 0u64;
            let mut complete = 0u64;
            loop {
                match rx.recv_frame(400) {
                    Ok(Some(mut rf)) => {
                        received += 1;
                        if rf.is_complete() {
                            complete += 1;
                        }
                        conceal_missing_strips(
                            &mut rf.frame,
                            &mut last_good,
                            rf.completed_mask,
                            supports_radix10_runs,
                        );
                        if let Some(sink) = rec_sink.as_mut() {
                            sink.write_frame(&rf.frame)?;
                        }
                        let _ = frame_tx.send(rf.frame);
                    }
                    Ok(None) | Err(prism_sdk::SdkError::Closed) => break,
                    Err(e) => return Err(e.to_string()),
                }
            }
            if let Some(sink) = rec_sink {
                sink.finish()?;
            }
            let st = rx.stats();
            rx.close();
            Ok((received, complete, st))
        });

        let tx_handle = thread::spawn(move || -> Result<_, String> {
            let mut src = FrameSource::open(cam_input.as_deref(), fps_num, true, Some(max_frames))?;
            let mut tx = Sender::connect(tx_cfg).map_err(|e| e.to_string())?;
            tx_barrier.wait();
            let t0 = Instant::now();
            let mut idx = 0usize;
            while let Some(frame) = src.next_frame()? {
                pace_frame(t0, idx, fps_num, fps_den);
                tx.send_frame(&frame).map_err(|e| e.to_string())?;
                idx += 1;
            }
            src.finish()?;
            let st = tx.stats();
            tx.close();
            Ok(st)
        });

        handles.push((
            cam.name.clone(),
            cam.drop_rate,
            record_path,
            tx_handle,
            rx_handle,
        ));
    }

    // Live switcher loop: pull one frame per camera step and write immediately.
    let mut latest: Vec<Option<VideoFrame>> = vec![None; num_cams];
    for fidx in 0..opts.frames {
        for (slot, rx) in latest.iter_mut().zip(&cam_rxs) {
            if let Ok(frame) = rx.recv() {
                *slot = Some(frame);
            }
        }
        if let Some(sink) = program_sink.as_mut() {
            let active = (fidx / opts.switch_every) % num_cams;
            if let Some(frame) = latest[active]
                .as_ref()
                .or_else(|| latest.iter().find_map(Option::as_ref))
            {
                sink.write_frame(frame)?;
            }
        }
    }
    drop(cam_rxs);
    if let Some(sink) = program_sink {
        sink.finish()?;
    }

    let mut cam_json = Vec::with_capacity(num_cams);
    let mut record_paths = Vec::new();
    let mut any_incomplete = false;
    for (name, drop_rate, record_path, tx_h, rx_h) in handles {
        let tx_st = tx_h
            .join()
            .map_err(|_| format!("camera '{name}' sender panicked"))??;
        let (rx_frames, rx_complete, rx_st) = rx_h
            .join()
            .map_err(|_| format!("camera '{name}' receiver panicked"))??;
        if rx_complete < tx_st.frames_sent {
            any_incomplete = true;
        }
        if let Some(ref p) = record_path {
            record_paths.push(p.clone());
        }
        if opts.json {
            cam_json.push(json!({
                "cam": name,
                "drop_rate": drop_rate,
                "frames_sent": tx_st.frames_sent,
                "frames_rx": rx_frames,
                "frames_complete": rx_complete,
                "strips_repaired": rx_st.strips_repaired,
                "packets_sent": tx_st.packets_sent,
                "packets_dropped": tx_st.packets_dropped,
                "recording": record_path,
            }));
        } else {
            println!(
                "cam {name:<10} | sent={:>4} rx={:>4} complete={:>4} | repaired={:>3} | drop={:.1}%",
                tx_st.frames_sent,
                rx_frames,
                rx_complete,
                rx_st.strips_repaired,
                drop_rate * 100.0,
            );
        }
    }

    if let Some(ref mv_out) = opts.multiview_out {
        if record_paths.is_empty() {
            return Err("--multiview requires --record-dir DIR".to_owned());
        }
        build_multiview_mp4(&record_paths, mv_out, fps_num, fps_den)?;
    }

    if opts.json {
        let out = json!({
            "studio_summary": true,
            "cameras": num_cams,
            "fps_num": fps_num,
            "fps_den": fps_den,
            "frames_per_cam": opts.frames,
            "program_out": opts.program_out,
            "multiview_out": opts.multiview_out,
            "results": cam_json,
        });
        println!("{out}");
    }

    Ok(if any_incomplete {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
