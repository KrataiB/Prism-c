mod conditioning;

use super::{GeometryId, JpegXsCodec, VideoCodec, VideoFrame};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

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
    // Include sharp transitions, moving chroma, fine texture and both
    // budgets. Repeated paths could otherwise leave stale output on disk.
    let detail = VideoFrame::synthetic_detail_1080p(3);
    for (case, (source_frame, id, target)) in [
        (&frame, 0, 3333),
        (&frame, 1, 29_630),
        (&frame, 2, 33_333),
        (&frame, 8, 28_334),
        (&detail, 0, 3704),
        (&detail, 3, 30_000),
        (&detail, 5, 33_333),
        (&detail, 8, 31_482),
    ]
    .into_iter()
    .enumerate()
    {
        let (geom, strip) = source_frame
            .strip_view(GeometryId::EvenRowBoundaries, id)
            .unwrap();
        let mut input = JpegXsCodec::prepare(strip).unwrap();
        let high = prism::codec::studio::HighEncoder::default()
            .encode(
                std::array::from_fn(|i| input.planes[i].data.as_slice()),
                geom.height,
                target,
            )
            .unwrap();
        let stream = JpegXsCodec::high_strip(&mut input, target).unwrap();
        let main =
            JpegXsCodec::live_strip(&mut JpegXsCodec::prepare(strip).unwrap(), target).unwrap();
        for (profile, bytes) in [("main", main), ("high", high), ("publisher", stream)] {
            assert_eq!(bytes.len(), target);
            let (y, u, v) = codec.decode_strip(id, geom, 1920, &bytes).unwrap();
            let source = root.join(format!("strip-{profile}-{case}.jxs"));
            let dest = root.join(format!("output-{profile}-{case}.yuv"));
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
                "SVT decoded {profile} {target} bytes at 1920x{} with identical pixels",
                geom.height
            );
        }
    }
}

#[test]
fn studio_repeated_precincts_match_independent_inverse_lifting() {
    let mut encoder = prism::codec::studio::Encoder::default();
    let mut decoder = prism::codec::studio::Decoder::default();
    for rows in [16, 136] {
        let mut planes = [1920, 960, 960].map(|w| {
            (0..rows * w)
                .map(|i| if i / w % 2 == 0 { 23 } else { 216 })
                .collect::<Vec<_>>()
        });
        for line in [0, 8, rows - 3] {
            planes[0][1920 * line + 700] = 128;
            let bytes = encoder
                .encode(
                    planes.each_ref().map(Vec::as_slice),
                    rows as u16,
                    rows * 230,
                )
                .unwrap();
            let general =
                oxideav_jpegxs::decode_with(&bytes, &oxideav_jpegxs::DecodeOptions::default())
                    .unwrap();
            let fast = decoder.decode(&bytes, rows as u16).unwrap().unwrap();
            for (plane, reference) in fast.iter().zip(&general.planes) {
                assert!(
                    plane == &reference.data,
                    "height {rows}, changed row {line}"
                );
            }
        }
    }
}

#[test]
fn studio_repeated_slices_match_independent_inverse_lifting() {
    let mut encoder = prism::codec::studio::Encoder::default();
    let mut decoder = prism::codec::studio::Decoder::default();
    let mut planes = [1920, 960, 960].map(|w| {
        (0..144 * w)
            .map(|i| ((i / w % 16) * 11 + (i % w) / 32) as u8)
            .collect::<Vec<_>>()
    });
    for row in [127, 81, 29] {
        planes[0][row * 1920 + 14] ^= 255;
        let bytes = encoder
            .encode(planes.each_ref().map(Vec::as_slice), 144, 35_000)
            .unwrap();
        let reference =
            oxideav_jpegxs::decode_with(&bytes, &oxideav_jpegxs::DecodeOptions::default()).unwrap();
        let actual = decoder.decode(&bytes, 144).unwrap().unwrap();
        for (decoded, expected) in actual.iter().zip(&reference.planes) {
            assert!(decoded == &expected.data, "slice transition at {row}");
        }
    }
}

