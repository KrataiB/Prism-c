//! Independent software and platform codec checks in Actions. No captures on disk.
use prism_hw::{LiveEncoder, LiveEncoderConfig as Mode, annexb};
use prism_sdk::{FrameBuffer, KeyIdentity, Publisher, StreamConfig, Subscription};
use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;

const COUNT: usize = 41;

#[cfg(target_os = "linux")]
#[path = "live_interop/switcher.rs"]
mod switcher;

fn tool(program: &str, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new(program)
        .args(["-v", "error"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("required FFmpeg tools");
    let mut stdin = child.stdin.take().unwrap();
    let output = thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(input).unwrap());
        child.wait_with_output().unwrap()
    });
    assert!(output.status.success(), "{program} failed");
    output.stdout
}

fn demux(mode: Mode) -> &'static str {
    if mode == Mode::Hevc { "hevc" } else { "h264" }
}

fn input(mode: Mode) -> Vec<u8> {
    let fmt = mode.format();
    let src = format!(
        "testsrc2=size={}x{}:rate={},format=nv12",
        fmt.width, fmt.height, fmt.fps_num
    );
    let data = tool(
        "ffmpeg",
        &[
            "-f",
            "lavfi",
            "-i",
            &src,
            "-frames:v",
            &COUNT.to_string(),
            "-f",
            "rawvideo",
            "pipe:1",
        ],
        &[],
    );
    assert_eq!(data.len(), fmt.frame_bytes().unwrap() * COUNT);
    data
}

fn reference(mode: Mode, source: &[u8]) -> Vec<u8> {
    let cfg = mode.encoder();
    let size = format!("{}x{}", cfg.width, cfg.height);
    let rate = cfg.bitrate_bps.to_string();
    let (codec, profile, option, params) = if mode == Mode::Hevc {
        (
            "libx265",
            "main",
            "-x265-params",
            "log-level=error:repeat-headers=1:aud=1:open-gop=0:scenecut=0:bframes=0:keyint=20:strict-cbr=1",
        )
    } else {
        (
            "libx264",
            "high",
            "-x264-params",
            "repeat-headers=1:aud=1:open-gop=0:scenecut=0:bframes=0:keyint=20:nal-hrd=cbr",
        )
    };
    tool(
        "ffmpeg",
        &[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "nv12",
            "-s",
            &size,
            "-r",
            &cfg.fps_num.to_string(),
            "-i",
            "pipe:0",
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-c:v",
            codec,
            "-profile:v",
            profile,
            "-preset",
            "veryfast",
            "-tune",
            "zerolatency",
            "-bf",
            "0",
            "-g",
            "20",
            "-b:v",
            &rate,
            "-maxrate",
            &rate,
            "-minrate",
            &rate,
            "-bufsize",
            &rate,
            option,
            params,
            "-f",
            demux(mode),
            "pipe:1",
        ],
        source,
    )
}

fn probe(mode: Mode, stream: &[u8], entries: &str) -> String {
    String::from_utf8(tool(
        "ffprobe",
        &[
            "-f",
            demux(mode),
            "-show_entries",
            entries,
            "-of",
            "default=nw=1:nk=1",
            "pipe:0",
        ],
        stream,
    ))
    .unwrap()
}

fn pictures(mode: Mode, stream: &[u8]) -> Vec<&[u8]> {
    split_pictures(mode, stream, COUNT)
}

