//! P1 strip layer: wire format and receiver reassembly (specification 5).

pub mod receiver;
pub mod wire;

pub use receiver::{Receiver, Reserve, ReserveFn, ResultCode, StripOut};
pub use wire::{
    HEADER_SIZE, Header, MAX_PACKET, MAX_PAYLOAD, MAX_STRIP_SIZE, MAX_STRIPS, encode_original,
    encode_parity, frag_count, parse_header, payload_len, write_header,
};