#[test]
fn studio_pixels_match_general_jpegxs_decode() {
    let codec = JpegXsCodec::new(crate::JpegXsConfig::default()).unwrap();
    let mut frame = VideoFrame::synthetic_1080p(3);
    let mut state = 0x1020_3040u32;
    for plane in [&mut frame.y, &mut frame.u, &mut frame.v] {
        for sample in plane.iter_mut().take(1920 * 16) {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *sample = (state >> 24) as u8;
        }
    }
    let mut decoder = prism::codec::studio::Decoder::default();
    for (id, target) in [(0, 3333), (1, 29_630), (0, 48_001)] {
        let (geom, strip) = frame.strip_view(GeometryId::EvenRowBoundaries, id).unwrap();
        let mut input = JpegXsCodec::prepare(strip).unwrap();
        let high = prism::codec::studio::HighEncoder::default()
            .encode(
                std::array::from_fn(|i| input.planes[i].data.as_slice()),
                geom.height,
                target,
            )
            .unwrap();
        let main = JpegXsCodec::live_strip(&mut input, target).unwrap();
        for bytes in [main, high] {
            let general =
                oxideav_jpegxs::decode_with(&bytes, &oxideav_jpegxs::DecodeOptions::default())
                    .unwrap();
            let fast = decoder.decode(&bytes, geom.height).unwrap().unwrap();
            let (y, u, v) = codec.decode_strip(id, geom, 1920, &bytes).unwrap();
            for ((plane, reference), sdk) in fast.iter().zip(&general.planes).zip([y, u, v]) {
                assert!(
                    plane == &reference.data,
                    "mismatch against oxideav on strip {id}"
                );
                assert!(plane == &sdk);
            }
        }
    }
}

