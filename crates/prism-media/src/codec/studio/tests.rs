use super::{Encoder, Quantizer, transform};
use prism_core::Status;

#[test]
fn five_three_lifting_uses_symmetric_edges() {
    // Odd residuals [2-4, 10-6] and the rounded update of the two even samples.
    let mut samples = [2, 2, 6, 10];
    transform::split(&mut samples, &mut [0; 4]);
    assert_eq!(samples, [1, 7, -2, 4]);
}

#[test]
fn dc_widths_are_predicted_only_within_the_current_slice() {
    let y = vec![64; 1920 * 128];
    let c = vec![128; 960 * 128];
    let mut bytes = Encoder::default()
        .encode([&y, &c, &c], 128, 29_630)
        .unwrap();
    let mut pos = 98;
    for row in 0..64 {
        let start = row % 8 == 0;
        if start {
            assert_eq!(&bytes[pos..pos + 4], &[255, 32, 0, 4]);
            pos += 6;
        }
        // 60 DC samples of -1024, 15 groups with 11 magnitude bits.
        // Each unpredicted width uses 12 bits. Only Y DC needs codes.
        assert_eq!(bytes[pos + 5], if start { 0xaa } else { 0xea });
        assert_eq!(&bytes[pos + 6..pos + 11], &[0xaa; 5]);
        assert_eq!(&bytes[pos + 11..pos + 13], &[0, 83]);
        assert_eq!(
            &bytes[pos + 13..pos + 16],
            if start { &[0, 184, 8] } else { &[0, 0, 8] }
        );
        pos += 11 + usize::from(u16::from_be_bytes([bytes[pos + 1], bytes[pos + 2]]));
    }
    assert_eq!(pos, bytes.len() - 2);
    let mut decoder = super::Decoder::default();
    assert_eq!(
        decoder.decode(&bytes, 128).unwrap().unwrap(),
        [y, c.clone(), c]
    );
    bytes[109] = 0xea;
    assert_eq!(decoder.decode(&bytes, 128), Err(Status::Invalid));
}

#[test]
fn bounded_vertical_delta_codes_use_the_effective_predecessor() {
    use super::decode::relative_width;
    // Starting at 7 with minimum 4, alternate down and up until the
    // minimum is reached. Further symbols only increase the width.
    for (code, width) in [7, 6, 8, 5, 9, 4, 10, 11, 12, 13, 14, 15]
        .into_iter()
        .enumerate()
    {
        assert_eq!(relative_width(7, 4, code as u8), Ok(width));
    }
    assert_eq!(relative_width(7, 4, 12), Err(Status::Invalid));
    assert_eq!(relative_width(3, 8, 0), Ok(8));
    assert_eq!(relative_width(3, 8, 1), Ok(9));
    assert_eq!(relative_width(15, 0, 29), Ok(0));
    assert_eq!(relative_width(15, 0, 30), Err(Status::Invalid));
}

#[test]
fn custom_weights_are_signalled_and_checked_before_encoding() {
    let mut codec = Encoder::default();
    let y = vec![19; 1920 * 16];
    let c = vec![91; 960 * 16];
    let planes = [&y[..], &c[..], &c[..]];
    let mut gains = super::GAIN;
    gains[0] = 6;
    let data = codec.encode_with_gains(planes, 16, 3333, &gains).unwrap();
    assert_eq!(&data[50..56], &[6, 0, 2, 1, 2, 2]);
    assert!(
        super::Decoder::default()
            .decode(&data, 16)
            .unwrap()
            .is_some()
    );
    gains[1] = 7;
    assert_eq!(
        codec.encode_with_gains(planes, 16, 3333, &gains),
        Err(Status::Invalid)
    );
}

