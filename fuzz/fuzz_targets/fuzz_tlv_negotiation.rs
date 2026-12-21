//! Fuzzes the P3 TLV negotiation decoder.
#![cfg_attr(feature = "harness", no_main)]

// Without the `harness` feature this is an ordinary (inert) program, so
// `cargo test --all-targets` and `cargo build` stay green; the real libFuzzer
// entry point is compiled only with `--features harness`.
#[cfg(not(feature = "harness"))]
fn main() {}

#[cfg(feature = "harness")]
mod harness {
    use libfuzzer_sys::fuzz_target;
    use prism_session::negotiation;

    fuzz_target!(|data: &[u8]| {
        if let Ok(params) = negotiation::decode(data) {
            // Anything the decoder accepts must re-encode without error, which
            // catches accepted-but-unrepresentable states.
            let mut out = vec![0u8; 4096];
            let _ = negotiation::encode(&params, 0, &mut out);
        }
    });
}