// Diagnostic comparison only. The acceptance gate still runs the actual
// UDP publisher and compares its output against all eight source pictures.
#[test]
#[ignore = "isolated Studio rate allocation experiment"]
fn compare_studio_gains() {
    use crate::studio_scene::{scene, ssim};
    use prism::codec::studio::{Decoder, Encoder};
    const GEOM: GeometryId = GeometryId::EvenRowBoundaries;
    const BASE: [u8; 8] = [2, 2, 1, 1, 0, 0, 0, 0];
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let mut output = VideoFrame::blank(1920, 1080, 0).unwrap();
    let candidates = [
        ("annex", BASE, BASE),
        ("y1", BASE.map(|g| g + 1), BASE),
        ("y2", BASE.map(|g| g + 2), BASE),
        ("mid1", [3, 3, 2, 2, 2, 1, 1, 1], BASE),
        ("mid2", [3, 3, 2, 2, 3, 1, 1, 1], BASE),
        ("mid3", [4, 3, 2, 2, 4, 1, 1, 1], BASE),
        ("mid4", [3, 2, 1, 1, 2, 0, 0, 0], BASE),
        ("mid5", [3, 2, 1, 1, 3, 0, 0, 0], BASE),
        ("mid6", [3, 2, 1, 1, 4, 0, 0, 0], BASE),
        ("coarse", [3, 1, 1, 1, 2, 1, 1, 0], BASE),
        ("fine", [3, 2, 2, 2, 2, 2, 2, 1], BASE),
        ("diagonal", [3, 2, 2, 2, 1, 1, 1, 2], BASE),
        ("v", [3, 2, 2, 2, 1, 1, 2, 1], BASE),
        ("v2", [4, 3, 2, 2, 1, 1, 3, 1], BASE),
        ("midc", [4, 3, 2, 2, 3, 1, 1, 1], [3, 2, 1, 1, 0, 0, 0, 0]),
        ("dc", [4, 2, 1, 1, 0, 0, 0, 0], BASE),
        ("low", [4, 3, 2, 1, 1, 0, 0, 0], BASE),
        ("flat", [2, 1, 1, 1, 1, 1, 1, 0], BASE),
        ("edge", [3, 2, 2, 2, 2, 2, 1, 0], BASE),
        ("detail", [3, 2, 2, 2, 2, 1, 2, 1], BASE),
        ("chroma", [3, 2, 2, 1, 1, 1, 1, 0], [3, 1, 1, 0, 0, 0, 0, 0]),
        ("all", [3, 2, 2, 1, 1, 1, 1, 0], [2, 2, 2, 1, 1, 1, 0, 0]),
    ];
    compare_strip_rates(&scene(0), &candidates);
    for source in [scene(0), scene(3)] {
        for size in [225_000, 250_000] {
            let weighted = crate::sender::studio_allocation(&source, size).unwrap();
            let uniform = std::array::from_fn(|id| {
                let (geometry, _) = source.strip_view(GEOM, id as u8).unwrap();
                size * usize::from(geometry.row_end) / 1080
                    - size * usize::from(geometry.row_start) / 1080
            });
            let mut remainder = 0;
            let blend = std::array::from_fn(|id| {
                let sum = weighted[id] + uniform[id] + remainder;
                remainder = sum % 2;
                sum / 2
            });
            for (kind, allocation) in [("", weighted), ("-mixed", blend), ("-uniform", uniform)] {
                eprintln!("strip allocation {kind} {allocation:?}");
                assert_eq!(allocation.iter().sum::<usize>(), size);
                for (name, luma, chroma) in candidates {
                    let gains = std::array::from_fn(|i| {
                        if i % 3 == 0 {
                            luma[i / 3]
                        } else {
                            chroma[i / 3]
                        }
                    });
                    for smooth_y in [true, false] {
                        if !kind.is_empty() && smooth_y {
                            continue;
                        }
                        for (id, &bytes) in allocation.iter().enumerate() {
                            let (geom, strip) = source.strip_view(GEOM, id as u8).unwrap();
                            let mut image = JpegXsCodec::prepare(strip).unwrap();
                            for plane in image.planes.iter_mut().skip(usize::from(!smooth_y)) {
                                super::studio_filter(&mut plane.data, plane.stride);
                            }
                            let input = std::array::from_fn(|i| image.planes[i].data.as_slice());
                            let coded = encoder
                                .encode_with_gains(input, geom.height, bytes, &gains)
                                .unwrap();
                            assert_eq!(coded.len(), bytes);
                            if !smooth_y && matches!(name, "y1" | "mid2") && source.pts_90khz == 0 {
                                // Record the slice head and the first predictive precinct.
                                let first = 104;
                                let second = first
                                    + 11
                                    + u32::from_be_bytes([
                                        0,
                                        coded[first],
                                        coded[first + 1],
                                        coded[first + 2],
                                    ]) as usize;
                                let head = |at: usize| {
                                    (
                                        coded[at + 3],
                                        coded[at + 4],
                                        u16::from_be_bytes([coded[at + 1], coded[at + 2]]),
                                    )
                                };
                                eprintln!(
                                    "ranks {name}{kind} {size} {id} {bytes} {:?} {:?}",
                                    head(first),
                                    head(second)
                                );
                            }
                            let [y, u, v] = decoder.decode(&coded, geom.height).unwrap().unwrap();
                            let (_, dst) = output.strip_view_mut(GEOM, id as u8).unwrap();
                            dst.y.copy_from_slice(&y);
                            dst.u.copy_from_slice(&u);
                            dst.v.copy_from_slice(&v);
                        }
                        let (y, u, v, _) = output.quality_against(&source);
                        let score = ssim(&source.y, &output.y);
                        eprintln!(
                            "trial {} {size} {name}{kind} {smooth_y} {y:.5} {u:.5} {v:.5} {score:.7}",
                            source.pts_90khz
                        );
                    }
                }
            }
        }
    }
}

// Compute a descriptive rate curve without selecting encoder parameters
// for a real stream. Score decoded pixels against the original samples.
fn compare_strip_rates(source: &VideoFrame, candidates: &[(&str, [u8; 8], [u8; 8])]) {
    use prism::codec::studio::{Decoder, Encoder};
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    for id in [1, 4, 7] {
        let (geom, strip) = source
            .strip_view(GeometryId::EvenRowBoundaries, id)
            .unwrap();
        let mut image = JpegXsCodec::prepare(strip).unwrap();
        for plane in image.planes.iter_mut().skip(1) {
            super::studio_filter(&mut plane.data, plane.stride);
        }
        for bpp in [
            40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 90, 95, 100, 110, 120, 130, 140, 150, 160, 170,
            180, 190, 200,
        ] {
            let bytes = strip.y.len() * bpp / 800;
            let mut best = (0.0, "", 0.0, 0.0, 0.0);
            let mut highest_ssim = 0.0_f64;
            for &(name, luma, chroma) in candidates {
                let gains = std::array::from_fn(|i| {
                    if i % 3 == 0 {
                        luma[i / 3]
                    } else {
                        chroma[i / 3]
                    }
                });
                let input = std::array::from_fn(|i| image.planes[i].data.as_slice());
                let coded = encoder
                    .encode_with_gains(input, geom.height, bytes, &gains)
                    .unwrap();
                let [y, u, v] = decoder.decode(&coded, geom.height).unwrap().unwrap();
                let (score, y_error) = crate::studio_scene::strip_metrics(strip.y, &y);
                highest_ssim = highest_ssim.max(score);
                let error = |a: &[u8], b: &[u8]| {
                    a.iter()
                        .zip(b)
                        .map(|(&x, &y)| f64::from(x.abs_diff(y)).powi(2))
                        .sum::<f64>()
                        / f64::from(u32::try_from(a.len()).unwrap())
                };
                let u_error = error(strip.u, &u);
                let v_error = error(strip.v, &v);
                if y_error.max(u_error).max(v_error) <= 6.5025 && score > best.0 {
                    best = (score, name, y_error, u_error, v_error);
                }
            }
            eprintln!("curve {id} {bpp} {bytes} {best:.5?} {highest_ssim:.5}");
        }
    }
}

