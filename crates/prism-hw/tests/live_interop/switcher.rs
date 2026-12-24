//! An operator opens a preview and takes over a running program feed.
//! Everything runs on IPv4 loopback, including the mDNS source picker.

use super::{
    COUNT, KeyIdentity, Mode, Publisher, StreamConfig, Subscription, annexb, decoded, input,
    pictures, reference, split_pictures, thread, tool,
};
use prism_platform::discovery::{SourceBrowser, advertise_source_on_interface};
use prism_sdk::{AudioCodec, FrameTiming, MediaCadence, Tally};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PROGRAM: Tally = Tally {
    program: true,
    preview: false,
};
const PREVIEW: Tally = Tally {
    program: false,
    preview: true,
};
const BOTH: Tally = Tally {
    program: true,
    preview: true,
};
const TIMEOUT: Duration = Duration::from_secs(8);

fn config(mode: Mode, local: KeyIdentity, peer: [u8; 32]) -> StreamConfig {
    let mut config = StreamConfig::default_1080p60(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        local,
        peer,
        mode.codec(),
    );
    let format = mode.format();
    config.width = format.width;
    config.height = format.height;
    config.fps_num = format.fps_num;
    config.pacing_mbps = Some(400);
    config
}

struct Monitor {
    sub: Subscription,
    stream: Vec<u8>,
    count: u32,
}

impl Monitor {
    fn connect(
        publisher: &mut Publisher,
        picker: &mut SourceBrowser,
        mode: Mode,
        tally: Tally,
        label: &str,
    ) -> Self {
        let source = KeyIdentity::from_secret_bytes([0x31; 32]);
        let identity = KeyIdentity::generate().unwrap();
        let mut client = config(mode, identity, source.public_key());
        let fingerprint = source.fingerprint();
        let server = config(mode, source, client.local_identity.public_key());
        let listener = Publisher::bind(server, true).unwrap();
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_port().unwrap());
        let name = format!("Prism-{label}-{}", endpoint.port());
        let rendition = if mode == Mode::Hevc {
            "hevc"
        } else {
            "preview"
        };
        let registration =
            advertise_source_on_interface(&name, endpoint, &fingerprint, rendition).unwrap();
        let until = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < until, "no {rendition} advertisement");
            picker.poll(Duration::from_millis(100)).unwrap();
            if let Some(record) = picker.sources().find(|record| record.endpoint.name == name) {
                assert_eq!(record.rendition, rendition);
                assert_eq!(record.endpoint.addr, SocketAddr::V4(endpoint));
                assert_eq!(
                    record.endpoint.fingerprint.as_deref(),
                    Some(fingerprint.as_str())
                );
                client.peer_addr = Some(record.endpoint.addr);
                break;
            }
        }
        let join = thread::spawn(move || Subscription::connect(client, true).unwrap());
        publisher.attach(listener.accept().unwrap()).unwrap();
        drop(registration);
        let mut sub = join.join().unwrap();
        sub.set_tally_refresh(Some(Duration::from_millis(500)))
            .unwrap();
        sub.set_tally(tally).unwrap();
        Self {
            sub,
            stream: Vec::new(),
            count: 0,
        }
    }

    fn receive(&mut self, pts: u32, bytes: &[u8], sound: &[u8], idr: bool) {
        let rx = self.sub.receiver();
        let unit = rx.recv_access_unit(5000).unwrap().unwrap();
        assert_eq!(unit.frame_id, self.count);
        assert_eq!(unit.pts_90khz, pts);
        assert_eq!(unit.is_idr, idr);
        assert!(unit.payload == bytes);
        self.stream.extend_from_slice(&unit.payload);
        rx.finish_access_unit(unit, true).unwrap();
        let audio = rx.pop_audio_for(pts, 0).unwrap();
        assert_eq!((audio.pts_90khz, audio.codec), (pts, AudioCodec::Lpcm16));
        assert!(audio.data == sound);
        if self.count == 0 {
            assert_eq!(self.sub.take_metadata().unwrap(), b"Camera");
        }
        self.count += 1;
    }
}

