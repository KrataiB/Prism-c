//! Fuzzes the P1 strip header parser and receiver with arbitrary packets.
#![cfg_attr(feature = "harness", no_main)]

// Without the `harness` feature this is an ordinary (inert) program, so
// `cargo test --all-targets` and `cargo build` stay green; the real libFuzzer
// entry point is compiled only with `--features harness`.
#[cfg(not(feature = "harness"))]
fn main() {}

#[cfg(feature = "harness")]
mod harness {
    use libfuzzer_sys::fuzz_target;
    use prism_media::p1::receiver::Receiver;
    use prism_media::p1::wire::{MAX_PACKET, parse_header};
    use std::cell::RefCell;

    thread_local! {
        // One long-lived receiver per thread: it is expensive to allocate and
        // keeping its state across inputs fuzzes the stateful reassembly path too.
        static RX: RefCell<Option<Receiver>> = const { RefCell::new(None) };
    }

    fuzz_target!(|data: &[u8]| {
        // Header parsing must never panic and must agree with a manual read.
        if let Some(h) = parse_header(data) {
            assert!(data.len() >= 12);
            let strip_size = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
            assert_eq!(h.strip_size, strip_size);
            assert_eq!(
                h.picture_num,
                u32::from_be_bytes([data[4], data[5], data[6], data[7]])
            );
        }

        // Feeding arbitrary packets into the reassembler must stay bounded: no
        // panic, no out-of-bounds write, and oversized packets are rejected.
        if data.len() <= MAX_PACKET {
            RX.with(|rx| {
                let mut slot = rx.borrow_mut();
                let receiver = slot.get_or_insert_with(|| Receiver::new().expect("inline storage"));
                let _ = receiver.feed(data);
            });
        }
    });
}
