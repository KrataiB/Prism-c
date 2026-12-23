//! The candidate is always the library under test. Only v0.2.0 runs as a CLI.

use std::fs::{self, File};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use prism_sdk::{
    CodecKind, KeyIdentity, PixelFormat, PxvReader, PxvWriter, Receiver, Sender, StreamConfig,
};

const PTS: [u32; 4] = [913, 2413, 3913, 5413];

// Independent PXV v1 fixture, not produced by the SDK's header or plane writers.
fn recording(format: PixelFormat) -> Vec<u8> {
    let (id, size) = match format {
        PixelFormat::I422 => (0, 4_147_200_u32),
        PixelFormat::Nv12 => (2, 3_110_400_u32),
        _ => unreachable!(),
    };
    let mut bytes = b"PXV1\x00\x01".to_vec();
    bytes.extend([id, 0]);
    for field in [1920_u16, 1080, 60, 1] {
        bytes.extend(field.to_be_bytes());
    }
    bytes.extend(4_u32.to_be_bytes());
    bytes.extend(size.to_be_bytes());
    bytes.extend([0; 8]);
    for (i, pts) in PTS.into_iter().enumerate() {
        bytes.extend(pts.to_be_bytes());
        for row in 0..1080 {
            bytes.extend(std::iter::repeat_n(
                32 + ((row / 12 + i * 7) % 180) as u8,
                1920,
            ));
        }
        let (u, v) = (80 + i as u8, 162 - i as u8);
        if format == PixelFormat::Nv12 {
            bytes.extend([u, v].repeat(1920 * 1080 / 4));
        } else {
            bytes.extend(std::iter::repeat_n(u, 1920 * 1080 / 2));
            bytes.extend(std::iter::repeat_n(v, 1920 * 1080 / 2));
        }
    }
    bytes
}

struct Reference {
    child: Child,
    log: PathBuf,
}

impl Reference {
    fn start(dir: &Path, args: &[&str]) -> Self {
        let log = dir.join("reference.log");
        let child = Command::new(std::env::var_os("PRISM_REFERENCE").expect("v0.2.0 binary"))
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Self { child, log }
    }

    fn listening_address(&mut self) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            let text = fs::read_to_string(&self.log).unwrap();
            for line in text.split_inclusive('\n') {
                if line.ends_with('\n')
                    && let Some(addr) = line.strip_prefix("listening on ")
                {
                    let addr: SocketAddr = addr.trim().parse().unwrap();
                    assert!(addr.ip().is_loopback());
                    return addr;
                }
            }
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "reference exited before bind"
            );
            thread::sleep(Duration::from_millis(20));
        }
        panic!("reference did not bind");
    }

    fn finish(mut self) -> String {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "reference exited with {status}");
                return fs::read_to_string(&self.log).unwrap();
            }
            assert!(Instant::now() < deadline, "reference timed out");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn identities(dir: &Path) -> (KeyIdentity, [u8; 32]) {
    let sdk = KeyIdentity::generate().unwrap();
    sdk.save(dir.join("sdk.key"), false).unwrap();
    let shown = Reference::start(dir, &["identity", "show", "--key-file", "sdk.key"]).finish();
    let created = Reference::start(dir, &["identity", "init", "--key-file", "old.key"]).finish();
    let old = KeyIdentity::load(dir.join("old.key")).unwrap();
    for (text, id) in [(&shown, &sdk), (&created, &old)] {
        let public = text
            .lines()
            .find_map(|line| line.strip_prefix("public key:"));
        assert_eq!(public.unwrap().trim(), id.public_hex());
    }
    let code = Reference::start(
        dir,
        &[
            "pair",
            "--key-file",
            "old.key",
            "--peer-pub",
            &sdk.public_hex(),
        ],
    )
    .finish();
    let expected = prism::identity::pairing_code(sdk.public_key(), old.public_key());
    assert_eq!(code.trim(), format!("{expected:06}"));
    (sdk, old.public_key())
}

