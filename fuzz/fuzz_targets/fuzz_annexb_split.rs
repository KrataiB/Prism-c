//! Fuzzes the Annex B splitter and its conversion to length-prefixed form.
#![cfg_attr(feature = "harness", no_main)]

// Without the `harness` feature this is an ordinary (inert) program, so
// `cargo test --all-targets` and `cargo build` stay green; the real libFuzzer
// entry point is compiled only with `--features harness`.
#[cfg(not(feature = "harness"))]
fn main() {}

#[cfg(feature = "harness")]
mod harness {
    use libfuzzer_sys::fuzz_target;
    use prism_hw::annexb::{annexb_to_length_prefixed, split_annexb};

    fuzz_target!(|data: &[u8]| {
        let nals = split_annexb(data);
        // Every NAL is a sub-slice of the input, and together they cover at most it.
        let total: usize = nals.iter().map(|n| n.len()).sum();
        assert!(total <= data.len());
        for nal in &nals {
            assert_ne!(nal.len(), 0);
        }

        for is_hevc in [false, true] {
            let (param_sets, avcc, _is_idr) = annexb_to_length_prefixed(data, is_hevc);
            assert!(avcc.len() <= data.len() + nals.len() * 4);
            drop(param_sets);
        }
    });
}
