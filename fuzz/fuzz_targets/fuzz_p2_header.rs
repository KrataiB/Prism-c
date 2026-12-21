//! Fuzzes the P2.1 media-plane header/feedback/control parsers.
#![cfg_attr(feature = "harness", no_main)]

// Without the `harness` feature this is an ordinary (inert) program, so
// `cargo test --all-targets` and `cargo build` stay green; the real libFuzzer
// entry point is compiled only with `--features harness`.
#[cfg(not(feature = "harness"))]
fn main() {}

#[cfg(feature = "harness")]
mod harness {
    use libfuzzer_sys::fuzz_target;
    use prism_media::media::wire::{decode_control, decode_feedback, header_decode};

    fuzz_target!(|data: &[u8]| {
        if let Ok(h) = header_decode(data) {
            // A successfully parsed header must fit in the input.
            assert!(data.len() >= 24, "header shorter than 24 bytes");
            let _ = h;
        }

        let _ = decode_feedback(data, None, 0, false);

        let mut body = [0u8; 1200];
        if let Ok(c) = decode_control(data, None, 0, 0, false, &mut body) {
            assert!(c.body.len() <= body.len());
        }
    });
}