fn split_pictures(mode: Mode, stream: &[u8], count: usize) -> Vec<&[u8]> {
    let fmt = mode.format();
    let expected = if mode == Mode::Hevc { "Main" } else { "High" };
    assert_eq!(
        probe(mode, stream, "stream=profile,width,height")
            .lines()
            .collect::<Vec<_>>(),
        [expected, &fmt.width.to_string(), &fmt.height.to_string()]
    );
    let color = probe(
        mode,
        stream,
        "stream=pix_fmt,color_range,color_space,color_transfer,color_primaries",
    );
    assert_eq!(
        color.lines().collect::<Vec<_>>(),
        ["yuv420p", "tv", "bt709", "bt709", "bt709"],
        "{mode:?} color description"
    );
    let types = probe(mode, stream, "frame=pict_type");
    let types: Vec<_> = types.lines().filter(|s| s.len() == 1).collect();
    assert_eq!(types.len(), count);
    let mut rest = stream;
    let mut units = Vec::new();
    for (id, size) in probe(mode, stream, "packet=size").lines().enumerate() {
        let (unit, tail) = rest.split_at(size.parse().unwrap());
        rest = tail;
        assert!(matches!(types[id], "I" | "P"));
        let idr = annexb::inspect_live(unit, mode == Mode::Hevc).unwrap();
        if id % 20 == 0 {
            assert!(idr);
        }
        assert_eq!(idr, types[id] == "I");
        units.push(unit);
    }
    assert_eq!(units.len(), count);
    assert_eq!(rest.len(), 0);
    units
}

fn transport(mode: Mode, units: &[&[u8]]) -> Vec<u8> {
    let addr = "127.0.0.1:0".parse().unwrap();
    let a = KeyIdentity::generate().unwrap();
    let b = KeyIdentity::generate().unwrap();
    let config = |local, peer| {
        let mut cfg = StreamConfig::default_1080p60(addr, local, peer, mode.codec());
        let fmt = mode.format();
        cfg.width = fmt.width;
        cfg.height = fmt.height;
        cfg.fps_num = fmt.fps_num;
        cfg
    };
    let mut rx = config(b, a.public_key());
    let mut tx = config(a, rx.local_identity.public_key());
    tx.pacing_mbps = Some(400);
    let bound = Publisher::bind(tx, false).unwrap();
    rx.peer_addr = Some(([127, 0, 0, 1], bound.local_port().unwrap()).into());
    let step = 90_000 / u32::from(mode.format().fps_num);
    thread::scope(|scope| {
        let (sent, ack) = std::sync::mpsc::channel();
        let receive = scope.spawn(move || {
            let mut sub = Subscription::connect(rx, false).unwrap();
            let mut stream = Vec::new();
            for (id, expected) in units.iter().enumerate() {
                let unit = sub.receiver().recv_access_unit(5000).unwrap().unwrap();
                assert_eq!(unit.frame_id, id as u32);
                assert_eq!(unit.pts_90khz, (id as u32) * step);
                assert_eq!(
                    unit.is_idr,
                    annexb::inspect_live(expected, mode == Mode::Hevc).unwrap()
                );
                assert!(unit.payload == *expected);
                stream.extend_from_slice(&unit.payload);
                sub.receiver().finish_access_unit(unit, true).unwrap();
                sent.send(()).unwrap();
            }
            stream
        });
        let mut publisher = Publisher::new();
        publisher.attach(bound.accept().unwrap()).unwrap();
        for (id, &unit) in units.iter().enumerate() {
            let idr = annexb::inspect_live(unit, mode == Mode::Hevc).unwrap();
            assert_eq!(
                publisher
                    .send_access_unit(unit.into(), id as u32 * step, idr)
                    .unwrap(),
                1
            );
            ack.recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
        }
        receive.join().unwrap()
    })
}

fn decoded(mode: Mode, stream: &[u8], count: usize) -> Vec<u8> {
    let out = tool(
        "ffmpeg",
        &[
            "-xerror",
            "-f",
            demux(mode),
            "-i",
            "pipe:0",
            "-pix_fmt",
            "nv12",
            "-f",
            "rawvideo",
            "pipe:1",
        ],
        stream,
    );
    assert_eq!(out.len(), count * mode.format().frame_bytes().unwrap());
    out
}