#[test]
fn weights_refine_one_band_at_a_time() {
    let coarse = Quantizer::from_rank(0, &super::GAIN);
    let fine = Quantizer::from_rank(Quantizer::MAX_RANK, &super::GAIN);
    for b in 0..24 {
        assert_eq!(coarse.truncation(b), 15);
        assert_eq!(fine.truncation(b), 0);
    }
    let mut previous = coarse;
    for rank in 1..=Quantizer::MAX_RANK {
        let current = Quantizer::from_rank(rank, &super::GAIN);
        let mut changed = 0;
        for band in 0..24 {
            let t = previous.truncation(band);
            let next = current.truncation(band);
            assert!(t >= next);
            changed += t - next;
        }
        assert!(changed <= 1);
        previous = current;
    }
}

#[test]
fn constant_strip_has_a_fixed_main_header_and_zero_coefficients() {
    let mut encoder = Encoder::default();
    let y = vec![128; 1920 * 16];
    let c = vec![128; 960 * 16];
    let planes = [&y[..], &c[..], &c[..]];
    assert_eq!(encoder.encode(planes, 16, 300), Err(Status::BufferTooSmall));
    assert_eq!(encoder.encode(planes, 17, 3333), Err(Status::Invalid));
    assert_eq!(
        encoder.encode([&y[..7], &c, &c], 16, 3333),
        Err(Status::Invalid)
    );
    for length in 3333..=3341 {
        let data = encoder.encode(planes, 16, length).unwrap();
        assert_eq!(data.len(), length);
        assert_eq!(
            &data[..12],
            &[255, 16, 255, 80, 0, 4, 0, 128, 255, 18, 0, 26]
        );
        assert_eq!(&data[12..16], &(length as u32).to_be_bytes());
        // Main 422.10, 2K-1, sublevel 3, Cw=0, Hsl=8, Bw=20, Fq=8 and Br=4.
        assert_eq!(
            &data[16..36],
            &[
                0x35, 0x40, 0x10, 4, 7, 128, 0, 16, 0, 0, 0, 8, 3, 4, 8, 20, 0x84, 0, 0x51, 0x54
            ]
        );
        assert_eq!(&data[98..104], &[255, 32, 0, 4, 0, 0]);
        assert_eq!(&data[109..115], &[0xaa; 6]);
        // A flat, centered plane needs only significance flags in all four packets.
        assert_eq!(&data[115..120], &[0; 5]);
        assert_eq!(&data[length - 2..], &[255, 17]);
    }
}

#[test]
fn sparse_groups_cannot_reuse_magnitudes_from_an_earlier_picture() {
    let mut codec = Encoder::default();
    let mut y = vec![128; 1920 * 16];
    let c = vec![128; 960 * 16];
    for (i, s) in y.iter_mut().enumerate() {
        if i % 93 == 0 {
            *s = 235;
        }
    }
    let first = codec.encode([&y, &c, &c], 16, 3333).unwrap();
    y.fill(128);
    let next = codec.encode([&y, &c, &c], 16, 3333).unwrap();
    assert!(first != next);
    assert!(next == Encoder::default().encode([&y, &c, &c], 16, 3333).unwrap());
}

#[test]
fn encoded_sign_cost_matches_uniform_quantization() {
    for bits in 1..=15 {
        for sample in 0..(1 << bits) {
            let limit = super::encode::sign_limit(sample, bits);
            for t in 0..bits {
                let significant = super::encode::quantize(sample, bits, t) != 0;
                assert_eq!(significant, t < limit);
            }
            assert!(limit <= bits);
        }
    }
}

#[test]
fn repeated_rows_preserve_coded_bytes_around_transitions_and_edges() {
    let mut fast = Encoder::default();
    let mut full = Encoder::default();
    for rows in [16, 136] {
        // A two-line stripe with nonzero vertical detail. Perturb each
        // component separately near the beginning, middle and final pair.
        let mut planes = super::WIDTHS.map(|width| {
            (0..rows * width)
                .map(|i| ((i / width % 2) * 77 + (i % width) / 16) as u8)
                .collect::<Vec<_>>()
        });
        for (component, line) in [(0, 0), (1, rows / 2), (2, rows - 1)] {
            let plane = &mut planes[component];
            plane[line * super::WIDTHS[component] + 17] ^= 255;
            let input = planes.each_ref().map(Vec::as_slice);
            for size in [rows * 200, rows * 229 + 7] {
                let expected = full
                    .encode_inner::<false>(input, rows as u16, size, &super::GAIN)
                    .unwrap();
                let actual = fast.encode(input, rows as u16, size).unwrap();
                assert!(
                    actual == expected,
                    "component {component} line {line} at {size} bytes"
                );
            }
        }
    }
}

