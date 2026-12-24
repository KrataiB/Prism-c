//! Offline estimate of the tradeoff between width, sign cost and
//! coefficient error. Always score against unmodified input pixels.
use super::{GeometryId, JpegXsCodec, VideoFrame};
use crate::studio_scene::{scene, strip_metrics};
use prism::codec::studio::{Decoder, HighEncoder};

const GAINS: [u8; 30] = [
    4, 3, 3, 3, 2, 2, 3, 2, 2, 2, 1, 1, 2, 1, 1, 2, 1, 1, 2, 0, 0, 1, 0, 0, 1, 0, 0, 1, 0, 0,
];

// Read q and r only from this test's own High codestream. All active
// methods still go through the ordinary packet writer and decoder.
fn levels(data: &[u8], height: u16) -> Vec<[u8; 30]> {
    let mut at = 110;
    let mut table = Vec::new();
    for row in 0..height / 4 {
        if row.is_multiple_of(4) {
            at += 6;
        }
        let [q, r] = [data[at + 3], data[at + 4]];
        table.push(std::array::from_fn(|b| {
            q.saturating_sub(GAINS[b] + u8::from(data[51 + 2 * b] < r))
                .min(15)
        }));
        at += 13 + u32::from_be_bytes([0, data[at], data[at + 1], data[at + 2]]) as usize;
    }
    assert_eq!(at + 2, data.len());
    table
}

// Try a neighbouring group width and charge five bits for each plane
// (four magnitudes plus unary length) and one per nonzero sign.
fn choose(group: &mut [i32], t: u8, weight: i64) {
    let peak = group.iter().map(|v| v.unsigned_abs()).max().unwrap();
    if peak == 0 || t == 0 || t >= 15 {
        return;
    }
    let width = (32 - peak.leading_zeros()) as u8;
    let price = weight << (2 * t);
    let error = |v: i32| i64::from(v) * i64::from(v) * 256;
    let mut best_cost = group.iter().copied().map(error).sum::<i64>();
    let mut best = [0; 4];
    for bits in width.saturating_sub(t + 2).max(1)..=width.saturating_sub(t).max(1).min(15 - t) {
        let cap = (1_i32 << (t + bits)) - 1;
        let mut cost = price * i64::from(5 * bits);
        let mut trial = [0; 4];
        let mut active = false;
        for (dst, &v) in trial.iter_mut().zip(&*group) {
            let value = v.abs().min(cap);
            let code = ((value << (bits + 1)) + (cap + 1) - value) >> (bits + t + 1);
            let mut term = code << t;
            let mut restored = term;
            while term > 0 {
                term >>= bits + 1;
                restored += term;
            }
            let keep = price + error(v.abs() - restored);
            let skip = error(v);
            if keep < skip {
                cost += keep;
                active |= code >= 1 << (bits - 1);
                *dst = v.signum() * restored;
            } else {
                cost += skip;
            }
        }
        if active && cost < best_cost {
            best_cost = cost;
            best = trial;
        }
    }
    group.copy_from_slice(&best[..group.len()]);
}

fn trim(group: &mut [i32], weight: i64) {
    let peak = group.iter().map(|v| v.abs()).max().unwrap();
    if peak <= 1 {
        return;
    }
    let top = 1_i32 << (31 - peak.leading_zeros());
    if i64::from(peak - top) * 256 <= weight * i64::from(top) {
        for v in group {
            *v = (*v).clamp(-top + 1, top - 1);
        }
    }
}

#[test]
fn group_cost_trades_sparse_signs_against_error() {
    let mut sparse = [-16, 0, 0, 0];
    trim(&mut sparse, 0);
    assert_eq!(sparse, [-15, 0, 0, 0]);
    // At t=4 one retained bit reconstructs 16 + 4 + 1.
    let mut dense = [21, -21, 21, -21];
    choose(&mut dense, 4, 64);
    assert_eq!(dense, [21, -21, 21, -21]);
    let mut weak = [16, 0, 0, 0];
    choose(&mut weak, 4, 64);
    assert_eq!(weak, [0; 4]);
}

#[test]
#[ignore = "isolated rate and distortion sweep"]
fn compare_high_conditioning() {
    const GEOM: GeometryId = GeometryId::EvenRowBoundaries;
    let mut encoder = HighEncoder::default();
    let mut decoder = Decoder::default();
    let mut output = VideoFrame::blank(1920, 1080, 0).unwrap();
    let mut trials = vec![("plain", 0, 0_i8)];
    for weight in [0, 8, 16, 32, 48, 64, 96] {
        trials.push(("trim", weight, 0));
    }
    for weight in [0, 8, 16, 32, 48, 64, 96, 128] {
        for bias in [-2, -1, 0, 1] {
            trials.push(("rd", weight, bias));
        }
    }
    for source in [scene(0), scene(3)] {
        for budget in [225_000, 250_000] {
            let allocation = crate::sender::studio_allocation(&source, budget).unwrap();
            let mut prepared = Vec::new();
            for (i, &size) in allocation.iter().enumerate() {
                let (geom, strip) = source.strip_view(GEOM, i as u8).unwrap();
                let mut image = JpegXsCodec::prepare(strip).unwrap();
                for plane in &mut image.planes[1..] {
                    super::super::studio_filter(&mut plane.data, plane.stride);
                }
                let input = std::array::from_fn(|p| image.planes[p].data.as_slice());
                let coded = encoder
                    .encode_with_gains(input, geom.height, size, &GAINS)
                    .unwrap();
                let table = levels(&coded, geom.height);
                prepared.push((image, table, coded));
            }
            for &(kind, weight, bias) in &trials {
                let mut scores = [0.0; 9];
                let mut score = 0.0;
                for (i, (image, table, coded)) in prepared.iter().enumerate() {
                    let (geom, strip) = source.strip_view(GEOM, i as u8).unwrap();
                    let input = std::array::from_fn(|p| image.planes[p].data.as_slice());
                    let candidate = encoder
                        .encode_trial(input, geom.height, coded.len(), &GAINS, |row, b, line| {
                            if b == 0 || !b.is_multiple_of(3) || kind == "plain" {
                                return;
                            }
                            let t = table[row][b].saturating_add_signed(bias);
                            for group in line.chunks_mut(4) {
                                if kind == "trim" {
                                    trim(group, weight);
                                } else {
                                    choose(group, t, weight);
                                }
                            }
                        })
                        .unwrap();
                    assert_eq!(candidate.len(), coded.len());
                    if kind == "plain" {
                        assert_eq!(&candidate, coded);
                    }
                    let [y, u, v] = decoder.decode(&candidate, geom.height).unwrap().unwrap();
                    scores[i] = strip_metrics(strip.y, &y).0;
                    score += scores[i] * f64::from(geom.height) / 1080.0;
                    let (_, dst) = output.strip_view_mut(GEOM, i as u8).unwrap();
                    dst.y.copy_from_slice(&y);
                    dst.u.copy_from_slice(&u);
                    dst.v.copy_from_slice(&v);
                }
                let (y, u, v, _) = output.quality_against(&source);
                println!(
                    "tune {} {budget} {kind} {weight} {bias} {y:.5} {u:.5} {v:.5} {score:.7} {scores:.5?}",
                    source.pts_90khz
                );
            }
        }
    }
}