// Start a fresh process for every subsequent IDR. Compare output from
// that GOP with continuous playback, including the last single-picture GOP.
fn check_random_access(mode: Mode, units: &[&[u8]], expected: &[u8]) {
    let size = mode.format().frame_bytes().unwrap();
    let mut starts = units
        .iter()
        .enumerate()
        .filter_map(|(i, unit)| {
            annexb::inspect_live(unit, mode == Mode::Hevc)
                .unwrap()
                .then_some(i)
        })
        .collect::<Vec<_>>();
    assert!(starts.starts_with(&[0]));
    starts.push(units.len());
    for boundary in starts.windows(2).skip(1) {
        let (first, end) = (boundary[0], boundary[1]);
        let fresh = decoded(mode, &units[first..end].concat(), end - first);
        assert!(
            fresh == expected[first * size..end * size],
            "{mode:?} independent decode from picture {first}"
        );
    }
    eprintln!(
        "{mode:?} verified {} independent restarts",
        starts.len() - 2
    );
}

fn software(mode: Mode) {
    let reference = reference(mode, &input(mode));
    let units = pictures(mode, &reference);
    let received = transport(mode, &units);
    assert!(reference == received);
    check_random_access(mode, &units, &decoded(mode, &received, COUNT));
}

#[test]
#[ignore = "requires FFmpeg with libx264"]
fn x264_to_prism() {
    software(Mode::Avc);
}
#[test]
#[ignore = "requires FFmpeg with libx264"]
fn x264_preview_to_prism() {
    software(Mode::Preview);
}
#[test]
#[ignore = "requires FFmpeg with libx265"]
fn x265_to_prism() {
    software(Mode::Hevc);
}

// Mean Y SSIM over co-located 8x8 windows, population moments.
fn similarity(mode: Mode, source: &[u8], decoded: &[u8]) -> f64 {
    let size = mode.format().frame_bytes().unwrap();
    let width = usize::from(mode.format().width);
    let luma = width * usize::from(mode.format().height);
    let mut sum = 0.0;
    for (a, b) in source.chunks_exact(size).zip(decoded.chunks_exact(size)) {
        for row in (0..luma).step_by(width * 8) {
            for x in (0..width).step_by(8) {
                let (mut u, mut v, mut uu, mut vv, mut uv) = (0.0, 0.0, 0.0, 0.0, 0.0);
                for y in 0..8 {
                    for dx in 0..8 {
                        let i = row + y * width + x + dx;
                        let (p, q) = (f64::from(a[i]), f64::from(b[i]));
                        u += p;
                        v += q;
                        uu += p * p;
                        vv += q * q;
                        uv += p * q;
                    }
                }
                u /= 64.0;
                v /= 64.0;
                sum += (2.0 * u * v + 6.5025) * (2.0 * (uv / 64.0 - u * v) + 58.5225)
                    / ((u * u + v * v + 6.5025) * ((uu + vv) / 64.0 - u * u - v * v + 58.5225));
            }
        }
    }
    sum / f64::from((luma / 64 * COUNT) as u32)
}

