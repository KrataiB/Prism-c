use std::hint::black_box;
use std::time::Instant;

use prism::codec::{geometry, lossless};
use prism::crypto::AeadAlg;
use prism::media::{keys::MediaContext, receiver, sender};
use prism::protocol::{BurstGroupSize, CodecProfile, GeometryId, flags};

use super::{SAMPLES, WARMUP, report};

fn measure(mut operation: impl FnMut()) -> [u64; SAMPLES] {
    for _ in 0..WARMUP {
        operation();
    }
    std::array::from_fn(|_| {
        let start = Instant::now();
        operation();
        u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    })
}

fn fill_samples(samples: &mut [u8]) {
    let mut state = 5260u32;
    for sample in samples {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *sample = state as u8;
    }
}

fn lossless_planar(strip_id: u8) -> bool {
    let geom = geometry::strip_geom(GeometryId::ShortTail, strip_id).unwrap();
    let width = usize::from(geometry::WIDTH_1080P);
    let luma = width * usize::from(geom.height);
    let mut input = vec![0; luma * 2];
    fill_samples(&mut input);
    let (y, chroma) = input.split_at(luma);
    let (u, v) = chroma.split_at(luma / 2);
    let mut output = vec![0; input.len()];
    let mut coded = vec![0; geometry::SHORT_TAIL_PLANAR_MAX_STRIP_BYTES];
    let mut enc_scratch = lossless::Scratch::default();
    let mut dec_scratch = lossless::Scratch::default();
    let mut coded_len = 0;
    let mut encode = measure(|| {
        coded_len = lossless::encode_with_scratch(
            geometry::LosslessCodec::RowRuns,
            strip_id,
            black_box(lossless::Strip {
                width: geometry::WIDTH_1080P,
                height: geom.height,
                y,
                u,
                v,
                y_stride: width,
                u_stride: width / 2,
                v_stride: width / 2,
            }),
            &mut coded,
            &mut enc_scratch,
        )
        .expect("encode planar lossless strip");
    });
    let (y, chroma) = output.split_at_mut(luma);
    let (u, v) = chroma.split_at_mut(luma / 2);
    let mut decode = measure(|| {
        lossless::decode_with_scratch(
            geometry::LosslessCodec::RowRuns,
            strip_id,
            black_box(&coded[..coded_len]),
            lossless::StripMut {
                width: geometry::WIDTH_1080P,
                height: geom.height,
                y,
                u,
                v,
                y_stride: width,
                u_stride: width / 2,
                v_stride: width / 2,
            },
            &mut dec_scratch,
        )
        .expect("decode planar lossless strip");
        black_box(&*y);
    });
    assert_eq!(input, output);
    report_codec(
        "planar",
        geom.height,
        input.len(),
        coded.len(),
        &mut encode,
        &mut decode,
    )
}

fn lossless_nv12(strip_id: u8) -> bool {
    let geom = geometry::strip_geom(GeometryId::EvenRowBoundaries, strip_id).unwrap();
    let luma = usize::from(geometry::WIDTH_1080P) * usize::from(geom.height);
    let mut input = vec![0; luma + luma / 2];
    fill_samples(&mut input);
    let (y, uv) = input.split_at(luma);
    let mut output = vec![0; input.len()];
    let (oy, ouv) = output.split_at_mut(luma);
    let mut coded = vec![0; geometry::LOSSLESS_NV12_MAX_STRIP_BYTES];
    let mut enc_scratch = lossless::Nv12Scratch::default();
    let mut dec_scratch = lossless::Nv12Scratch::default();
    let mut coded_len = 0;
    let mut encode = measure(|| {
        coded_len = lossless::encode_lossless_nv12(
            strip_id,
            black_box(y),
            black_box(uv),
            &mut coded,
            &mut enc_scratch,
        )
        .expect("encode lossless NV12 strip");
    });
    let mut decode = measure(|| {
        lossless::decode_lossless_nv12(
            strip_id,
            black_box(&coded[..coded_len]),
            oy,
            ouv,
            &mut dec_scratch,
        )
        .expect("decode lossless NV12 strip");
        black_box(&*oy);
    });
    assert_eq!(input, output);
    report_codec(
        "nv12",
        geom.height,
        input.len(),
        coded.len(),
        &mut encode,
        &mut decode,
    )
}