#[test]
#[ignore = "isolated four-row precinct quality comparison"]
fn compare_high_gains() {
    use crate::studio_scene::{scene, strip_metrics};
    use prism::codec::studio::{Decoder, HighEncoder};
    const GEOM: GeometryId = GeometryId::EvenRowBoundaries;
    const BASE: [u8; 10] = [3, 2, 2, 1, 1, 1, 0, 0, 0, 0];
    let candidates = [
        ("annex", BASE),
        ("y1", BASE.map(|v| v + 1)),
        ("y2", BASE.map(|v| v + 2)),
        ("diag1", [4, 3, 3, 2, 2, 2, 2, 1, 1, 1]),
        ("diag2", [4, 3, 3, 2, 2, 2, 3, 1, 1, 1]),
        ("diag3", [5, 4, 4, 3, 3, 3, 4, 2, 2, 2]),
        ("edge", [4, 3, 3, 2, 2, 2, 2, 2, 1, 1]),
        ("low", [5, 3, 3, 2, 2, 2, 2, 1, 1, 0]),
        ("detail", [5, 4, 3, 2, 3, 2, 3, 2, 2, 1]),
        ("mid", [4, 3, 3, 2, 3, 2, 3, 1, 1, 1]),
    ];
    let mut encoder = HighEncoder::default();
    let mut decoder = Decoder::default();
    let mut output = VideoFrame::blank(1920, 1080, 0).unwrap();
    high_rate_curve(&scene(0));
    for source in [scene(0), scene(3)] {
        for size in [225_000, 250_000] {
            let weighted = crate::sender::studio_allocation(&source, size).unwrap();
            let uniform = std::array::from_fn(|id| {
                let (g, _) = source.strip_view(GEOM, id as u8).unwrap();
                size * usize::from(g.row_end) / 1080 - size * usize::from(g.row_start) / 1080
            });
            let mut carry = 0;
            let mixed = std::array::from_fn(|i| {
                let sum = weighted[i] + uniform[i] + carry;
                carry = sum % 2;
                sum / 2
            });
            for (kind, allocation) in [
                ("weighted", weighted),
                ("mixed", mixed),
                ("uniform", uniform),
            ] {
                assert_eq!(allocation.iter().sum::<usize>(), size);
                for (name, luma) in candidates {
                    let gains =
                        std::array::from_fn(|i| if i % 3 == 0 { luma[i / 3] } else { BASE[i / 3] });
                    let mut scores = [0.0; 9];
                    let mut score = 0.0;
                    for (i, &bytes) in allocation.iter().enumerate() {
                        let (geom, strip) = source.strip_view(GEOM, i as u8).unwrap();
                        let mut image = JpegXsCodec::prepare(strip).unwrap();
                        for plane in &mut image.planes[1..] {
                            super::studio_filter(&mut plane.data, plane.stride);
                        }
                        let planes = std::array::from_fn(|i| image.planes[i].data.as_slice());
                        let coded = encoder
                            .encode_with_gains(planes, geom.height, bytes, &gains)
                            .unwrap();
                        assert_eq!(coded.len(), bytes);
                        let [y, u, v] = decoder.decode(&coded, geom.height).unwrap().unwrap();
                        scores[i] = strip_metrics(strip.y, &y).0;
                        score += scores[i] * f64::from(geom.height) / 1080.0;
                        let (_, dst) = output.strip_view_mut(GEOM, i as u8).unwrap();
                        dst.y.copy_from_slice(&y);
                        dst.u.copy_from_slice(&u);
                        dst.v.copy_from_slice(&v);
                    }
                    let (y, u, v, _) = output.quality_against(&source);
                    eprintln!(
                        "high {} {size} {kind} {name} {y:.5} {u:.5} {v:.5} {score:.7} {scores:.5?}",
                        source.pts_90khz
                    );
                }
            }
        }
    }
}