#[test]
#[ignore = "requires real live encoder, decoder and FFmpeg"]
fn live_hardware_bidirectional() {
    for mode in [Mode::Avc, Mode::Hevc, Mode::Preview] {
        mode.probe().unwrap();
        check_clock_wrap(mode);
        #[cfg(target_os = "macos")]
        check_live_surfaces(mode);
        let source = input(mode);
        let reference = reference(mode, &source);
        let step = 90_000 / u32::from(mode.format().fps_num);
        let mut decoder = mode.decoder().unwrap();
        let expected = decoded(mode, &reference, COUNT);
        let size = mode.format().frame_bytes().unwrap();
        let width = usize::from(mode.format().width);
        let luma = width * usize::from(mode.format().height);
        for (id, unit) in pictures(mode, &reference).into_iter().enumerate() {
            let pts = step * id as u32;
            let frame = decoder.decode_annexb(unit, pts).unwrap().unwrap();
            assert_eq!(
                (frame.width, frame.height, frame.pts_90khz),
                (mode.format().width, mode.format().height, pts)
            );
            // Compare the actual hardware samples against the software
            // decode. The SDK repeats each NV12 chroma row for i422.
            let (y, uv) = expected[id * size..][..size].split_at(luma);
            assert!(frame.y == y, "{mode:?} luma mismatch at {id}");
            for (c, plane) in [&frame.u, &frame.v].into_iter().enumerate() {
                assert_eq!(plane.len(), luma / 2);
                for (pair, row) in plane.chunks_exact(width).zip(uv.chunks_exact(width)) {
                    let (first, second) = pair.split_at(width / 2);
                    assert!(
                        first == second && first.iter().eq(row[c..].iter().step_by(2)),
                        "{mode:?} chroma plane {c} mismatch at {id}"
                    );
                }
            }
        }
        drop(decoder);
        let baseline = similarity(mode, &source, &expected);
        drop(expected);
        let mut encoder = LiveEncoder::new(mode).unwrap();
        let mut stream = Vec::new();
        for (id, bytes) in source
            .chunks_exact(mode.format().frame_bytes().unwrap())
            .enumerate()
        {
            let input = FrameBuffer::new(mode.format(), id as u32 * step, bytes.to_vec()).unwrap();
            // Exercise the live preset itself without forcing the expected cadence.
            stream.extend(encoder.encode(&input, false).unwrap().data);
        }
        let units = pictures(mode, &stream);
        let received = transport(mode, &units);
        let output = decoded(mode, &received, COUNT);
        check_random_access(mode, &units, &output);
        let score = similarity(mode, &source, &output);
        eprintln!("{mode:?} SSIM-Y hardware {score:.6} reference {baseline:.6}");
        assert!(score + 0.01 >= baseline);
    }
}

#[cfg(target_os = "macos")]
fn check_live_surfaces(mode: Mode) {
    let mut encoder = LiveEncoder::new(mode).unwrap();
    let mut decoder = mode.decoder().unwrap();
    let mut frame = FrameBuffer::blank(mode.format(), 0).unwrap();
    let (y, uv) = frame.planes_mut();
    y.fill(77);
    for pair in uv.as_chunks_mut::<2>().0 {
        *pair = [96, 148];
    }
    let surface = mode.prepare_surface(&frame).unwrap();
    let other = if mode == Mode::Preview {
        Mode::Avc
    } else {
        Mode::Preview
    };
    assert!(other.prepare_surface(&frame).is_err());
    let other_frame = FrameBuffer::blank(other.format(), 0).unwrap();
    let wrong_size = other.prepare_surface(&other_frame).unwrap();
    let step = 90_000 / u32::from(mode.format().fps_num);
    for id in 0..=21 {
        let pts = step * id;
        if id == 21 {
            assert!(encoder.encode_surface(&wrong_size, pts, false).is_err());
        }
        let unit = encoder.encode_surface(&surface, pts, false).unwrap();
        assert_eq!(unit.pts_90khz, pts);
        assert!(id != 0 && id != 21 || unit.is_idr);
        let pixels = decoder
            .decode_pixel_buffer(&unit.data, pts)
            .unwrap()
            .unwrap();
        assert_eq!(pixels.pixel_format(), u32::from_be_bytes(*b"420v"));
        assert_eq!(
            (pixels.width(), pixels.height()),
            (surface.width(), surface.height())
        );
        let preview = prism_hw::preview_pixel_buffer(&pixels, pts, 128).unwrap();
        for (plane, level) in [(&preview.y, 77), (&preview.u, 96), (&preview.v, 148)] {
            assert!(plane[plane.len() / 2].abs_diff(level) <= 4);
        }
    }
    eprintln!("{mode:?} encoded IOSurface and decoded 22 native buffers");
}