fn report_codec(
    layout: &str,
    rows: u16,
    decoded_bytes: usize,
    coded_capacity: usize,
    encode: &mut [u64],
    decode: &mut [u64],
) -> bool {
    let buffer_bytes = decoded_bytes * 2 + coded_capacity;
    report(
        &format!("lossless {layout} {rows} rows warmed encode"),
        encode,
        decoded_bytes,
        buffer_bytes,
    ) & report(
        &format!("lossless {layout} {rows} rows warmed decode"),
        decode,
        decoded_bytes,
        buffer_bytes,
    )
}

fn p2() -> bool {
    let mut payload = vec![0; 70 * 1390 + 1];
    fill_samples(&mut payload);
    let tx_cfg = sender::Config {
        session_id: 42,
        profile: CodecProfile::Lossless as u8,
        flags: flags::AUTH | flags::ENCRYPTED,
        ..sender::Config::default()
    };
    let mut rx = receiver::Receiver::new(&receiver::Config {
        session_id: tx_cfg.session_id,
        profile: tx_cfg.profile,
        max_strip_size: u32::try_from(payload.len()).unwrap(),
        require_auth: true,
        enable_burst_fec: true,
        ..receiver::Config::default()
    })
    .unwrap();
    let mut keys = MediaContext::new(
        &[5; 32],
        &[7; 32],
        tx_cfg.session_id,
        AeadAlg::Aes128Gcm,
        0,
        0,
    )
    .expect("synthetic benchmark media context");
    let strip = sender::Strip {
        strip_id: 0,
        data: &payload,
        is_idr: true,
        est_decode_us: 0,
    };
    let fec = sender::FecMode::BurstXor {
        group_size: BurstGroupSize::G8,
        interleaved: true,
    };
    let mtu = usize::from(tx_cfg.mtu_width);
    let fragments = payload.len().div_ceil(mtu);
    let packet_count = fragments + fragments.div_ceil(8);
    let mut packets = vec![Vec::with_capacity(mtu + 40); packet_count];
    let mut parity = Vec::new();
    let mut encode = [0; SAMPLES];
    let mut decode = [0; SAMPLES];
    let mut received = Vec::with_capacity(payload.len());
    for i in 0..WARMUP + SAMPLES {
        let frame = u32::try_from(i).unwrap();
        let pts = frame * 1500;
        let mut index = 0;
        let start = Instant::now();
        sender::send_strip_with_scratch(
            &tx_cfg,
            Some(&mut keys),
            frame,
            pts,
            &strip,
            true,
            fec,
            &mut parity,
            &mut |packet| {
                let stored = &mut packets[index];
                stored.clear();
                stored.extend_from_slice(packet);
                index += 1;
                Ok(())
            },
        )
        .expect("packetize P2.1");
        let encode_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        assert_eq!(index, packet_count);
        packets.swap(0, 1);
        let mut completed = None;
        let start = Instant::now();
        for (index, packet) in packets.iter().enumerate() {
            if index + 1 == fragments {
                continue;
            }
            let result = rx.ingest(
                black_box(packet),
                Some(&keys),
                u64::from(frame) * 16_666_667,
                Some(&mut |event| {
                    received.clear();
                    received.extend_from_slice(event.data);
                    completed = Some((event.frame_id, event.pts_90khz, event.repaired));
                }),
            );
            if !matches!(
                result,
                Err(prism::types::Error::Status(prism::types::Status::P2Dup))
            ) {
                result.expect("reassemble P2.1");
            }
        }
        let decode_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        assert_eq!(completed, Some((frame, pts, true)));
        assert_eq!(received, payload);
        if i >= WARMUP {
            encode[i - WARMUP] = encode_ns;
            decode[i - WARMUP] = decode_ns;
        }
    }
    let buffer_bytes = 2 * payload.len() + packet_count * (mtu + 40) + parity.capacity();
    report(
        "P2.1 authenticated packetize",
        &mut encode,
        payload.len(),
        buffer_bytes,
    ) & report(
        "P2.1 authenticated reassembly with one repair",
        &mut decode,
        payload.len(),
        buffer_bytes,
    )
}

pub(super) fn run() -> bool {
    lossless_planar(0) & lossless_planar(1) & lossless_nv12(0) & lossless_nv12(2) & p2()
}