#[test]
fn independent_component_reuse_never_changes_the_coded_picture() {
    let mut fast = Encoder::default();
    let mut full = Encoder::default();
    for moving in 0..3 {
        let mut planes = super::WIDTHS.map(|w| vec![36; 144 * w]);
        for (c, plane) in planes.iter_mut().enumerate() {
            let width = super::WIDTHS[c];
            for (row, line) in plane.chunks_exact_mut(width).enumerate() {
                let shift = if c == moving || row == 79 {
                    row
                } else {
                    row % 2
                };
                for (column, sample) in line.iter_mut().enumerate() {
                    *sample = ((column / 12 + shift * 5) % 243) as u8;
                }
            }
        }
        let input = planes.each_ref().map(Vec::as_slice);
        let actual = fast.encode(input, 144, 30_021).unwrap();
        let expected = full
            .encode_inner::<false>(input, 144, 30_021, &super::GAIN)
            .unwrap();
        assert!(actual == expected, "moving component {moving}");
    }
}

#[test]
fn decode_reuses_allocations_and_replaces_every_plane() {
    let mut encoder = Encoder::default();
    let mut decoder = super::Decoder::default();
    let mut planes = super::WIDTHS.map(|w| vec![13; w * 144]);
    let addresses = planes.each_ref().map(Vec::as_ptr);
    for rows in [144, 16, 128, 136, 144] {
        let y = vec![128; 1920 * rows];
        let c = vec![128; 960 * rows];
        let data = encoder
            .encode([&y, &c, &c], rows as u16, rows * 200)
            .unwrap();
        assert!(
            decoder
                .decode_reusing(&data, rows as u16, &mut planes)
                .unwrap()
        );
        assert_eq!(addresses, planes.each_ref().map(Vec::as_ptr));
        for (plane, width) in planes.iter_mut().zip(super::WIDTHS) {
            assert_eq!(plane.len(), rows * width);
            assert!(plane.iter().all(|&sample| sample == 128));
            plane.fill(255);
        }
    }
    assert!(!decoder.decode_reusing(&[], 144, &mut planes).unwrap());
}

#[test]
fn centered_strip_decodes_and_never_accepts_short_entropy_data() {
    let y = vec![128; 1920 * 16];
    let c = vec![128; 960 * 16];
    let data = Encoder::default().encode([&y, &c, &c], 16, 3333).unwrap();
    let mut decoder = super::Decoder::default();
    assert_eq!(
        decoder.decode(&data, 16).unwrap().unwrap(),
        [y, c.clone(), c]
    );
    assert!(decoder.decode(&data, 144).unwrap().is_none());
    for size in [0, 5, 98, 104, 111, 160, 275, 2998, 3332] {
        let mut cut = data[..size].to_vec();
        if size >= 16 {
            cut[12..16].copy_from_slice(&(size as u32).to_be_bytes());
        }
        assert!(!matches!(decoder.decode(&cut, 16), Ok(Some(_))));
    }
    for (index, value) in [
        (105, 0xff),
        (107, 32),
        (108, 24),
        (116, 8),
        (120, 0),
        (3332, 0),
    ] {
        let mut bad = data.clone();
        bad[index] = value;
        assert_eq!(decoder.decode(&bad, 16), Err(Status::Invalid), "at {index}");
    }
    let mut legacy = data;
    legacy[32] = 8;
    assert!(decoder.decode(&legacy, 16).unwrap().is_none());
}