fn check_clock_wrap(mode: Mode) {
    let mut encoder = LiveEncoder::new(mode).unwrap();
    let mut decoder = mode.decoder().unwrap();
    let mut source = FrameBuffer::blank(mode.format(), 0).unwrap();
    let step = 90_000 / u32::from(mode.format().fps_num);
    source.planes_mut().1.fill(128);
    for (id, pts) in [
        0_u32.wrapping_sub(2 * step),
        0_u32.wrapping_sub(step),
        0,
        step,
        2 * step,
    ]
    .into_iter()
    .enumerate()
    {
        let level = 32 + id as u8 * 40;
        source.luma_mut().fill(level);
        source.set_pts_90khz(pts);
        let unit = encoder.encode(&source, id == 3).unwrap();
        assert_eq!(unit.pts_90khz, pts);
        assert!(id != 3 || unit.is_idr);
        let frame = decoder.decode_annexb(&unit.data, pts).unwrap().unwrap();
        assert_eq!(frame.pts_90khz, pts);
        assert!(frame.y[frame.y.len() / 2].abs_diff(level) <= 4);
    }
    eprintln!("{mode:?} preserved five pictures across a 32-bit PTS wrap");
}

#[test]
#[ignore = "requires live hardware with synchronous feedback"]
fn live_idr_feedback() {
    use std::time::{Duration, Instant};
    for mode in [Mode::Avc, Mode::Hevc, Mode::Preview] {
        let addr = "127.0.0.1:0".parse().unwrap();
        let a = KeyIdentity::generate().unwrap();
        let b = KeyIdentity::generate().unwrap();
        let mut rx = StreamConfig::default_1080p60(addr, b, a.public_key(), mode.codec());
        let mut tx =
            StreamConfig::default_1080p60(addr, a, rx.local_identity.public_key(), mode.codec());
        let fmt = mode.format();
        let step = 90_000 / u32::from(fmt.fps_num);
        for config in [&mut rx, &mut tx] {
            config.width = fmt.width;
            config.height = fmt.height;
            config.fps_num = fmt.fps_num;
            config.fps_den = fmt.fps_den;
        }
        tx.pacing_mbps = Some(800);
        rx.pacing_mbps = Some(800);
        let bound = Publisher::bind(tx, false).unwrap();
        rx.peer_addr = Some(([127, 0, 0, 1], bound.local_port().unwrap()).into());
        let mut encoder = LiveEncoder::new(mode).unwrap();
        let mut frame = FrameBuffer::blank(mode.format(), 0).unwrap();
        frame.planes_mut().1.fill(128);
        let join = thread::spawn(move || Subscription::connect(rx, false).unwrap());
        let mut sender = bound.accept().unwrap();
        let mut sub = join.join().unwrap();
        let receiver = sub.receiver();
        let mut decoder = mode.decoder().unwrap();
        let mut start = None;
        for id in 0..3 {
            if id == 2 {
                while !sender.prepare_access_unit().unwrap() {
                    assert!(
                        start.is_some_and(|t: Instant| t.elapsed() < Duration::from_millis(80))
                    );
                    thread::sleep(Duration::from_micros(100));
                }
            }
            frame.set_pts_90khz(id * step);
            frame.luma_mut().fill(17 + id as u8);
            let unit = encoder.encode(&frame, id == 2).unwrap();
            if id == 2 {
                assert!(unit.is_idr);
            }
            sender
                .send_access_unit(&unit.data, unit.pts_90khz, unit.is_idr)
                .unwrap();
            let got = receiver.recv_access_unit(1000).unwrap().unwrap();
            if id == 1 {
                start = Some(Instant::now());
            } else {
                let picture = decoder
                    .decode_annexb(&got.payload, got.pts_90khz)
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    (picture.width, picture.height, picture.pts_90khz),
                    (fmt.width, fmt.height, id * step)
                );
                if id == 2 {
                    let elapsed = start.unwrap().elapsed();
                    eprintln!("{mode:?} feedback to decoded IDR {elapsed:?}");
                    assert!(elapsed < Duration::from_millis(80));
                }
            }
            receiver.finish_access_unit(got, id != 1).unwrap();
        }
    }
}
