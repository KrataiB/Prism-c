//! Fuzzes the L1/L2/L3/T3/T4 lossless strip decoder with arbitrary bytes into
//! fixed, valid output geometry.
#![cfg_attr(feature = "harness", no_main)]

// Without the `harness` feature this is an ordinary (inert) program, so
// `cargo test --all-targets` and `cargo build` stay green; the real libFuzzer
// entry point is compiled only with `--features harness`.
#[cfg(not(feature = "harness"))]
fn main() {}

#[cfg(feature = "harness")]
mod harness {
    use libfuzzer_sys::fuzz_target;
    use prism_core::protocol::GeometryId;
    use prism_media::codec::geometry::{LosslessCodec, STRIPS_1080P, strip_geom};
    use prism_media::codec::lossless::{self, StripMut};

    fuzz_target!(|data: &[u8]| {
        let Some((&codec_byte, strip_id, input)) = data
            .split_first_chunk::<2>()
            .map(|(a, rest)| (&a[0], a[1] % STRIPS_1080P, rest))
        else {
            return;
        };
        let Some(codec) = LosslessCodec::from_u8(codec_byte % 5) else {
            return;
        };
        let Ok(geom) = strip_geom(GeometryId::Standard, strip_id) else {
            return;
        };
        let width = 1920usize;
        let height = usize::from(geom.height);
        let mut y = vec![0u8; width * height];
        let mut u = vec![0u8; width / 2 * height];
        let mut v = vec![0u8; width / 2 * height];
        let out = StripMut {
            width: 1920,
            height: geom.height,
            y: &mut y,
            u: &mut u,
            v: &mut v,
            y_stride: width,
            u_stride: width / 2,
            v_stride: width / 2,
        };
        // Any Result is fine for garbage; the contract is no panic and no
        // out-of-bounds access, which the borrow checker and the allocator enforce.
        let _ = lossless::decode(codec, strip_id, input, out);
    });
}