#[test]
fn inverse_lifting_uses_the_next_even_sample_and_extends_the_edges() {
    let mut samples = [1, 7, -2, 4];
    transform::join(&mut samples, &mut [0; 4]);
    assert_eq!(samples, [2, 2, 6, 10]);
}

#[test]
fn packed_magnitudes_match_independent_scalar_inverse_quantization() {
    // Each bitplane is a nibble. Its most significant bit belongs to
    // the first sample. Reconstruct each scalar using the finite sum.
    for n in 1u8..=15 {
        for code in 0u32..1 << n {
            let max = (1 << n) - 1;
            let values = [code, max - code, max, 0];
            let mut bytes = [0u8; 8];
            for bit in 0..n {
                let plane = values.into_iter().fold(0, |plane, x| {
                    (plane << 1) | ((x >> (n - bit - 1)) & 1) as u8
                });
                bytes[usize::from(bit / 2)] |= plane << (4 * (1 - bit % 2));
            }
            for t in 0..=15 - n {
                let expected = values.map(|x| {
                    let sample = i32::try_from(x << t).unwrap();
                    (0..15)
                        .step_by(usize::from(n + 1))
                        .map(|shift| sample >> shift)
                        .sum::<i32>()
                });
                let mut reader = super::decode::Reader::new(&bytes);
                assert_eq!(
                    reader.magnitudes(n, t).unwrap(),
                    expected,
                    "n={n} t={t} code={code}"
                );
            }
        }
    }
}

#[test]
fn unary_lengths_stop_at_the_terminator_and_reject_missing_bits() {
    use super::decode::Reader;
    // 0, 1111111110, 10, 0, 0, 0. The nine ones cross the byte boundary.
    let mut counts = Reader::new(&[0x7f, 0xd0]);
    for count in [0, 9, 1, 0, 0, 0] {
        assert_eq!(counts.unary(), Ok(count));
    }
    assert_eq!(counts.unary(), Err(Status::Invalid));
    assert_eq!(Reader::new(&[255, 255, 255, 252]).unary(), Ok(30));
    assert_eq!(
        Reader::new(&[255, 255, 255, 254]).unary(),
        Err(Status::Invalid)
    );
    assert_eq!(Reader::new(&[255]).unary(), Err(Status::Invalid));
    let mut short = Reader::new(&[0xa7]);
    assert_eq!(short.magnitudes(1, 0), Ok([1, 0, 1, 0]));
    assert_eq!(short.magnitudes(2, 0), Err(Status::Invalid));
}

#[test]
fn vertical_costs_match_explicit_codewords_for_all_truncations() {
    use super::decode::relative_width;
    use super::encode::{delta_symbol, prediction_cost};
    for above in 0..=15 {
        for width in 0..=15 {
            for count in [1, 7, 8, 9, 16, 19] {
                let top = (0..count)
                    .map(|i| if i % 3 == 0 { above } else { width })
                    .collect::<Vec<_>>();
                let current = (0..count)
                    .map(|i| if i % 4 == 0 { width } else { above })
                    .collect::<Vec<_>>();
                let costs = prediction_cost(&top, &current);
                for t in 0..=15 {
                    let mut expected = 0;
                    for (prev, group) in top.chunks(8).zip(current.chunks(8)) {
                        let mut bits = 0;
                        for (&a, &m) in prev.iter().zip(group) {
                            let symbol = delta_symbol(a, m, t);
                            assert_eq!(relative_width(a, t, symbol), Ok(m.max(t)));
                            bits += u16::from(symbol);
                        }
                        if bits != 0 {
                            expected += bits + group.len() as u16;
                        }
                    }
                    assert_eq!(
                        costs[usize::from(t)],
                        expected,
                        "top={above} width={width} t={t} length={count}"
                    );
                }
            }
        }
    }
}