fn exchange(format: PixelFormat, sdk_sends: bool) {
    let token = if format == PixelFormat::Nv12 {
        "nv12"
    } else {
        "yuv422p"
    };
    let dir = PathBuf::from(std::env::var_os("PRISM_INTEROP_DIR").expect("private run directory"))
        .join(format!("{token}-{sdk_sends}"));
    fs::create_dir(&dir).unwrap();
    let (id, peer) = identities(&dir);
    let public = id.public_hex();
    let bind = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut cfg = StreamConfig::default_1080p60(bind, id, peer, CodecKind::Lossless);
    let source = recording(format);
    let output = dir.join("received.pxv");
    let options = [
        "--codec",
        "t4",
        "--pix-format",
        token,
        "--key-file",
        "old.key",
        "--peer-pub",
        &public,
    ];
    if sdk_sends {
        let mut args = vec![
            "recv",
            "--bind",
            "127.0.0.1:0",
            "--frames",
            "4",
            "--output",
            "received.pxv",
        ];
        args.extend(options);
        let mut reference = Reference::start(&dir, &args);
        cfg.peer_addr = Some(reference.listening_address());
        let mut reader = PxvReader::from_reader(source.as_slice()).unwrap();
        let mut tx = Sender::connect_with_pixel_format(cfg, format).unwrap();
        for (index, pts) in PTS.into_iter().enumerate() {
            let frame = reader.read_frame_buffer().unwrap().unwrap();
            assert_eq!(frame.pts_90khz(), pts);
            assert_eq!(tx.send_frame_buffer(&frame).unwrap().frame_id, index as u32);
        }
        assert!(reader.read_frame_buffer().unwrap().is_none());
        reference.finish();
        tx.close();
    } else {
        fs::write(dir.join("source.pxv"), &source).unwrap();
        let bound = Receiver::bind_with_pixel_format(cfg, format).unwrap();
        let addr = format!("127.0.0.1:{}", bound.local_port().unwrap());
        let mut args = vec!["send", "--input", "source.pxv", "--peer", &addr];
        args.extend(options);
        let reference = Reference::start(&dir, &args);
        let mut rx = bound.accept().unwrap();
        let mut writer =
            PxvWriter::create_with_pixel_format(&output, 1920, 1080, 60, 1, format).unwrap();
        for (index, pts) in PTS.into_iter().enumerate() {
            let picture = rx
                .recv_frame_buffer(2_000)
                .unwrap()
                .expect("missing picture");
            assert!(picture.is_complete());
            assert_eq!(picture.frame_id, index as u32);
            assert_eq!(picture.pts_90khz, pts);
            writer.write_frame_buffer(&picture.frame).unwrap();
        }
        writer.finish().unwrap();
        reference.finish();
        rx.close();
    }
    assert!(
        fs::read(&output).unwrap() == source,
        "PXV file differs from literal fixture"
    );
    let mut reader = PxvReader::open(output).unwrap();
    let header = reader.header();
    assert_eq!(header.pixfmt, format);
    assert_eq!((header.width, header.height), (1920, 1080));
    assert_eq!(
        (header.fps_num, header.fps_den, header.frame_count),
        (60, 1, 4)
    );
    for pts in PTS {
        assert_eq!(
            reader.read_frame_buffer().unwrap().unwrap().pts_90khz(),
            pts
        );
    }
    assert!(reader.read_frame_buffer().unwrap().is_none());
    let info = Reference::start(&dir, &["info", "received.pxv"]).finish();
    let layout = if format == PixelFormat::Nv12 {
        "nv12 8-bit 4:2:0"
    } else {
        "yuv422p 8-bit planar"
    };
    for (field, expected) in [
        ("format", format!("PXV1 ({layout})")),
        ("resolution", "1920x1080".into()),
        ("fps", "60/1 (60.000)".into()),
        ("frames", "4".into()),
    ] {
        let value = info
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(name, _)| *name == field);
        assert_eq!(value.unwrap().1.trim(), expected);
    }
}

#[test]
#[ignore = "requires the pinned v0.2.0 binary; mandatory in interop CI"]
fn sdk_to_reference_i422() {
    exchange(PixelFormat::I422, true);
}

#[test]
#[ignore = "requires the pinned v0.2.0 binary; mandatory in interop CI"]
fn sdk_to_reference_nv12() {
    exchange(PixelFormat::Nv12, true);
}

#[test]
#[ignore = "requires the pinned v0.2.0 binary; mandatory in interop CI"]
fn reference_to_sdk_i422() {
    exchange(PixelFormat::I422, false);
}

#[test]
#[ignore = "requires the pinned v0.2.0 binary; mandatory in interop CI"]
fn reference_to_sdk_nv12() {
    exchange(PixelFormat::Nv12, false);
}