fn wait_tally(publisher: &Publisher, expected: Tally) {
    let end = Instant::now() + TIMEOUT;
    while publisher.tally() != expected {
        assert!(Instant::now() < end, "expected {expected:?}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn send(
    publisher: &mut Publisher,
    viewers: &mut [Monitor],
    mode: Mode,
    bytes: &[u8],
    timing: FrameTiming,
) {
    let pts = timing.pts_90khz;
    let audio: Arc<[u8]> = vec![0; timing.audio_frames as usize * 4].into();
    assert_eq!(audio.len(), if mode == Mode::Preview { 6400 } else { 3200 });
    let idr = annexb::inspect_live(bytes, mode == Mode::Hevc).unwrap();
    if viewers.iter().any(|v| v.count == 0) {
        assert!(idr);
        assert_eq!(publisher.send_metadata(b"Camera").unwrap(), viewers.len());
    }
    assert_eq!(
        publisher
            .send_audio(AudioCodec::Lpcm16, pts, Arc::clone(&audio))
            .unwrap(),
        viewers.len()
    );
    assert_eq!(
        publisher.send_access_unit(bytes.into(), pts, idr).unwrap(),
        viewers.len()
    );
    for viewer in viewers {
        viewer.receive(pts, bytes, &audio, idr);
    }
}

#[test]
#[ignore = "requires IPv4 multicast loopback, FFmpeg, libx264 and libx265"]
fn discovered_program_and_preview_survive_a_live_viewer_change() {
    let original = input(Mode::Hevc);
    let low = tool(
        "ffmpeg",
        &[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "nv12",
            "-s",
            "1920x1080",
            "-r",
            "60",
            "-i",
            "pipe:0",
            "-vf",
            r"select=not(mod(n\,2)),scale=640:360",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "nv12",
            "-f",
            "rawvideo",
            "pipe:1",
        ],
        &original,
    );
    let preview_count = COUNT.div_ceil(2);
    assert_eq!(
        low.len(),
        preview_count * Mode::Preview.format().frame_bytes().unwrap()
    );
    let main_stream = reference(Mode::Hevc, &original);
    drop(original);
    let low_stream = reference(Mode::Preview, &low);
    let main_units = pictures(Mode::Hevc, &main_stream);
    let low_units = split_pictures(Mode::Preview, &low_stream, preview_count);

    let mut picker = SourceBrowser::on_interface(Ipv4Addr::LOCALHOST).unwrap();
    let (mut main, mut preview) = (Publisher::new(), Publisher::new());
    let mut program = vec![Monitor::connect(
        &mut main,
        &mut picker,
        Mode::Hevc,
        PROGRAM,
        "main",
    )];
    let mut monitor = [Monitor::connect(
        &mut preview,
        &mut picker,
        Mode::Preview,
        PREVIEW,
        "low",
    )];
    wait_tally(&main, PROGRAM);
    wait_tally(&preview, PREVIEW);
    // The 90 kHz clock wraps exactly as the backup goes on air.
    let origin = u32::MAX - 44_999;
    let high_clock = MediaCadence::new(60, 1, 48_000, origin).unwrap();
    let low_clock = MediaCadence::new(30, 1, 48_000, origin).unwrap();
    for (index, &bytes) in main_units.iter().enumerate() {
        if index == 20 {
            // Join on the second independent GOP without stopping either feed.
            program.push(Monitor::connect(
                &mut main,
                &mut picker,
                Mode::Hevc,
                PREVIEW,
                "backup",
            ));
            wait_tally(&main, BOTH);
        }
        if index == 30 {
            program[1].sub.set_tally(PROGRAM).unwrap();
            wait_tally(&main, PROGRAM);
            let first = program.remove(0);
            assert_eq!(first.count, 30);
            assert!(first.stream == main_units[..30].concat());
            drop(first);
            let until = Instant::now() + TIMEOUT;
            while !main.stats().next().unwrap().stopped {
                assert!(Instant::now() < until, "viewer did not stop");
                thread::sleep(Duration::from_millis(2));
            }
            assert!(main.detach(0));
            assert_eq!(main.tally(), PROGRAM);
            assert_eq!(preview.tally(), PREVIEW);
        }
        let high = high_clock.at(index as u64).unwrap();
        if index == 30 {
            assert_eq!(high.pts_90khz, 0);
            assert_eq!(high.audio_start, 24_000);
        }
        send(&mut main, &mut program, Mode::Hevc, bytes, high);
        if index.is_multiple_of(2) {
            let low = low_clock.at((index / 2) as u64).unwrap();
            assert_eq!(low.pts_90khz, high.pts_90khz);
            assert_eq!(low.audio_start, high.audio_start);
            send(
                &mut preview,
                &mut monitor,
                Mode::Preview,
                low_units[index / 2],
                low,
            );
        }
    }
    assert_eq!(program[0].count, 21);
    assert_eq!(monitor[0].count, 21);
    assert!(
        main.stats()
            .chain(preview.stats())
            .all(|v| !v.failed && v.discarded == 0)
    );
    let frame_bytes = Mode::Hevc.format().frame_bytes().unwrap();
    assert!(
        decoded(Mode::Hevc, &program[0].stream, COUNT - 20)
            == decoded(Mode::Hevc, &main_stream, COUNT)[20 * frame_bytes..]
    );
    assert!(
        decoded(Mode::Preview, &monitor[0].stream, preview_count)
            == decoded(Mode::Preview, &low_stream, preview_count)
    );
}