#[test]
fn dense_predictions_accumulate_the_longest_code_without_lane_carry() {
    use super::encode::prediction_cost;
    // The longest falling symbol is 29 ones followed by a zero.
    // Eight of those fill 240 bits in one significance group. The longest
    // band has 240 widths, so it takes more than one byte in total.
    let widest = [15; 240];
    let empty = [0; 240];
    let down = prediction_cost(&widest, &empty);
    let up = prediction_cost(&empty, &widest);
    for t in 0..15 {
        assert_eq!(down[t], (30 - 2 * t) as u16 * 240);
        assert_eq!(up[t], (16 - t) as u16 * 240);
    }
    assert_eq!(down[15], 0);
    assert_eq!(up[15], 0);
    // A full group can set just one lane past 127. Short groups must
    // include one terminator per present group only.
    let mut mixed = [0; 15];
    mixed[..8].fill(15);
    mixed[8] = 2;
    let bits = prediction_cost(&mixed, &[0; 15]);
    assert_eq!(bits[0], 240 + 10);
    assert_eq!(bits[1], 224 + 8);
    assert_eq!(bits[2], 208);
}

#[test]
fn nonidentical_dc_groups_can_share_a_vertical_predictor() {
    // With 14 unchanged groups a single altered width is cheaper to
    // signal using a delta, including the terminating bits of neighbours.
    let mut top = [11; 15];
    let current = top;
    top[2] = 12;
    let cost = super::encode::prediction_cost(&top, &current);
    assert_eq!(cost[0], 9);
    assert_eq!(cost[10], 9);
    assert_eq!(cost[11], 9);
    assert_eq!(cost[12], 0);
    assert_eq!(super::encode::delta_symbol(15, 0, 0), 29);
    assert_eq!(super::encode::delta_symbol(3, 11, 2), 9);
    assert_eq!(super::encode::delta_symbol(10, 11, 2), 2);
}

#[test]
fn second_vertical_level_preserves_flat_samples_and_extends_both_edges() {
    // A four-row column [128, 130, 132, 130] scales to [0,32,64,32].
    // First-level residuals [0,-32] update the low samples to [0,56].
    // Level two uses an extended right edge. Thus high=56, low=28.
    let w = 32;
    let mut signal = vec![128; 4 * w];
    signal[w..2 * w].fill(130);
    signal[2 * w..3 * w].fill(132);
    signal[3 * w..].fill(130);
    let mut bands = vec![0; 4 * w];
    let mut scratch = [0; super::WIDTH];
    transform::forward_high(
        &signal,
        0,
        &mut vec![0; 7 * w / 2],
        &mut bands,
        &mut scratch,
    );
    assert_eq!(bands[0], 28);
    assert!(bands[1..w / 2].iter().all(|&v| v == 0));
    assert_eq!(&bands[w / 2..3 * w / 4], &[56; 8]);
    assert_eq!(&bands[3 * w..7 * w / 2], &[-32; 16]);
}

#[test]
fn two_vertical_levels_reconstruct_all_rows_with_reused_storage() {
    let mut scratch = [0; super::WIDTH];
    for w in [960, 1920] {
        let mut encoder = vec![0; 7 * w / 2];
        let mut decoder = vec![0; 9 * w / 2];
        let mut bands = vec![0; 4 * w];
        for height in [144, 16, 136, 128] {
            let input: Vec<_> = (0..w * height)
                .map(|i| ((i * 101 + i / w * 29 + (i >> 6)) & 255) as u8)
                .collect();
            let mut got = vec![0; w * height];
            for row in (0..height).step_by(4) {
                transform::forward_high(&input, row, &mut encoder, &mut bands, &mut scratch);
                for v in &mut bands {
                    *v <<= 8;
                }
                transform::inverse_high(&mut got, row, &mut decoder, &mut bands, &mut scratch);
            }
            assert!(got.iter().eq(&input));
        }
    }
}

