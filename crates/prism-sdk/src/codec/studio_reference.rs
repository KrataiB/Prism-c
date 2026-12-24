use super::{GeometryId, JpegXsCodec, VideoCodec, VideoFrame};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicU8;

// A separately built decoder receives a raw codestream at each strip
// height, including the short last slice. Only synthetic pixels leave Rust.
#[test]
#[ignore = "requires the pinned SVT-JPEG-XS reference decoder"]
fn studio_decodes_with_svt() {
    let root = PathBuf::from(std::env::var_os("PRISM_SVT_WORK").unwrap());
    let decoder = root.join("bin/SvtJpegxsDecApp");
    let codec = JpegXsCodec::new(crate::JpegXsConfig::default()).unwrap();
    let mut frame = VideoFrame::synthetic_1080p(7);
    for (i, y) in frame.y.iter_mut().enumerate() {
        if i % 1920 < 720 {
            *y = (16 + ((i % 1920 + 3 * (i / 1920)) % 220)) as u8;
        }
    }
    for (id, target) in [(0, 3333), (1, 29_630), (2, 33_333), (8, 28_334)] {
        let (geom, strip) = frame.strip_view(GeometryId::EvenRowBoundaries, id).unwrap();
        let mut input = JpegXsCodec::prepare(strip).unwrap();
        let bytes = codec
            .live_strip(&mut input, target, &AtomicU8::new(0))
            .unwrap();
        assert_eq!(bytes.len(), target);
        let (y, u, v) = codec.decode_strip(id, geom, 1920, &bytes).unwrap();
        let source = root.join(format!("strip-{id}.jxs"));
        let dest = root.join(format!("output-{id}.yuv"));
        fs::write(&source, &bytes).unwrap();
        let status = Command::new(&decoder)
            .arg("-i")
            .arg(source)
            .arg("-o")
            .arg(&dest)
            .args(["--lp", "1"])
            .status()
            .unwrap();
        assert!(status.success(), "SVT failed on strip {id} with {status}");
        let output = fs::read(dest).unwrap();
        let expected = [y, u, v].concat();
        assert_eq!(output.len(), expected.len(), "strip {id}");
        let mismatches = output.iter().zip(&expected).filter(|(a, b)| a != b).count();
        assert_eq!(mismatches, 0, "strip {id}");
        eprintln!(
            "SVT decoded {target} bytes at 1920x{} with identical pixels",
            geom.height
        );
    }
}
