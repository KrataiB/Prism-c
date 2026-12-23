//! Release probes for the lossless codecs and P1/P2.1 media paths.
//! Emits one JSON line per measurement.

mod stream;

use std::hint::black_box;
use std::process::ExitCode;
use std::time::Instant;

use prism::codec::{geometry, lossless};
use prism::p1::wire as p1;

const SAMPLES: usize = 101;
const WARMUP: usize = 10;
const PIXELS: usize = 1920 * 16;

fn report(name: &str, times: &mut [u64], bytes_per_sample: usize, working_bytes: usize) -> bool {
    let total: u64 = times.iter().sum();
    times.sort_unstable();
    if total == 0 {
        eprintln!("measurement failed for {name}");
        return false;
    }
    let median = times[times.len() / 2];
    let p95 = times[(times.len() * 95) / 100];
    let p99 = times[(times.len() * 99) / 100];
    #[allow(clippy::cast_precision_loss)]
    let mib_per_s = bytes_per_sample as f64 * times.len() as f64 * 1e9 / total as f64 / 1_048_576.0;
    println!(
        "{{\"name\":\"{name}\",\"samples\":{},\"bytes_per_sample\":{bytes_per_sample},\"median_ns\":{median},\"p95_ns\":{p95},\"p99_ns\":{p99},\"MiB_per_s\":{mib_per_s:.3},\"working_buffer_bytes\":{working_bytes},\"process_peak_rss_bytes\":{}}}",
        times.len(),
        prism_platform::process::peak_rss_bytes(),
    );
    true
}

fn main() -> ExitCode {
    let mut src = vec![0u8; PIXELS * 2];
    let mut dst = vec![0u8; PIXELS * 2];
    let mut encoded = vec![0u8; geometry::SHORT_TAIL_PLANAR_MAX_STRIP_BYTES];
    for (i, b) in src.iter_mut().enumerate() {
        *b = ((i * 73 + i / 1920 * 19) % 256) as u8;
    }

    let (src_y, src_rest) = src.split_at(PIXELS);
    let (src_u, src_v) = src_rest.split_at(PIXELS / 2);
    let input = lossless::Strip {
        width: 1920,
        height: 16,
        y: src_y,
        u: src_u,
        v: src_v,
        y_stride: 1920,
        u_stride: 960,
        v_stride: 960,
    };
    let codecs = [
        geometry::LosslessCodec::PredictiveBlocks,
        geometry::LosslessCodec::SplitBlocks,
        geometry::LosslessCodec::Radix10,
        geometry::LosslessCodec::Radix10ShortTail,
        geometry::LosslessCodec::RowRuns,
    ];
    let mut times = [0u64; SAMPLES];
    let mut ok = true;
    for codec in codecs {
        for i in 0..SAMPLES + WARMUP {
            // Clear outside the timer so every iteration verifies a fresh decode.
            dst.fill(0);
            let start = Instant::now();
            let len = lossless::encode(codec, 0, input, &mut encoded).expect("encode");
            {
                let (dst_y, dst_rest) = dst.split_at_mut(PIXELS);
                let (dst_u, dst_v) = dst_rest.split_at_mut(PIXELS / 2);
                lossless::decode(
                    codec,
                    0,
                    black_box(&encoded[..len]),
                    lossless::StripMut {
                        width: 1920,
                        height: 16,
                        y: dst_y,
                        u: dst_u,
                        v: dst_v,
                        y_stride: 1920,
                        u_stride: 960,
                        v_stride: 960,
                    },
                )
                .expect("decode");
            }
            let elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            assert_eq!(src, dst, "codec round trip must be byte exact");
            if i >= WARMUP {
                times[i - WARMUP] = elapsed;
            }
        }
        ok &= report(
            &format!("{codec:?} (encode+decode)"),
            &mut times,
            PIXELS * 2,
            PIXELS * 4 + geometry::SHORT_TAIL_PLANAR_MAX_STRIP_BYTES,
        );
    }

    let mut packet = [0u8; p1::MAX_PACKET];
    let count = p1::frag_count((PIXELS * 2) as u32);
    for i in 0..SAMPLES + WARMUP {
        let start = Instant::now();
        for _ in 0..100 {
            for f in 0..count {
                let n = p1::encode_original(0, f, 1, &src, (PIXELS * 2) as u32, &mut packet)
                    .expect("p1 original");
                black_box(&packet[..n]);
            }
            let n =
                p1::encode_parity(0, 1, &src, (PIXELS * 2) as u32, &mut packet).expect("p1 parity");
            black_box(&packet[..n]);
        }
        if i >= WARMUP {
            times[i - WARMUP] = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        }
    }
    ok &= report(
        "P1 packetization",
        &mut times,
        PIXELS * 2 * 100,
        PIXELS * 2 + packet.len(),
    );

    ok &= stream::run();
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