#[test]
fn high_422_uses_four_row_precincts_and_keeps_the_exact_budget() {
    use super::{Decoder, HighEncoder};
    let mut encoder = HighEncoder::default();
    let mut decoder = Decoder::default();
    for height in [16_u16, 144, 136, 128] {
        let y = vec![128; 1920 * usize::from(height)];
        let uv = &y[..y.len() / 2];
        let input = [y.as_slice(), uv, uv];
        assert_eq!(
            encoder.encode(input, height, 300),
            Err(Status::BufferTooSmall)
        );
        assert_eq!(
            encoder.encode_with_gains(input, height, 3333, &[7; 30]),
            Err(Status::Invalid)
        );
        let size = usize::from(height) * 211;
        let coded = encoder.encode(input, height, size).unwrap();
        assert_eq!(coded.len(), size);
        assert_eq!(&coded[16..20], &[0x4a, 0x40, 0x10, 4]);
        assert_eq!(&coded[26..36], &[0, 4, 3, 4, 8, 20, 0x84, 0, 0x52, 0x54]);
        assert_eq!(&coded[46..50], &[255, 20, 0, 62]);
        assert_eq!(&coded[110..116], &[255, 32, 0, 4, 0, 0]);
        assert_eq!(
            &coded[121..129],
            &[0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xa0]
        );
        assert_eq!(&coded[129..134], &[0; 5]);
        let planes = decoder.decode(&coded, height).unwrap().unwrap();
        for (p, source) in planes.iter().zip(input) {
            assert!(p.iter().eq(source));
        }
        let mut malformed = coded;
        malformed[121] = 0xff;
        assert_eq!(decoder.decode(&malformed, height), Err(Status::Invalid));
    }
}

#[test]
fn high_component_and_slice_reuse_preserves_changes_at_both_filter_edges() {
    use super::{Decoder, HighEncoder, WIDTHS};
    let mut full = HighEncoder::default();
    let mut fast = HighEncoder::default();
    let mut decoder = Decoder::default();
    for height in [16_usize, 136, 144, 128] {
        let mut planes = WIDTHS.map(|w| {
            (0..height * w)
                .map(|i| (((i / w) % 4) * 47 + (i % w) % 91) as u8)
                .collect::<Vec<_>>()
        });
        for (c, line) in [
            (0, 0),
            (2, 6),
            (1, 10),
            (0, height / 2),
            (1, height - 6),
            (2, height - 1),
        ] {
            planes[c][line * WIDTHS[c] + 93] ^= 0xeb;
            let input = planes.each_ref().map(Vec::as_slice);
            let budget = 222 * height + 5;
            let expected = full
                .encode_inner::<false>(input, height as u16, budget, &super::high::GAIN)
                .unwrap();
            let coded = fast.encode(input, height as u16, budget).unwrap();
            assert!(expected.iter().eq(&coded), "component {c} line {line}");
            let mut plain = [const { Vec::new() }; 3];
            assert!(
                decoder
                    .decode_high::<false>(&coded, height as u16, &mut plain)
                    .unwrap()
            );
            let output = decoder.decode(&coded, height as u16).unwrap().unwrap();
            assert!(output.iter().eq(&plain), "component {c} line {line}");
        }
    }
}

#[test]
fn high_trial_observes_every_precinct_without_changing_default_bytes() {
    use super::HighEncoder;
    let mut encoder = HighEncoder::default();
    let y: Vec<_> = (0..1920 * 128).map(|i| (i % 1920 / 64) as u8).collect();
    let uv = vec![128; 960 * 128];
    let input: [&[u8]; 3] = [&y, &uv, &uv];
    let original = encoder.encode(input, 128, 27_000).unwrap();
    let mut seen = [[0; 30]; 32];
    let trial = encoder
        .encode_trial(input, 128, 27_000, &super::high::GAIN, |row, band, line| {
            seen[row][band] += line.len();
        })
        .unwrap();
    assert_eq!(trial, original);
    // 4 source rows x 1920 luma + two half-width chroma components.
    assert!(seen.iter().all(|row| row.iter().sum::<usize>() == 15_360));
    assert!(
        seen.iter()
            .all(|row| row[0] == 60 && row[1] == 30 && row[27] == 1920)
    );
}
