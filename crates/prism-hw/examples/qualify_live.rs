//! Actions-only synthetic source and subscriber. Private per-run rendezvous.
//! A single capture loop shares coded pictures across up to four UDP sessions.
use prism_hw::{LiveEncoder, LiveEncoderConfig as Mode};
use prism_platform::process::{cpu_time_us, peak_rss_bytes};
use prism_sdk::{
    AudioCodec, CodecKind, FrameBuffer, KeyIdentity, MediaCadence, Publisher, SdkError,
    StreamConfig, Subscription, Tally, VideoFrame, parse_public_key_hex,
};
use std::io::{BufWriter, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, thread};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn publish(root: &Path, name: &str, value: &str) -> Result<()> {
    let tmp = root.join(format!("{name}.partial"));
    fs::write(&tmp, value)?;
    fs::rename(tmp, root.join(name))?;
    Ok(())
}
fn wait(root: &Path, name: &str) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline {
        match fs::read_to_string(root.join(name)) {
            Ok(value) => return Ok(value),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err("lab rendezvous timeout".into())
}

#[derive(Clone, Copy)]
struct Trial {
    mode: Option<Mode>,
    codec: CodecKind,
    fps: u32,
    cadence: MediaCadence,
    rollover: bool,
    count: u32,
    address: SocketAddr,
    loss: f64,
    paths: u32,
    #[cfg(feature = "studio")]
    bytes: usize,
    #[cfg(feature = "studio")]
    profile: prism_sdk::StudioProfile,
}

#[cfg(target_os = "macos")]
fn use_surfaces() -> bool {
    env::var("PRISM_FRAME_PATH").as_deref() == Ok("surface")
}

impl Trial {
    fn config(self, dir: &Path, tx: bool, port: u16) -> Result<StreamConfig> {
        let local = KeyIdentity::generate()?;
        let (own, other) = if tx { ("tx", "rx") } else { ("rx", "tx") };
        publish(dir, own, &local.public_hex())?;
        let peer = parse_public_key_hex(&wait(dir, other)?)?;
        let addr = if tx {
            SocketAddr::new(self.address.ip(), port)
        } else {
            "0.0.0.0:0".parse()?
        };
        let mut cfg = StreamConfig::default_1080p60(addr, local, peer, self.codec);
        if let Ok(bytes) = env::var("PRISM_FRAGMENT_BYTES") {
            cfg.mtu_width = bytes.parse()?;
        }
        if let Some(mode) = self.mode {
            cfg.width = mode.format().width;
            cfg.height = mode.format().height;
            cfg.fps_num = mode.format().fps_num;
        }
        cfg.pacing_mbps = Some(if let Ok(rate) = env::var("PRISM_PACING_MBPS") {
            rate.parse()?
        } else {
            prism_sdk::recovery::stream_budget_mbps(1000, self.paths)?
        });
        if tx {
            cfg.drop_rate = self.loss;
        } else {
            cfg.peer_addr = Some(wait(dir, "ready")?.parse()?);
            if let Ok(port) = env::var("PRISM_TEST_RELAY") {
                cfg.peer_addr = Some(SocketAddr::from(([127, 0, 0, 1], port.parse::<u16>()?)));
            }
        }
        Ok(cfg)
    }

    fn send(self, root: &Path, viewers: usize, trace: &mut impl Write) -> Result<()> {
        let mut encoder = self.mode.map(LiveEncoder::new).transpose()?;
        let mut images = Vec::new();
        let mut planar = Vec::new();
        let detail = env::var("PRISM_SCENE").as_deref() == Ok("detail");
        for i in 0..2 {
            let mut frame = if detail {
                VideoFrame::synthetic_detail_1080p(i)
            } else {
                VideoFrame::synthetic_1080p(i)
            };
            if let Some(mode) = self.mode {
                let mut image = FrameBuffer::blank(mode.format(), 0)?;
                let (y, uv) = image.planes_mut();
                let step = if mode == Mode::Preview { 3 } else { 1 };
                for (out, &sample) in y
                    .chunks_exact_mut(usize::from(mode.format().width))
                    .zip(frame.y.as_chunks::<1920>().0.iter().step_by(step))
                    .flat_map(|(dest, src)| dest.iter_mut().zip(src.iter().step_by(step)))
                {
                    *out = sample.clamp(16, 235);
                }
                if detail {
                    // Downsample 4:2:2 chroma vertically to limited-range NV12.
                    let width = usize::from(mode.format().width);
                    for (row, line) in uv.chunks_exact_mut(width).enumerate() {
                        for (col, pair) in line.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                            let pos = (row * 2 * 960 + col) * step;
                            pair[0] = frame.u[pos].clamp(16, 240);
                            pair[1] = frame.v[pos].clamp(16, 240);
                        }
                    }
                } else {
                    uv.fill(128);
                }
                images.push(image);
            } else {
                frame.pts_90khz = 0;
                planar.push(frame);
            }
        }
        #[cfg(target_os = "macos")]
        let surfaces = if let Some(mode) = self.mode
            && use_surfaces()
        {
            images
                .drain(..)
                .map(|image| mode.prepare_surface(&image))
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        let mut publisher = Publisher::new();
        for viewer in 0..viewers {
            let folder = if viewers == 1 {
                root.to_owned()
            } else {
                root.parent().unwrap().join(viewer.to_string())
            };
            let port = if self.address.port() == 0 {
                0
            } else {
                self.address.port() + viewer as u16
            };
            let cfg = self.config(&folder, true, port)?;
            let width = cfg.mtu_width;
            let bound = Publisher::bind(cfg, true)?;
            let addr = SocketAddr::new(self.address.ip(), bound.local_port()?);
            publish(&folder, "ready", &addr.to_string())?;
            let mut tx = bound.accept()?;
            if env::var("PRISM_CONNECTED_UDP").as_deref() == Ok("1") {
                tx.connect_udp_peer()?;
            }
            assert_eq!(tx.negotiated_mtu_width(), width, "sender fragment width");
            #[cfg(feature = "studio")]
            tx.set_studio_interleaving(env::var("PRISM_INTERLEAVE").as_deref() == Ok("1"))?;
            assert_eq!(publisher.attach(tx)?, viewer, "viewer order");
        }
        let end = Instant::now() + Duration::from_secs(5);
        while !publisher.stats().all(|v| v.tally.program) {
            assert!(Instant::now() < end, "missing tally");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(publisher.send_metadata(b"prism-live")?, viewers);
        let silence: Arc<[u8]> = vec![0; self.cadence.at(0)?.audio_frames as usize * 4].into();
        let mut cpu = 0;
        let mut rss = 0;
        let coarse = env::var_os("PRISM_COARSE_TIMING").is_some();
        let spin = env::var_os("PRISM_SPIN_TIMING").is_some();
        let start = Instant::now();
        let mut previous = vec![(0, 0, 0); viewers];
        for id in 0..self.count {
            let timing = self.cadence.at(u64::from(id))?;
            let due = start + timing.offset;
            let busy = due.elapsed().as_nanos();
            if spin {
                // Diagnostic upper bound on timer accuracy. Charge all CPU time.
                while Instant::now() < due {
                    std::hint::spin_loop();
                }
            } else if coarse {
                thread::sleep(due.saturating_duration_since(Instant::now()));
            } else {
                prism_platform::clock::wait_until(due);
            }
            if id == 120 {
                cpu = cpu_time_us();
                rss = peak_rss_bytes();
            }
            let late = due.elapsed().as_nanos();
            let at = timestamp();
            let pts = timing.pts_90khz;
            let slot = id as usize % 2;
            let t0 = Instant::now();
            let encode = if let Some(enc) = &mut encoder {
                let force = publisher.needs_idr();
                let mut packed = |enc: &mut LiveEncoder| {
                    images[slot].set_pts_90khz(pts);
                    enc.encode(&images[slot], force)
                };
                #[cfg(target_os = "macos")]
                let unit = if let Some(surface) = surfaces.get(slot) {
                    enc.encode_surface(surface, pts, force)?
                } else {
                    packed(enc)?
                };
                #[cfg(not(target_os = "macos"))]
                let unit = packed(enc)?;
                let elapsed = t0.elapsed().as_nanos();
                assert_eq!(
                    publisher.send_audio(AudioCodec::Lpcm16, pts, Arc::clone(&silence))?,
                    viewers
                );
                assert_eq!(
                    publisher.send_access_unit(unit.data.into(), pts, unit.is_idr)?,
                    viewers
                );
                elapsed
            } else {
                #[cfg(feature = "studio")]
                {
                    planar[slot].pts_90khz = pts;
                    assert_eq!(
                        publisher.send_audio(AudioCodec::Lpcm16, pts, Arc::clone(&silence))?,
                        viewers
                    );
                    assert_eq!(
                        publisher.send_studio_with_profile(
                            &planar[slot],
                            self.bytes,
                            self.profile
                        )?,
                        viewers
                    );
                    t0.elapsed().as_nanos()
                }
                #[cfg(not(feature = "studio"))]
                unreachable!()
            };
            // Only the measurement driver waits for counters. A blocked worker
            // counts against the next deadline and cannot hide a missing picture.
            assert!(
                publisher.wait_for_sent(u64::from(id) + 1, Duration::from_secs(2))?,
                "worker timeout"
            );
            // Capture and encoding are shared. Transport counters belong to
            // each negotiated session, even on an otherwise clean link.
            write!(trace, "V {id} {at} {late} {encode} {busy}")?;
            for (viewer, last) in publisher.stats().zip(&mut previous) {
                assert!(!viewer.stopped && viewer.discarded == 0, "viewer dropped");
                let stats = viewer.transport;
                let bytes = stats.wire_payload_bytes + 28 * stats.packets_sent;
                write!(
                    trace,
                    " {} {} {} {}",
                    bytes - last.0,
                    stats.packets_sent - last.1,
                    stats.packets_dropped - last.2,
                    stats.last_jitter_us
                )?;
                *last = (bytes, stats.packets_sent, stats.packets_dropped);
            }
            writeln!(trace)?;
        }
        if self.rollover {
            assert!(
                publisher.tally().program,
                "missing program Tally after rotation"
            );
        }
        writeln!(
            trace,
            "S {} {rss} {}",
            cpu_time_us() - cpu,
            peak_rss_bytes()
        )?;
        thread::sleep(Duration::from_millis(250));
        Ok(())
    }

    fn receive(self, root: &Path, trace: &mut impl Write) -> Result<()> {
        let mut backend = self.mode.map(Mode::decoder).transpose()?;
        let cfg = self.config(root, false, 0)?;
        let width = cfg.mtu_width;
        let mut sub = Subscription::connect(cfg, true)?;
        assert_eq!(
            sub.receiver().negotiated_mtu_width(),
            width,
            "receiver fragment width"
        );
        sub.set_tally(Tally {
            program: true,
            preview: false,
        })?;
        if self.rollover {
            sub.set_tally_refresh(Some(Duration::from_millis(100)))?;
        }
        sub.receiver()
            .set_live_deadline(Duration::from_nanos(1_000_000_000 / u64::from(self.fps)))?;
        let mut cpu = None;
        let mut rss = 0;
        let mut metadata = false;
        let mut waiting_idr = false;
        let mut rotated = 0_u64;
        let mut pending = None;
        let measured = self.count - 120;
        let mut triggers = [120 + measured / 4, 120 + 3 * measured / 4]
            .into_iter()
            .peekable();
        let audio_wait_ms =
            env::var("PRISM_AUDIO_WAIT_MS").map_or(Ok(0), |ms| ms.parse::<u32>())?;
        #[cfg(target_os = "macos")]
        let native = use_surfaces();
        loop {
            let rx = sub.receiver();
            let (id, pts, decode, repaired) = if let Some(dec) = &mut backend {
                let unit = match rx.recv_access_unit(2000) {
                    Ok(Some(unit)) => unit,
                    Ok(None) => continue,
                    Err(SdkError::Closed) => break,
                    Err(e) => return Err(e.into()),
                };
                let (id, pts) = (unit.frame_id, unit.pts_90khz);
                let t0 = Instant::now();
                let fmt = self.mode.unwrap().format();
                let changed = self.rollover && rotated < rx.live_stats().rekeys;
                let skipped = (waiting_idr || changed) && !unit.is_idr;
                if changed && unit.is_idr {
                    // Require the first picture of the new session to be
                    // decodable without earlier reference pictures.
                    *dec = self.mode.unwrap().decoder()?;
                }
                #[cfg(target_os = "macos")]
                let good = !skipped
                    && if native {
                        matches!(dec.decode_pixel_buffer(&unit.payload, pts), Ok(Some(ref pixels))
                            if pixels.width() == usize::from(fmt.width)
                                && pixels.height() == usize::from(fmt.height)
                                && pixels.pixel_format() == u32::from_be_bytes(*b"420v"))
                    } else {
                        packed_decode(dec, &unit.payload, pts, fmt)
                    };
                #[cfg(not(target_os = "macos"))]
                let good = !skipped && packed_decode(dec, &unit.payload, pts, fmt);
                let elapsed_ns = t0.elapsed().as_nanos();
                let repaired = u64::from(unit.repaired);
                rx.finish_access_unit(unit, good)?;
                waiting_idr = !good;
                if !good {
                    if !(self.rollover && skipped)
                        && self.loss == 0.0
                        && env::var_os("PRISM_TEST_RELAY").is_none()
                    {
                        return Err("no matching synchronous decode".into());
                    }
                    continue;
                }
                (id, pts, elapsed_ns, repaired)
            } else {
                let picture = match rx.recv_frame_buffer(2000) {
                    Ok(Some(picture)) => picture,
                    Ok(None) => continue,
                    Err(SdkError::Closed) => break,
                    Err(e) => return Err(e.into()),
                };
                assert!(picture.is_complete());
                let result = (
                    picture.frame_id,
                    picture.pts_90khz,
                    u128::from(picture.total_decode_ns),
                    u64::from(picture.repaired_strips),
                );
                rx.recycle_frame_buffer(picture.frame)?;
                result
            };
            let video_ready = Instant::now();
            let at = timestamp();
            assert!(id < self.count);
            let expected = self.cadence.at(u64::from(id))?;
            assert_eq!(pts, expected.pts_90khz);
            if self.rollover {
                let from_wrap = id.wrapping_sub(120 + measured / 2);
                assert_eq!(pts, from_wrap.wrapping_mul(90_000 / self.fps));
            }
            let rekeys = rx.live_stats().rekeys;
            let sound = if audio_wait_ms == 0 {
                rx.pop_timed_audio_for(pts, 0)
            } else {
                rx.recv_timed_audio_for(pts, 0, audio_wait_ms)?
            };
            let (av, wait) = sound.map_or_else(
                || {
                    let waited = if audio_wait_ms == 0 {
                        0
                    } else {
                        i64::try_from(video_ready.elapsed().as_nanos().div_ceil(1000)).unwrap()
                    };
                    (-1, waited)
                },
                |(audio, ready)| {
                    assert_eq!(audio.pts_90khz, pts);
                    assert_eq!(audio.codec, AudioCodec::Lpcm16);
                    assert_eq!(audio.data.len(), expected.audio_frames as usize * 4);
                    assert!(audio.data.iter().all(|&sample| sample == 0));
                    if ready > video_ready {
                        let late =
                            i64::try_from((ready - video_ready).as_nanos().div_ceil(1000)).unwrap();
                        (late, late)
                    } else {
                        (i64::try_from((video_ready - ready).as_micros()).unwrap(), 0)
                    }
                },
            );
            metadata |= sub.take_metadata().as_deref() == Some(&b"prism-live"[..]);
            if id >= 120 && cpu.is_none() {
                cpu = Some(cpu_time_us());
                rss = peak_rss_bytes();
            }
            writeln!(trace, "R {id} {at} {decode} {repaired} {av} {wait}")?;
            if self.rollover {
                if rekeys != rotated {
                    assert_eq!(rekeys, rotated + 1);
                    let (requested, start): (u32, Instant) =
                        pending.take().expect("unexpected rotation");
                    assert!(av >= 0, "missing audio at rotation");
                    let elapsed = (video_ready - start).as_nanos().div_ceil(1000);
                    writeln!(trace, "K {requested} {id} {elapsed}")?;
                    rotated = rekeys;
                }
                if pending.is_none() && triggers.next_if(|&trigger| id >= trigger).is_some() {
                    pending = Some((id, Instant::now()));
                    sub.request_rekey()?;
                }
            }
        }
        assert!(metadata, "missing metadata");
        let stats = sub.receiver().live_stats();
        writeln!(
            trace,
            "L {} {} {} {}",
            stats.expired_frames, stats.evicted_frames, stats.pool_hits, stats.rekeys
        )?;
        writeln!(
            trace,
            "S {} {rss} {}",
            cpu_time_us() - cpu.unwrap_or_default(),
            peak_rss_bytes()
        )?;
        Ok(())
    }
}

fn packed_decode(
    decoder: &mut prism_hw::HwDecoder,
    payload: &[u8],
    pts: u32,
    fmt: prism_sdk::VideoFormat,
) -> bool {
    matches!(decoder.decode_annexb(payload, pts), Ok(Some(ref f))
        if (f.width, f.height, f.pts_90khz) == (fmt.width, fmt.height, pts))
}

fn main() -> Result<()> {
    #[cfg(target_os = "macos")]
    if env::var_os("PRISM_COARSE_TIMING").is_none() {
        prism_platform::clock::request_video_qos()?;
    }
    let args: Vec<_> = env::args().collect();
    let [_, role, name, dir, addr, count, loss, streams, viewers] = args.as_slice() else {
        return Err("invalid endpoint arguments".into());
    };
    let mode = match name.as_str() {
        "avc" => Some(Mode::Avc),
        "hevc" => Some(Mode::Hevc),
        "preview" => Some(Mode::Preview),
        #[cfg(feature = "studio")]
        "studio" | "studio225" | "studio-high" | "studio-high225" => None,
        _ => return Err("unknown live rendition".into()),
    };
    let codec = match mode {
        Some(value) => value.codec(),
        #[cfg(feature = "studio")]
        None => CodecKind::JpegXs(prism_sdk::JpegXsConfig::default()),
        #[cfg(not(feature = "studio"))]
        None => unreachable!(),
    };
    let fps = mode.map_or(60, |v| v.format().fps_num);
    let count = count.parse::<u32>()?;
    let rollover = env::var("PRISM_ROLLOVER").as_deref() == Ok("1");
    if count <= 120 || count > 72 * 3600 * 60 + 120 {
        return Err("invalid qualification duration".into());
    }
    let origin = if rollover {
        let wrap = 120 + (count - 120) / 2;
        0_u32.wrapping_sub(wrap.wrapping_mul(90_000 / u32::from(fps)))
    } else {
        0
    };
    let trial = Trial {
        mode,
        codec,
        fps: u32::from(fps),
        cadence: MediaCadence::new(fps, 1, 48_000, origin)?,
        rollover,
        count,
        address: addr.parse()?,
        loss: loss.parse()?,
        paths: streams.parse()?,
        #[cfg(feature = "studio")]
        profile: if name.starts_with("studio-high") {
            prism_sdk::StudioProfile::High
        } else {
            prism_sdk::StudioProfile::Main
        },
        #[cfg(feature = "studio")]
        bytes: if name.ends_with("225") {
            225_000
        } else {
            250_000
        },
    };
    let mut trace = BufWriter::new(std::io::stdout().lock());
    match role.as_str() {
        "tx" => trial.send(Path::new(dir), viewers.parse()?, &mut trace)?,
        "rx" => trial.receive(Path::new(dir), &mut trace)?,
        _ => return Err("invalid role".into()),
    }
    trace.flush()?;
    Ok(())
}