// Diagnostic coordinate search on a single strip at a time. It estimates
// headroom for a content-aware allocator. Never run this on the send path
// or select a setting based on a frame number or fixture type.
fn high_rate_curve(source: &VideoFrame) {
    use crate::studio_scene::strip_metrics;
    use prism::codec::studio::{Decoder, HighEncoder};
    let mut encoder = HighEncoder::default();
    let mut decoder = Decoder::default();
    for id in [1, 4, 7] {
        let (geom, strip) = source
            .strip_view(GeometryId::EvenRowBoundaries, id)
            .unwrap();
        let mut image = JpegXsCodec::prepare(strip).unwrap();
        for plane in &mut image.planes[1..] {
            super::studio_filter(&mut plane.data, plane.stride);
        }
        let input = std::array::from_fn(|i| image.planes[i].data.as_slice());
        for bpp in [
            40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 90, 95, 100, 110, 120, 130, 140, 150, 160, 170,
        ] {
            let size = strip.y.len() * bpp / 800;
            let mut best = (f64::NEG_INFINITY, 0.0, [0.0; 3], [0; 20]);
            let mut cost = |weights: [u8; 20]| {
                let gains = std::array::from_fn(|i| weights[i / 3 + 10 * usize::from(i % 3 != 0)]);
                let coded = encoder
                    .encode_with_gains(input, geom.height, size, &gains)
                    .unwrap();
                let [y, u, v] = decoder.decode(&coded, geom.height).unwrap().unwrap();
                let (score, ye) = strip_metrics(strip.y, &y);
                let error = |a: &[u8], b: &[u8]| {
                    a.iter()
                        .zip(b)
                        .map(|(&x, &y)| f64::from(x.abs_diff(y)).powi(2))
                        .sum::<f64>()
                        / f64::from(u32::try_from(a.len()).unwrap())
                };
                let mse = [ye, error(strip.u, &u), error(strip.v, &v)];
                let excess = mse.iter().map(|e| (*e - 6.3).max(0.0)).sum::<f64>();
                let merit = score - 0.004 * excess;
                (merit, score, mse, weights)
            };
            for weights in [
                [4, 3, 3, 2, 2, 2, 2, 1, 1, 1, 3, 2, 2, 1, 1, 1, 0, 0, 0, 0],
                [5, 4, 4, 3, 3, 3, 2, 2, 2, 2, 3, 2, 2, 1, 1, 1, 0, 0, 0, 0],
                [5, 3, 3, 2, 2, 2, 3, 1, 1, 1, 3, 1, 1, 0, 0, 0, 0, 0, 0, 0],
                [4, 3, 3, 2, 2, 2, 2, 1, 1, 3, 3, 1, 1, 1, 0, 0, 0, 0, 0, 0],
                [4, 3, 3, 2, 2, 2, 4, 1, 1, 2, 3, 2, 2, 1, 1, 1, 0, 0, 0, 0],
            ] {
                let row = cost(weights);
                if row.0 > best.0 {
                    best = row;
                }
            }
            for _ in 0..2 {
                for k in [6, 9, 4, 8, 7, 5, 10, 11, 12, 13, 14, 17, 3, 0, 1, 2] {
                    let mut weights = best.3;
                    for value in weights[k].saturating_sub(2)..=(weights[k] + 2).min(6) {
                        if value == best.3[k] {
                            continue;
                        }
                        weights[k] = value;
                        let row = cost(weights);
                        if row.0 > best.0 {
                            best = row;
                        }
                    }
                }
            }
            eprintln!(
                "frontier {id} {bpp} {:.7} {:.5?} {:?}",
                best.1, best.2, best.3
            );
        }
    }
}
