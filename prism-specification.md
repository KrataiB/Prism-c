# Prism Protocol Specification

**Low-Latency Video Transport over LAN / Wireless LAN**

Version 1.0-draft · Draft Technical Specification · 2026-12-19

Status: This document specifies the Prism wire protocol. It is a draft technical specification and does not guarantee production performance.

## Abstract

Prism is a layered datagram protocol for transporting low-latency 1080p60 video over LAN and wireless LAN. The native lossless T4 profile supports 8-bit planar 4:2:2 and opt-in 8-bit 4:2:0 NV12. A picture is split into nine independently coded strips (P1). The media plane (P2.1) repairs packet loss strip-locally with XOR parity, protects every datagram with AEAD, and bounds replay with a sliding window and rotating key epochs. The session plane (P3) authenticates peers with a Noise IK handshake, negotiates session parameters and derives the media keys. This document specifies the wire formats, procedures, error handling, security properties and parameter registries of P1, P2.1 and P3. Measurements, models and design rationale are given in informative annexes.

## 1. Introduction

### 1.1 Problem statement

Professional video production needs to move uncompressed-quality 4:2:2 video between devices with low latency and bounded loss behavior. 1920×1080 at 60 Hz in 8-bit 4:2:2 carries 2,073,600 active pixels at 16 bits each, an uncompressed rate of 1,990.656 Mb/s. That exceeds what a 1 GbE link can carry, and wireless links lose and reorder packets. A transport therefore has to compress, repair loss without a round trip where possible, and keep the end-to-end delay below one frame interval of 16.67 ms for as much of the picture as possible.

### 1.2 Scope

This document specifies:

- P1: the strip wire format, strip-local XOR repair and receiver reassembly rules;
- codec profiles and strip geometry for 1080p 4:2:2 and T4 4:2:0;
- P2.1: the media plane, including framing, headers, feedback, audio, path MTU handling, AEAD, anti-replay and key epochs, receiver state and sender architecture;
- P3: the session plane, including identity and pairing, the Noise IK handshake, framing, cookie exchange, parameter negotiation, key derivation, the control plane and session lifecycle;
- sender and receiver procedures, error handling, conformance classes, security considerations and parameter registries.

### 1.3 Non-goals

- This document does not specify a discovery protocol or a user interface.
- It does not specify codec conformance; it references ITU-T H.264 for AVC and defines native lossless strip codecs only as experimental formats.
- It does not specify 4K or 8K operation. The profile mechanism is extensible, but no 4K/8K strip table is defined here.
- It does not guarantee any latency, throughput or quality figure. Those are reported in the informative annexes with their measurement basis.

### 1.4 Relationship to prior work

NDI High Bandwidth (SpeedHQ2, 8-bit 4:2:2, all-intra) is the published reference for this class of traffic, with a published maximum of 132.14 Mb/s at 1080p60. QUIC (RFC 9000) informs the datagram-size and slow-start reasoning in Annex B. RTP payload formats (RFC 6184 for H.264, RFC 9134 for JPEG XS) and FlexFEC (RFC 8627) are prior art for packetization and header recovery. The P3 handshake uses the Noise Protocol Framework, revision 34.

### 1.5 Document organization

Sections 2–4 are common material. Sections 5–8 specify P1, codec profiles, P2.1 and P3. Sections 9–13 specify procedures, error handling, conformance, security and registries. Section 14 lists references. Annexes A–J are informative.

### 1.6 Conformance notation

The key words MUST, MUST NOT, REQUIRED, SHALL, SHALL NOT, SHOULD, SHOULD NOT, RECOMMENDED, NOT RECOMMENDED, MAY, and OPTIONAL in this document are to be interpreted as described in BCP 14 [RFC2119] [RFC8174] when, and only when, they appear in all capitals, as shown here.

All text is normative except the Abstract, this Introduction, sections marked "Informative", paragraphs beginning "Note:", and annexes marked "(Informative)".

## 2. Normative References

The following documents are required to implement or interpret this specification.

- [RFC2119] Bradner, S., "Key words for use in RFCs to Indicate Requirement Levels", BCP 14, March 1997.
- [RFC8174] Leiba, B., "Ambiguity of Uppercase vs Lowercase in RFC 2119 Key Words", BCP 14, May 2017.
- [NOISE] Perrin, T., "The Noise Protocol Framework", revision 34.
- [RFC5869] Eronen, P. and Kulkarni, A., "HKDF: HMAC-based Extract-and-Expand Key Derivation Function", May 2010.
- [RFC8439] Nir, Y. and Langley, A., "ChaCha20 and Poly1305 for IETF Protocols", June 2018.
- [NIST-SP-800-38D] Dworkin, M., "Recommendation for Block Cipher Modes of Operation: Galois/Counter Mode (GCM) and GMAC", November 2007.
- [RFC8899] Fairhurst, G., et al., "Packetization Layer Path MTU Discovery for Datagram Transports", September 2020.
- [H.264] ITU-T Recommendation H.264, "Advanced video coding for generic audiovisual services".
- [BT.709] ITU-R Recommendation BT.709, "Parameter values for the HDTV standards for production and international programme exchange".

## 3. Terms, Definitions and Abbreviations

### 3.1 Terms

**Picture** (also *frame*): one coded image at one frame_id. The words are synonyms; this document uses *picture* for the image and *frame_id* for its number.

**Strip** (also *band*): one of the independently coded horizontal slices of a picture, identified by strip_id. *Band* is used in the context of a full-width horizontal region; *strip* is the unit P1 and P2.1 address.

**Original**: a DATA datagram carrying a fragment of a strip.

**Fragment**: the payload part of an original; fragment index frag_idx ranges over 0..N−1.

**Parity** (also *check*): a PARITY datagram carrying the XOR of all fragments of one strip at the same fragment index with implicit zero padding.

**Repair index N**: the number of originals of a strip; the parity datagram has frag_idx = N.

**strip_size S**: the exact coded length of a strip in bytes.

**mtu_width W**: the maximum payload bytes per datagram, negotiated.

**Session**: the association established by a P3 handshake, identified by session_id.

**Key epoch**: a generation of media keys, 4 bits on the wire, 0..15, wrapping modulo 16.

**Window slot**: one of the 4 frame slots of the receiver ring, indexed frame_id mod 4.

**Expired**: a frame whose display deadline has passed and which the receiver will no longer accept.

**Stale**: a strip whose reference chain is broken and which needs an IDR before it can decode cleanly.

**Completed**: a strip for which all N originals, or N−1 originals plus parity, have arrived.

**Repaired**: a strip reconstructed from XOR parity rather than received entirely as originals.

**IDR**: an intra-coded strip that resets its prediction history.

**Initiator / responder**: the two roles of a P3 handshake. **Sender / receiver**: the two directions of media.

**Pairing**: the out-of-band provisioning of two static public keys and a role, confirmed by a six-digit code.

**PSK**: an optional pre-shared key that upgrades the handshake to IKpsk2.

**Prologue**: the byte string mixed into the handshake hash before the first message (8.4).

**Handshake hash h**: the Noise handshake hash after the final message; it seeds the media key derivation (8.8).

### 3.2 Symbols

| Symbol | Meaning |
| :--- | :--- |
| `W`, `H`, `f` | picture width, height and frame rate |
| `S` | strip_size, coded bytes of a strip |
| `W` | mtu_width, payload bytes per datagram |
| `N`, `P` | originals, parity packets per strip |
| `B` | coded payload bytes of a picture |
| `L` | IPv4 bill of a picture in bytes (Annex B) |
| `q_i`, `e_tb`, `d_tb` | strip decode time; encode-ready time; decode time (Annex B) |
| `h`, `c1`, `c2` | handshake hash; the two Split cipher keys |
| `prk` | the media key schedule's stored HKDF pseudo-random key |

### 3.3 Abbreviations

AEAD, AVC, HEVC, BCP, DH, DPLPMTUD, EWMA, HKDF, HMAC, IDR, IP, LAN, LPT, MAC, MTU, NDI, PTS, PSK, QP, RTT, SPS, PPS, TLV, UDP, WLAN, XOR.

### 3.4 Conventions

- **Byte order.** All multi-byte integer wire fields are unsigned big-endian (network byte order) unless a field says otherwise. Bit fields within a byte are numbered with bit 0 as the most significant bit of the first byte.
- **Ranges.** `x..y` means x through y inclusive. Hex values are written `0xNN`; lengths are decimal.
- **Units.** Latency in ms or µs, sizes in bytes, rates in Mb/s (10⁶ bit/s), presentation times in 90 kHz ticks. Every quantity carries its unit.
- **Modular arithmetic.** frame_id is a 32-bit counter that wraps modulo 2³². Counters are compared with the signed 32-bit difference `frame_diff(a, b) = (int32_t)(a − b)`: a is newer than b when the difference is positive.
- **Reserved fields.** A sender MUST set reserved fields to zero; a receiver MUST ignore them.
- **Unknown types.** A receiver MUST skip an unknown message or parameter type by its declared length and MUST NOT treat it as an error, unless a clause says otherwise.
- **Structure notation.** In layout diagrams, `x (A)` is a fixed value, `x (i)` a variable integer, `x (L)` a constant, `[x (L)]` an optional field, and `x (L) ..` repetition.

## 4. Architecture Overview

### 4.1 Layered model

```
+---------------------------------------------------------------+
|  P3  identity · pairing · Noise IK handshake · key hierarchy  |
|      control plane (keepalive, rekey, MTU probe, close)       |
+---------------------------------------------------------------+
|  P2.1  media plane: strips, XOR repair, AEAD, feedback, window |
+---------------------------------------------------------------+
|  P1    nine-strip codec + wire format                          |
+---------------------------------------------------------------+
```

P1 defines how a picture is split and how a strip's packets are formed and repaired locally. P2.1 wraps strips in a session with AEAD, feedback and a replay window. P3 establishes the session, the keys and the negotiated parameters.

### 4.2 Roles and deployment envelope

The protocol operates between a **sender** (video source) and a **receiver** (video sink) over a single UDP path on a LAN or WLAN. P3 assigns the roles initiator and responder independently of the media direction. Pairing is assumed to have happened out of band (8.2). The default UDP port is 5290.

### 4.3 Protocol flow

Note: a typical flow is: pairing (out of band) → P3 HELLO exchange → key derivation → HELLO_CONFIRM → media and feedback under P2.1 with periodic epoch rotation → rekey or close.

### 4.4 Profiles and levels summary

A session negotiates exactly one codec_profile (6.1). Media is addressed by strip_id up to the negotiated strip count. The reference geometry is nine strips at 1080p. Profiles are the only negotiation axis for codec and geometry; there are no separate "levels".

## 5. P1 Strip Wire Format

### 5.1 P1 packet layout

One P1 packet occupies one UDP datagram.

| Offset | Size | Field |
| ---: | ---: | :--- |
| 0 | 2 | Magic `P1` = 0x50 0x31 |
| 2 | 1 | Strip ID (0..8 in raster order) |
| 3 | 1 | Fragment index (0..N−1; N is the repair index) |
| 4 | 4 | Picture number (starts at zero) |
| 8 | 4 | Coded strip length S (1..354,450) |
| 12 | .. | Original fragment or XOR check |

### 5.2 Field semantics

- **Strip ID** identifies the strip within the picture, top to bottom.
- **Fragment index.** For originals it is 0..N−1. The parity datagram carries index N.
- **Picture number** is the P1 picture counter. (P2.1 replaces it with frame_id; see 7.2 for wrap semantics.)
- **Coded strip length S** is identical in every datagram of the strip, originals and parity alike.
- The maximum UDP payload is 1,402 bytes: a 12-byte P1 header plus 1,390 payload bytes. The 8-bit fragment index limits a strip to 255 × 1,390 = 354,450 coded bytes.

### 5.3 Strip-local XOR recovery

A sender MUST fragment a strip of length S into `N = ceil(S / 1390)` originals; fragment i starts at byte `1390*i` and carries `min(1390, S − 1390*i)` bytes. The sender MUST compute the XOR parity over the fragments aligned at 1,390 bytes with implicit zero padding and MUST send only `min(S, 1390)` parity bytes. A single-fragment strip MUST get an exact second copy under a different fragment index.

A receiver can recover a strip only if at most one datagram is missing: two missing originals of the same strip are not recoverable by this scheme. If all originals arrive, no XOR is needed.

### 5.4 Receiver rules

- The receiver MUST reset per-picture state before each picture.
- The receiver MUST validate magic, bounds, declared lengths and strip-size consistency before writing any data.
- The receiver MUST accept fragments in any order and MUST ignore duplicate fragment indices.
- The receiver MUST return a strip to the application exactly once, MUST report "wait" when more input is needed or a packet repeats, and MUST report "bad" for invalid framing.
- The receiver MUST NOT use an incomplete strip as a reference picture.
- A test harness that drains all parity datagrams MUST treat a missing check as a timeout, not as a parser requirement: the parser needs only N datagrams.

### 5.5 Direct reassembly

A receiver MAY support direct reassembly, in which the caller supplies the destination storage instead of the receiver's inline buffer. In that mode:

- The receiver MUST invoke a caller-supplied reserve callback on the first validated fragment of a strip, which may be the parity datagram, and MUST pass the strip band and the maximum needed size.
- The callback MUST return a writable span of at least the requested size per active strip, or null. On null the receiver MUST report "bad" without consuming the fragment.
- The span MUST remain valid until the strip completes or the receiver resets, and the caller MUST release it, including when the strip is abandoned.
- The storage policy MUST NOT change in the middle of a strip.

A caller integrating with a decoder may hand each completed strip to a decoder packet whose buffer is owned independently; after publication, late duplicates MUST NOT write into it.

### 5.6 P1 security scope

P1 provides no authentication, encryption, pacing, congestion control, audio, cross-picture jitter buffer or discovery, and it cannot detect forged or corrupted content. A deployment using P1 alone MUST confine it to a trusted link such as loopback. Secure operation requires P2.1 and P3.

## 6. Codec Profiles and Strip Geometry

### 6.1 Profile registry

A session negotiates one active codec_profile, a 4-bit field in every P2.1 header. A receiver MUST reject a datagram whose profile does not match the negotiated profile.

| ID | Profile | Pixel format | Properties |
| :--- | :--- | :--- | :--- |
| 0x0 | RAW | negotiated | Raw/test; intra only |
| 0x1 | AVC_422 | 8-bit 4:2:2 | Nine independent AVC contexts; 0 B-frames; staggered IDR with K = 8 plus targeted IDR; default lossy profile |
| 0x2 | HEVC_422 | 10-bit 4:2:2 (`p210le`) | Independent slices/strips, or one full frame if the hardware API buffers whole frames; 0 B-frames |
| 0x3 | T4 | 8-bit `yuv422p` or `nv12` | All-intra vertical runs over T3 |
| 0x4 | L3 | lossless | All-intra radix-10 packing |
| 0x5 | L2 | lossless | All-intra split-block packing |

A sender MUST include SPS and PPS inline in every AVC IDR strip so that any strip can recover independently. Profile-specific strip row tables are in 6.2.

### 6.2 1080p strip row boundaries

Nine strips at 1920×1080, as row boundaries (ten values, first 0, last 1080):

- Standard (`0`), including T4 NV12: 0, 16, 144, 288, 416, 544, 688, 816, 944, 1080.
- T3/T4 (`1`), including T4 planar 4:2:2: 0, 16, 165, 313, 462, 610, 759, 907, 1056, 1080.

The T3/T4 table keeps the first 16 rows and a 24-row tail, redistributing the middle rows. The table gives luma row boundaries. In planar 4:2:2, U and V have full vertical resolution and MUST use the same boundaries as Y. In NV12, each Standard-geometry strip with luma rows `[start, end)` MUST use `[start / 2, end / 2)` for the interleaved chroma plane.

### 6.3 Chroma and line alignment

A 1080p picture has 1920 luma columns and 960 chroma columns per component. NV12 strip boundaries MUST fall on even luma rows. Its UV plane has 540 rows of 960 ordered U,V pairs and follows the Y plane in a tightly packed buffer. Profiles that carry 10-bit data (`p210le`) MUST be negotiated explicitly. A receiver configured for 8-bit planar 4:2:2 MUST reject a `p210le` negotiation.

### 6.4 Staggered periodic refresh

For frame index t (starting at 0), strip b in 0..8, refresh period K (default 8), a sender MUST code strip b as IDR when any of the following holds:

1. t = 0;
2. `t mod K = b mod K`;
3. bit b is set in the latest authenticated FEEDBACK stale_idr_mask.

With K = 8 at 60 Hz, every strip is refreshed within at most eight picture intervals, 133.3 ms.

### 6.5 Codec implementation notes

Informative. AVC uses nine independent contexts. HEVC uses independent slices or one full frame depending on the hardware API. Native lossless codecs are all-intra and decode per strip. AVC remains the default for the lossy path; T4 remains an experimental, opt-in codec. Decoder hardware paths and their costs are reported in Annex C.

### 6.6 Lossless strip codecs (L1/L2/L3/T3/T4)

The native lossless codecs are experimental. Each strip is coded independently and starts with a three-byte magic and the strip ID, so a decoder rejects a strip from a different geometry or codec.

**L1.** Each row is a sequence of 64-sample blocks left to right; a block predicts from the previous row at the same column within the same strip and plane, using zero on the first row, and reconstructs modulo 256. Each block has a one-byte tag and the first applicable mode applies:

| Tag | Body bytes | Meaning |
| ---: | ---: | :--- |
| 0 | 0 | Copy the predictor block |
| 1 | 1 | Repeat one stored sample 64 times |
| 2 | 16 | Differences −2..1 biased by 2; byte i carries samples i, i+16, i+32, i+48 |
| 4 | 32 | Differences −8..7 biased by 8; byte i carries samples i and i+32 as nibbles |
| 8 | 64 | Literal samples |

A decoder MUST reject a wrong magic, wrong strip ID, unknown tag, truncation or trailing data, and MUST discard a partially written strip on failure. L1 carries no checksum or authentication.

**L2.** The header is `L2` plus a one-byte band ID. L1's first four modes take precedence. A block that would otherwise be literal MAY instead use:

- tag 5 with the minimum and two 4-bit offsets per byte when the sample range is at most 15 (low nibble first; byte i combines offsets i and i + half the block length; 34 bytes for 64 samples);
- outer tag 16 followed by four 16-sample groups, each independently using tags 0, 1, 2, 4, 5 or 8 with the same predictor and packing scaled to 16 samples (group costs including tags are 1, 2, 5, 9, 10 and 17 bytes; tag 2 uses four groups of four offsets), emitted only when the groups together cost less than 64 bytes; nested splits are invalid;
- otherwise the 65-byte literal.

The maximum strip allocation is 561,603 bytes.

**L3.** The header is `L3` plus the strip ID. The order of attempts is: L2 copy, constant and two-bit modes; radix-10 when the sample range is at most 9; otherwise the L2 four-bit, base, split and literal choices. Split is tag 6 with four non-nested 16-sample groups. Tags 9..255 encode `base + 9` where `base = min(minimum, 246)`. A radix block occupies 28 bytes for 64 samples or 8 bytes for 16 samples, including its tag.

Radix-10 encoding of N samples with base: let m = N/8. Lane i stores `sum((sample[i + k*m] − base) * 10^k)` for k = 0..7, with the first sample as the least significant digit. The encoder writes the low byte of each lane in order, then the next byte of each lane, then the third, and packs each remaining 3-bit field at bit offset 3*i in a little-endian trailer (three bytes for eight lanes, one byte for two). A decoder MUST reject nonzero spare bits and lane values of 100,000,000 or more, and MUST discard partial output on failure.

**T3.** T3 uses the L3 block format with the short final strip geometry of 6.2. Its header is `T3` plus the strip ID, so T3 and L3 reject each other's streams even for strip zero. The maximum encoded strip bound is 581,103 bytes.

**T4.** T4 keeps the T3 block syntax and adds vertical decimal runs. A top-level tag 3 followed by a one-byte count k encodes 2..30 consecutive decimal blocks within one row (at most 15 in chroma). Each block reuses the decimal tag from its own column on the preceding row and carries only its 27-byte digit payload. Columns may have different bases. A run costs 2 + 27k bytes instead of 28k, so two matches break even. No run crosses a row, plane or strip. A split or other nondecimal block clears column eligibility. A decoder MUST reject references without a prior decimal tag, invalid counts, truncated data, invalid lanes and trailing bytes.

Both T4 layouts start each strip with `T4` followed by the strip ID, then code Y, U and V in that order. Use the negotiated tuple to determine each plane's height. For NV12 the encoder MUST separate the U,V pairs without changing sample values, and the decoder MUST interleave the reconstructed chroma as U,V pairs. A Standard strip of height $h$ contains $30h + 2 \times 15 \times (h/2)$ blocks. At 65 bytes per literal and three header bytes, the tallest strip (144 luma rows) requires at most 421,203 bytes. The planar T3/T4 table has a worst-case bound of 581,103 bytes. Both T4 formats use the P2.1 PTS, fragmentation, FEC and feedback rules.

## 7. P2.1 Media Plane

### 7.1 Common framing prefix

Every P2.1 datagram begins with a 4-byte common header.

```
0                   1                   2                   3
0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-------------------------------+-------+-------+-------+-------+
|          magic 'P2'           |msg_type| flags |codec_p|key_epo|
+-------------------------------+-------+-------+-------+-------+
```

The figure is a summary; the field table below is authoritative.

| Bytes | Field | Meaning |
| ---: | :--- | :--- |
| 0–1 | magic | `P2` = 0x50 0x32 |
| 2 (high nibble) | msg_type | 0x1 DATA, 0x2 PARITY, 0x3 BURST_PARITY (reserved), 0x4 FEEDBACK, 0x5 HELLO, 0x6 CONTROL, 0x7 FEEDBACK_EXT, 0x8 AUDIO |
| 2 (low nibble) | flags | bit 0 IDR, bit 1 AUTH, bit 2 ENCRYPTED, bit 3 LAST_STRIP |
| 3 (high nibble) | codec_profile | see 6.1 |
| 3 (low nibble) | key_epoch | 0..15, wraps modulo 16 |

AUTH means a 16-byte AEAD tag is appended. ENCRYPTED requires AUTH = 1. A receiver MUST reject ENCRYPTED without AUTH.

### 7.2 Data and parity header

DATA and PARITY datagrams use a 24-byte header followed by the payload and, if AUTH is set, a 16-byte tag.

```
0                   1                   2                   3
0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-------------------------------+-------+-------+-------+-------+
|          magic 'P2'           |msg_type| flags |codec_p|key_epo|
+---------------------------------------------------------------+
|                          session_id                           |
+---------------------------------------------------------------+
|                           frame_id                            |
+---------------------------------------------------------------+
|                           pts_90khz                           |
+---------+---------------------+-------------------------------+
|strip_id |      frag_idx       |           mtu_width           |
+---------------------------------------------------------------+
|                          strip_size                           |
+---------------------------------------------------------------+
|                     payload (variable) ..                     |
+---------------------------------------------------------------+
|                  AEAD tag (16 bytes, if AUTH) ..              |
+---------------------------------------------------------------+
```

| Bytes | Field | Sender rule | Receiver rule |
| ---: | :--- | :--- | :--- |
| 0–3 | common | as 7.1 | as 7.1 |
| 4–7 | session_id | MUST be the negotiated ID | MUST reject mismatch with P2_ERR_SESSION |
| 8–11 | frame_id | Monotonic 32-bit picture index; wraps modulo 2³² (~2.2 years at 60 Hz) | Compared with frame_diff (3.4) |
| 12–15 | pts_90khz | 90 kHz ticks (1,500 per frame at 60 Hz); MUST be identical across a frame | Informational; MUST NOT drive recovery |
| 16–17 | strip_id | 5 bits, 0..31; packed with frag_idx as BE16 `(strip_id << 11) | frag_idx` | MUST be below the negotiated strip count |
| 16–17 | frag_idx | 11 bits; DATA 0..N−1 with N = ceil(S/W) ≤ 2046; PARITY MUST equal N | Bounds-checked |
| 18–19 | mtu_width | 256..8932; MUST be constant within a strip | MUST match the negotiated value |
| 20–23 | strip_size | Exact coded length, 1 ≤ S ≤ 2046·W; MUST be identical in all datagrams of the strip | MUST be consistent across the strip |
| 24.. | payload | DATA len = min(W, S − frag_idx·W); PARITY len = min(W, S) | Exact datagram length MUST equal 24 + len + (AUTH ? 16 : 0) |

Because session_id, frame_id, pts_90khz, strip_id, mtu_width, strip_size and the IDR flag are replicated in every original and in the parity datagram, losing any single datagram of a strip (fragment 0, a 1-byte trailing fragment, or the sole fragment of a one-packet strip) MUST still leave enough information to recover the exact byte length and payload without out-of-band hints.

### 7.3 Feedback messages

A receiver SHOULD send FEEDBACK once per completed or expired picture, and MUST send it immediately when an unrecoverable strip expiration sets any bit in stale_idr_mask.

| Field | Size | Meaning |
| :--- | ---: | :--- |
| ack_frame | 4 | frame_id the feedback refers to |
| completed_mask | 2 | bit b: strip b completed (base message: bits 0..15) |
| repaired_mask | 2 | bit b: strip b reconstructed from parity |
| stale_idr_mask | 2 | bit b: reference chain broken; a targeted IDR is needed on the next encoded picture |
| loss_permille | 2 | 16-bit EWMA, 0..1000 (10 = 1.0%) |
| rx_jitter_us | 2 | 16-bit, clamped at 65535 |
| fec_hint | 1 | 0 strip-local XOR (default); 1 request burst-interleaved; 2 high redundancy / bitrate backoff |
| reserved | 1 | MUST be 0 |

The base message carries no per-strip decode times. FEEDBACK_EXT has a 36-byte body plus a 16-byte tag and MUST be sent instead of the base message whenever any mask uses a bit above 15. Its nonce uses message type 0x7. A receiver that does not support the extension rejects it by message type. A profile with more than 16 strips requires both peers to support the extension. The sender chooses the smaller message; the base and extended messages are never both required for one picture.

### 7.4 Audio

AUDIO (0x8) reuses the 24-byte header with: frame_id = audio frame sequence; pts_90khz = presentation time on the video clock; strip_id = 0; frag_idx = fragment index; mtu_width = fragment payload size; strip_size = total frame size; codec_profile = audio codec (0 = LPCM16, 1 = Opus). There is no XOR parity.

The nonce uses the message type; `0x8 & 0x7 = 0`, which no other message type uses. At 48 kHz, one sample is 1.875 ticks and a 1024-sample frame is 1920 ticks.

A receiver MUST reassemble fragments, MUST reject duplicates and frames older than the next expected sequence, MUST discard a partial frame when a newer sequence arrives (counting it in lost_frames), and MUST verify AEAD before touching state. Lip sync uses a signed offset (positive means audio ahead): hold if ahead of target, drop if behind, otherwise play. The reference has no jitter buffering or resampling.

### 7.5 Path MTU and overhead budget

The P2.1 header plus AEAD tag is 40 bytes.

| Path | L3/L4 overhead | Total per packet | mtu_width W | Max strip |
| :--- | :--- | :--- | ---: | ---: |
| QUIC 1200 B UDP payload | 48 B (IPv6) | 1248 B | 1160 | 2.37 MB |
| Dual-stack 1500 B (default) | 28 B (IPv4) / 48 B (IPv6) | 68 / 88 B | 1390 | 2.84 MB |
| IPv4 1500 max | 68 B | 1500 B | 1432 | 2.93 MB |
| Mini-jumbo candidate | 68 B (+38 B L1/L2) | 3652 B | 3584 | 7.33 MB |
| 9000 B jumbo | 68 / 88 B | 8968 / 8988 B | 8900 (8932 IPv4) | 18.21 MB |

The overhead figures count IP and UDP headers plus the P2.1 header and tag. A sender MUST set the IPv4 Don't-Fragment bit and MUST NOT emit an IPv6 Fragment header, so that oversized datagrams fail or are dropped instead of being silently fragmented, and SHOULD perform DPLPMTUD [RFC8899] when the path MTU is unknown (8.9 MTU_PROBE).

### 7.6 Cryptographic profile

- A production deployment MUST set AUTH on every datagram. Unauthenticated operation is permitted only for loopback or isolated laboratory testing.
- A deployment on a wireless network SHOULD set ENCRYPTED.
- An implementation MUST support AES-128-GCM [NIST-SP-800-38D] and SHOULD support ChaCha20-Poly1305 [RFC8439]; the suite is chosen in P3 (8.3).
- The 12-byte nonce is constructed as:

| Bytes | Value |
| ---: | :--- |
| 0 | `(dir << 7) | ((msg_type & 0x07) << 4) | (key_epoch & 0x0F)`, dir 0 sender→receiver, 1 receiver→sender |
| 1 | 0 (reserved) |
| 2–3 | BE16(`(strip_id << 11) | frag_idx`) |
| 4–7 | BE32(frame_id or feedback sequence) |
| 8–11 | BE32(session_id) |

- AAD: when ENCRYPTED is set, the AAD is the 24-byte header and the plaintext is the payload. When only AUTH is set, the AAD is the header followed by the payload and the plaintext is empty.

### 7.7 Anti-replay and key epochs

- Every AEAD invocation MUST use a unique (key, nonce) pair, including authentication-only datagrams. A retransmission MAY resend the identical sealed bytes.
- A peer MUST derive fresh directional keys with HKDF and advance key_epoch modulo 16 before frame_id or the feedback sequence wraps or resets, and at least hourly. Derivation MUST distinguish generations even when the epoch label repeats. Rotation MAY follow a wall-clock interval, a packet budget or both (P3 adds a 2³⁰-packet budget in 8.10).
- A receiver MUST accept the current epoch plus, optionally, the previous epoch during a bounded grace window. It MUST reject any other epoch with P2_ERR_AUTH before AEAD. Both peers MUST stop accepting an epoch once its grace window has passed.
- The receiver MUST verify the AEAD tag before advancing highest_frame, expiring frame slots, allocating decode buffers or mutating strip state. A read-only check that sheds replay floods MAY reject frames at or below `highest_frame − 4` before AEAD.

### 7.8 Receiver state machine

The receiver keeps a ring of four frame slots indexed frame_id mod 4.

**Before AEAD** (read-only checks): with `diff = frame_diff(frame_id, x)`, silently discard with P2_OK_OLD when the frame is older than the expired watermark or `diff <= −4` against the highest frame. A discarded datagram MUST NOT reopen an expired frame or revalidate a stale strip.

**After AEAD:** if no frame has been seen, record it as the highest. If the frame is newer, expire every slot older than `frame_id − 3` and update the highest.

**Expiry.** On a display deadline the application indicates the minimum frame still wanted; the expired watermark is monotonic and a lower value is ignored. Expiry MUST:

- clear pending decodes for frames below the watermark and mark them stale;
- clear per-strip high-water marks below it;
- invalidate a strip whose valid frame is older than the watermark minus one (covering an entirely absent predecessor).

For each incomplete strip in an expired active slot, the receiver MUST clear its validity and set its stale bit only if the strip has no newer valid reference. Expiring an older frame MUST NOT invalidate a newer valid reference. The slot retains its metadata for feedback until reuse.

**Recovery.** Per strip the receiver keeps a seen bitmap over 0..N and a count. Duplicates and datagrams for a completed strip are discarded. When count = N: if parity is present, find the unique missing index, seed the output from the parity at that offset, and XOR all other originals into it, truncating the last fragment to `min(W, S − pos)`. If parity is absent, no repair is needed.

**Decode results.** For inter-coded profiles, after dispatch the caller MUST report the decode result synchronously on the receiver thread. The result is accepted only for the matching pending (frame_id, strip_id) not below the watermark. Success commits the strip's valid frame and clears stale; failure leaves the strip invalid and sets stale.

**Dispatch.** For AVC and HEVC: a completion at or behind the strip's high-water mark MUST be discarded. A non-IDR strip MUST NOT be dispatched unless the exact predecessor (frame_id − 1, same strip_id) completed, has no pending decode and decoded successfully; otherwise the receiver reports stale and holds the last clean pixels. A valid completed strip MUST be dispatched immediately, not after all strips.

**Batching.** A production receiver SHOULD use batched socket reads, a receive buffer of at least 4 MB and pre-allocated ring buffers.

### 7.9 Sender architecture

A sender SHOULD encode strip 0 first and immediately packetize and transmit all its originals plus its parity inline, encode strips 1–8 in parallel (AVC) or serially (T4), and transmit completed strips 1–8 from a dedicated sender worker in the order of 9.2, each strip followed immediately by its parity. Pacing (9.3) applies to the whole stream.

## 8. P3 Session Plane

### 8.1 Trust model

Each peer has a long-term X25519 static keypair. The initiator knows the responder's static public key; the responder learns the initiator's static key during the handshake and MUST verify it against its provisioned peer key. The adversary is an active network attacker able to read, drop, reorder, forge and replay datagrams and to open many handshakes (denial of service). The protocol must provide mutual authentication of the paired statics, fresh session keys, no media key exposure and no amplification.

### 8.2 Identity, pairing and provisioning

- A peer MUST generate its keypair on first boot and MUST store the private key in non-exportable or protected storage where the platform allows. A private key MUST NOT be transmitted in any P3 message.
- The 32-byte public key is the device identity. Its fingerprint is the first 8 bytes of SHA-256(public_key), displayed as 16 lowercase hex digits in groups.
- A peer MUST refuse a session with a static key it was not provisioned with, unless pairing mode is explicitly active.
- The pairing code is `BE32(SHA-256("Prism P3 pairing" || pk_a || pk_b)) mod 1,000,000`, shown as six decimal digits with pk_a and pk_b ordered lexicographically. The user MUST confirm that both devices show the same code before it is stored.
- A pairing record is a UTF-8 text file with the lines `prism-pairing 1`, `peer-name:`, `peer-static: <64 lowercase hex>`, `local-static:`, `role:`, `confirmed: <six digits>` and `psk: <64 hex or absent>`. A record that does not parse, or whose fingerprint does not match the stored key, MUST be rejected.
- In PSK mode both peers MUST run IKpsk2 and MUST include PSK_USED in the negotiated flags. The PSK MUST be at least 32 bytes of uniform randomness; passwords are not acceptable. Rotating the PSK requires re-pairing.
- There is no revocation list. Deleting a pairing record blocks new sessions, but live media keys stay valid until the session closes or its grace window expires. A deployment that needs immediate revocation SHOULD rotate the PSK and require re-pairing.

### 8.3 Cipher suites

| ID | Suite | Requirement |
| ---: | :--- | :--- |
| 0x01 | Noise_IK_25519_AESGCM_SHA256 | MUST |
| 0x02 | Noise_IK_25519_ChaChaPoly_SHA256 | SHOULD (for platforms without AES acceleration) |
| 0x03 | Noise_IKpsk2_25519_AESGCM_SHA256 | MUST when a PSK is provisioned |
| 0x04 | Noise_IKpsk2_25519_ChaChaPoly_SHA256 | MAY |

The suite is Noise revision 34 [NOISE]. The initiator MUST know the responder's static key, and a peer MUST abort if the decrypted initiator static key is not the provisioned peer key.

### 8.4 Handshake messages

Both peers MUST mix the prologue into the hash after `InitializeSymmetric(protocol_name)`:

`prologue = "Prism P3 v1" || 0x00 || u32(pair_binding) || u32(confirm_code)`

where `pair_binding = BE32(SHA-256(pk_initiator || pk_responder))` always, and confirm_code is the pairing code as a 32-bit integer during pairing and 0 otherwise. A mismatch MUST abort with P3_ERR_PROLOGUE after the first decryptable message fails its tag check.

The messages follow Noise IK:

```
-> e, es, s, ss
<- e, ee, se
```

Message 1 (initiator to responder) carries the ephemeral public key, the encrypted static public key of the initiator and the handshake payload. Message 2 (responder to initiator) carries the responder ephemeral and the handshake payload. The pre-message `<- s` is mixed into the hash on both sides. The payloads carry the negotiation TLVs of 8.7.

### 8.5 Framing

Handshake datagrams begin with the 4-byte P2.1 common header with msg_type = HELLO (0x5), codec_profile = 0, key_epoch = 0 and flags = 0; the AUTH flag MUST NOT be set. A 4-byte sub-header follows.

| hs_type | Message | Body |
| ---: | :--- | :--- |
| 0x1 | HELLO_INIT | 16-byte cookie (zero if none) followed by Noise message 1 |
| 0x2 | HELLO_RESP | Noise message 2 |
| 0x3 | HELLO_RETRY | 16-byte cookie only (hs_len = 16) |
| 0x4 | HELLO_CONFIRM | AEAD-empty CONTROL under the new session key |

hs_flags bit 0 is COOKIE_PRESENT; bits 1–7 MUST be zero on send and MUST be ignored on receive. A handshake datagram MUST be at most 512 bytes including IP and UDP headers and MUST NOT be fragmented.

### 8.6 Cookie exchange

A responder SHOULD require a cookie from untrusted networks.

`cookie = Trunc16(HMAC-SHA-256(cookie_secret, src_ip || src_port || e[0:8] || time_bucket))`

where e is the first 32 bytes of the client's Noise message, src_ip is 4 or 16 bytes, src_port is a 16-bit integer, and time_bucket is a 32-bit count of 60-second buckets from a monotonic clock. The cookie secret is 32 random bytes, rotated every 60 seconds, with the previous secret accepted for one more bucket.

The initiator retransmits HELLO_INIT with the cookie and COOKIE_PRESENT set, with the Noise message unchanged. The responder MUST verify the cookie statelessly before any DH; an invalid cookie gets a fresh HELLO_RETRY and counts as one failure. HELLO_RETRY (24 bytes) is smaller than HELLO_INIT (at least 120 bytes), so there is no amplification. Even with cookies, a responder MUST rate-limit handshake processing per source address (for example a token bucket of 10 handshakes per second per address and 1,000 per second in total).

The initiator retransmits the identical bytes after 250 ms, doubling to 500, 1000 and 2000 ms, repeating while the INITIATING state's 8 s budget (8.10) allows. A retransmission MUST NOT advance handshake state.

A responder MAY cache handshake state keyed by (source address, source port, first 32 bytes of the client ephemeral). A duplicate HELLO_INIT MUST receive the cached HELLO_RESP without repeating the DH work; a new ephemeral from the same address replaces the cached state. Cached state MUST be discarded after 10 seconds, and the cache MUST be bounded per source (for example 4 entries) and overall (for example 256).

### 8.7 Negotiation payload

The negotiation payload is a TLV sequence `type (u8) | length (u8) | value`. A receiver MUST skip unknown types, MUST reject duplicate types, MUST reject a payload that does not fit the datagram, and MUST reject a value whose length is wrong. VERSION MUST be the first type.

| Type | Name | Length | Value |
| ---: | :--- | ---: | :--- |
| 0x01 | VERSION | 2 | u16 = 0x0300 |
| 0x02 | ROLE | 1 | 0 source, 1 sink, 2 bidirectional |
| 0x03 | CODEC_PROFILES | 2 | bitmask of P2.1 profile IDs |
| 0x04 | VIDEO_FORMAT | 9 | u16 width, u16 height, u16 fps_num, u16 fps_den, u8 pixfmt (0 yuv422p, 1 p210le, 2 nv12, 3 p010le) |
| 0x05 | STRIPS | 2 | u8 strip_count, u8 geometry_id (0 Standard, 1 T3/T4) |
| 0x06 | MTU_WIDTH | 2 | u16, 256..8932 |
| 0x07 | PACING | 4 | u16 opening Mb/s, u16 steady Mb/s |
| 0x08 | FLAGS | 1 | bit 0 REQUIRE_AUTH, bit 1 ENCRYPT, bit 2 PSK_USED, bit 3 AUDIO |
| 0x09 | CAPABILITIES | 4 | bit 0 feedback-ext, bit 1 audio, bit 2 jumbo, bit 3 cookie-supported, bit 4 burst-fec |
| 0xFF | PADDING | n | zero bytes, ignored |

Negotiation rules: the session uses the intersection of the CODEC_PROFILES bitmasks; if the intersection is empty the responder MUST abort. VIDEO_FORMAT and STRIPS in the response MUST equal the request or the initiator aborts. MTU_WIDTH is the minimum of both offers. PACING is the responder's choice clamped to the initiator's maximum. REQUIRE_AUTH is the logical OR of both offers.

For T4 (`0x3`, profile mask bit 3) with NV12 (`2`), the agreed tuple MUST specify 1920×1080, nine strips and Standard geometry (`0`). The responder MUST exclude T4 from the intersection when an NV12 offer selects a different size or strip geometry. T4 planar 4:2:2 uses `yuv422p` (`0`), nine strips, and T3/T4 geometry (`1`). Fixed-format peers configured for different T4 layouts MUST fail negotiation before media starts.

### 8.8 Key derivation into P2

After the handshake both peers MUST derive:

- `master = HKDF-SHA-256(salt = h, ikm = c1 || c2, info = "P3 media master", L = 32)`
- `media_salt = HKDF-SHA-256(salt = 0^32, ikm = h, info = "P3 media salt", L = 32)`
- `sid = BE32(HKDF-SHA-256(salt = 0^32, ikm = h, info = "P3 session id", L = 4))`, and `session_id = sid == 0 ? 1 : sid`

where h is the final handshake hash and c1, c2 are the two Split cipher keys from the Noise handshake. The peers MUST initialize the media key schedule with master, media_salt, session_id, epoch 0 and the current time, and MUST verify the derivation with the HELLO_CONFIRM message (an AEAD-empty CONTROL at epoch 0).

master, media_salt, c1 and c2 MUST be zeroized after initialization; the schedule retains only its HKDF pseudo-random key. An implementation MAY derive per-direction 16-byte keys as `HKDF-Expand(epoch_key, "P2-dir" || dir, 16)`; if it does, both directions MUST. The per-epoch key is `HKDF-Expand(prk, "P2-epoch" || epoch || session_id, 16)`.

### 8.9 Control plane

CONTROL (0x6) datagrams use the 24-byte header with AUTH set, strip_id = 0, frag_idx = 0, frame_id = the 32-bit control sequence, pts_90khz = 0, mtu_width = W and strip_size = body length. The body is `u8 control_type | u8 control_flags | u16 control_len | body[control_len]`. The nonce uses message type 6 and the control sequence in place of frame_id. A receiver MUST verify a control datagram before any state change.

| Type | Name | Body |
| ---: | :--- | :--- |
| 0x1 | KEEPALIVE | Empty. A sender MUST send it every 1 s when idle; a peer expires a session after 5 s of silence. HELLO_CONFIRM is a KEEPALIVE. |
| 0x2 | MTU_PROBE | u16 probe_width, u16 probe_id, padded with PADDING; used for DPLPMTUD (8.9). A legacy probe carrying only probe_width is answered with probe_id 0. |
| 0x9 | MTU_PROBE_ACK | u16 probe_id, u16 probed_width; echoes the MTU_PROBE it answers (extension, capability MTU_PROBE_ACK). Only a matching ack confirms a width; KEEPALIVE never confirms a probe. |
| 0x3 | EPOCH_ADVANCE | u8 next_epoch; the peer MUST accept it within the grace window. |
| 0x4 | REKEY_REQUEST | u8 reason; the peer SHOULD rehandshake within 1 s. |
| 0x5 | CLOSE | u8 reason; the receiver MUST stop media, zeroize keys and send CLOSE back once. |
| 0x6 | STATS | u32 rx_pictures, u32 lost, u32 repaired; optional, at most once per second. |

A receiver MUST ignore unknown control types after AEAD verification. CLOSE is best-effort; peers MUST also expire sessions by timeout.

### 8.10 Session lifecycle

| State | Entry | Timeout | Exit |
| :--- | :--- | :--- | :--- |
| IDLE | start | — | Begin handshake → INITIATING |
| INITIATING | HELLO_INIT sent | 8 s | HELLO_RESP verified → CONFIRMING; timeout → CLOSING |
| CONFIRMING | responder awaiting HELLO_CONFIRM | 1 s | HELLO_CONFIRM valid (or valid AEAD media/control under the new key) → ESTABLISHED; timeout → CLOSING |
| ESTABLISHED | keys verified | 5 s of silence | Media and control flow; REKEY_REQUEST → REKEYING; CLOSE or fatal error → CLOSING |
| REKEYING | rehandshake started | as INITIATING | Media continues under the old session until the new HELLO_CONFIRM; then ESTABLISHED |
| CLOSING | CLOSE sent/received | — | Zeroize keys → IDLE |

The initiator considers the session established when HELLO_RESP verifies; the responder only on HELLO_CONFIRM (or equivalent). Handshake state MUST be zeroized on completion, timeout or abort.

Epoch rotation follows 7.7 with three triggers: one hour, 2³⁰ packets, or before frame_id wraps, keeping the previous epoch during a bounded grace window. A peer MUST request a full rehandshake (a new session_id) when an epoch would wrap a second time, after 24 hours, or on REKEY_REQUEST. Media datagrams with an epoch outside the accepted set are rejected with P2_ERR_AUTH before AEAD.

### 8.11 Deployment profile

| Item | Recommendation |
| :--- | :--- |
| UDP port | 5290 |
| Pairing | QR code carrying both public keys and role; six-digit confirmation on both devices |
| Key storage | Platform keychain or secure element; file fallback mode 0600 |
| PSK | Fleet configuration; rotate on personnel change |
| Session limits | 24 h or 2³¹ packets, then rehandshake |
| Logging | Session IDs, fingerprints, profile and pacing; never keys |
| Clock | Monotonic clock for epochs and cookies; wall clock only for logs |
| Receiver buffer | At least 4 MB SO_RCVBUF with batched reads |

## 9. Sender and Receiver Procedures

### 9.1 Packet order for early recovery

A sender MUST send the top strip first and then strips in completion order, each strip followed immediately by its parity. A sender MAY send one parity packet immediately after the top strip's originals (early repair). Early repair recovers the top strip sooner but reduces the number of guaranteed consecutive losses the stream survives, because one of the strip-local equations is no longer at the end of the picture. The trade is quantified in Annex G.

### 9.2 Strip scheduling (LPT / decode-aware)

Among ready strips 1–8, a sender SHOULD transmit the strip with the longest prior-picture decode time first (longest-processing-time, LPT), each followed by its parity. LPT is a heuristic; the optimal single-machine order for a common deadline is earliest-strip-deadline-first (Annex B.5). LPT requires a causal decode-time estimate; no per-strip decode-time feedback channel exists in P2.1 (7.3), so an implementation may use prior-picture times.

### 9.3 Startup pacing

A sender SHOULD pace with a token bucket: integer arithmetic, nanosecond timestamps, exact fractional credit, a burst cap, and caller-owned clock and sleep policy. The negotiated P3 PACING parameters set the opening and steady rates. For AVC profile 0x1, 350 Mb/s opening and 250 Mb/s steady are the documented example values; they are not normative and do not apply to T4. A sender MAY adjust the rates from feedback loss and jitter.

When tunneling media over QUIC DATAGRAM, an implementation SHOULD measure the actual congestion window at media start and warm the window or resize the opening IDR only when cold start would exceed the deadline budget. The analytical slow-start bound is given in Annex B.6.

### 9.4 Targeted single-strip IDR

On authenticated FEEDBACK with a nonzero stale_idr_mask, the sender MUST force IDR on the next unencoded picture only for the strips whose bits are set, leaving all other strips in inter-picture mode unless they are due for the staggered refresh (6.4).

### 9.5 Repair placement and protection

- The baseline is one strip-local XOR parity per strip, sent immediately after the strip.
- A sender MAY replace some strip-local parity with a picture-wide XOR or MDS repair. Picture-wide repair recovers across strips but loses the per-strip guarantee; an MDS code can recover several losses at the cost of processing time.
- A sender MAY use the fec_hint in FEEDBACK to switch to burst-interleaved order (1) or to back off the bitrate (2).
- If a receiver offers T4 geometry or a lossless profile, parity rules are unchanged: one parity per strip, same XOR semantics.

### 9.6 Live control loop

Not specified for implementation in this version. A live controller would choose, per picture, QP and repair allocation from feedback, maximizing a utility that trades deadline probability against loss probability. Informative.

### 9.7 Hybrid threading model

Sender: strip 0 inline on the encoder thread, strips 1–8 on workers, transmission on a sender worker. Receiver: batched reads, per-strip storage, immediate dispatch of each completed strip. Two-worker decode finishes earlier than one worker in every paired observation (Annex C). Thread counts are implementation choices.

### 9.8 State machine transition tables

P3 (8.10) is the only state machine with normative states. The P2.1 receiver has no named states; its behavior is fully specified by the ordered checks of 7.8: read-only discard, AEAD, frame bookkeeping, expiry, recovery, decode-result, dispatch. Implementations SHOULD encode 7.8 as an ordered function and MUST NOT reorder the AEAD check relative to state mutation.

## 10. Error Handling and Failure Behavior

### 10.1 Error code registry

| Code | Value | Meaning | Raised by |
| :--- | ---: | :--- | :--- |
| P2_OK_OLD | 0 (old) | Datagram is too old; discarded silently | Receiver before/after AEAD |
| P2_OK_DUP | 0 (dup) | Duplicate or already completed | Receiver recovery |
| P2_OK_STALE | 0 (stale) | Completion cannot be dispatched (missing predecessor) | Receiver dispatch |
| P2_ERR_SESSION | −1 | session_id mismatch | Header validation |
| P2_ERR_AUTH | −2 | AEAD failure, or epoch outside the accepted set | Crypto layer |
| P3_ERR_VERSION | −20 | Unsupported P3 version | HELLO parsing; abort, log, no retry |
| P3_ERR_PROLOGUE | −21 | Prologue mismatch (pairing fingerprint) | Handshake decrypt; abort, log |
| P3_ERR_UNKNOWN_KEY | −22 | Peer static not provisioned | Handshake; abort, do not cache |
| P3_ERR_NEGOTIATION | −23 | TLV error or no common parameter | Negotiation; abort |
| P3_ERR_COOKIE | −24 | Cookie missing or invalid | Responder; answer HELLO_RETRY |
| P3_ERR_TIMEOUT | −25 | Handshake timeout | State machine; back off 1–30 s, retry |
| P3_ERR_RATE | −26 | Rate limit exceeded | Responder; drop silently |
| ERR_MESSAGE_TOO_LARGE | −107 | Datagram exceeds the path MTU with fragmentation prevented (EMSGSIZE) | Platform send adapter (7.5); caller shrinks width or runs MTU discovery |

P1 has no error codes on the wire; its receiver returns strip complete / wait / bad as described in 5.4.

### 10.2 Receiver actions

A receiver has exactly three outcomes for a bad datagram, used consistently: **discard** (silently ignore, no state change), **reject** (drop and report a symbolic error), **terminate** (close the session with a named code). It MUST discard unknown types, reserved values, duplicates and datagrams older than the window. It MUST reject header inconsistencies and AEAD failures. It MUST NOT terminate a session on a malformed media datagram; termination is reserved for P3 protocol errors (8.10) and CLOSE.

### 10.3 Reserved, unknown, stale, reordered and duplicated input

- Reserved bits and fields: ignore.
- Unknown message and parameter types: skip by length.
- Stale frame: do not dispatch; hold the last clean pixels; request an IDR via feedback.
- Reordered datagrams: accept within the replay window.
- Duplicate datagrams: discard without re-XOR.

## 11. Profiles and Conformance

### 11.1 Conformance classes

- **Conforming sender**: produces P1/P2.1/P3 datagrams as specified, paces them, responds to feedback.
- **Conforming receiver**: validates, recovers, dispatches and reports as specified.
- **Conforming session endpoint**: performs P3 with a paired peer and enforces the epoch and replay rules.

### 11.2 Profile definitions

| Profile | Codec | Geometry | Use |
| :--- | :--- | :--- | :--- |
| 0x0 RAW | raw | negotiated | Test |
| 0x1 AVC_422 | H.264 8-bit 4:2:2 | nine strips, 6.2 | Default lossy |
| 0x2 HEVC_422 | HEVC 10-bit 4:2:2 | nine strips or one frame | Hardware path |
| 0x3 T4 | native lossless 8-bit 4:2:2 or 4:2:0 | T3/T4 rows for `yuv422p`, Standard rows for `nv12` | Experimental lossless |
| 0x4 L3 | native lossless | nine strips | Experimental lossless |
| 0x5 L2 | native lossless | nine strips | Experimental lossless |

### 11.3 Test vectors

The P3 handshake has reproducible fixed-seed vectors: for fixed static and ephemeral keys and a fixed prologue, the handshake hash and both Split keys match an independent Noise implementation (Annex F). Published bit-exact packet vectors for P1 and P2.1 are not yet available; an implementation SHOULD archive vectors produced by its own encoder and cross-check them with a second implementation as described in Annex F.

### 11.4 Conformance suite

An implementation is conformant when it passes: official Noise test vectors for the negotiated suite (including prologue cases); interop against an independent Noise implementation; the negative cases (tampered response tag, wrong static key, wrong pair binding, replayed HELLO_INIT after cache expiry, oversized handshake datagram, unknown TLV skipped, duplicate TLV rejected, session ID zero mapped to one); cookie acceptance and rejection; rekey; key separation; zeroization checks; and fixed-seed vectors. Annexes E and F report current coverage.

### 11.5 Reference recording format (PXV v1)

A PXV file starts with a 32-byte header. All multibyte fields are unsigned and big-endian.

| Byte offset | Size | Field |
| ---: | ---: | :--- |
| 0 | 4 | Magic `PXV1` |
| 4 | 2 | Version `1` |
| 6 | 1 | Pixel format, `0` (`yuv422p`) or `2` (`nv12`) |
| 7 | 1 | Flags, zero |
| 8 | 2 | Width |
| 10 | 2 | Height |
| 12 | 2 | Nominal frame-rate numerator |
| 14 | 2 | Nominal frame-rate denominator |
| 16 | 4 | Frame count |
| 20 | 4 | Bytes per frame, excluding PTS |
| 24 | 8 | Reserved zeros |

Dimensions MUST be positive and even. The frame-rate numerator and denominator MUST be positive. Each record contains the frame's original 32-bit 90 kHz PTS followed by its tightly packed samples. For `yuv422p`, the payload is `Y || U || V` of size `width × height × 2`. For `nv12`, it is `Y || UV` of size `width × height × 3/2`, with U before V in each chroma pair. A reader MUST reject unknown formats and any disagreement between the geometry, frame count and file length.

## 12. Security Considerations

### 12.1 Threat model

Attacker capabilities considered: passive on-path observer; active injector able to modify, drop, reorder, duplicate and replay datagrams; man-in-the-middle during the handshake; a compromised peer holding a static key; and an insider able to flood handshakes on the LAN/WLAN. P1 alone is not a security boundary (5.6).

### 12.2 Claimed properties

| Property | Mechanism | Where |
| :--- | :--- | :--- |
| Media integrity and authenticity | AEAD with tag over header and payload | 7.6, 7.7 |
| Media confidentiality | AEAD encryption when ENCRYPTED is set | 7.6 |
| Peer authentication | Noise IK with provisioned static keys and prologue binding | 8.2–8.4 |
| Forward secrecy | Ephemeral X25519 in the handshake; keys derived per session | 8.4, 8.8 |
| Replay resistance | 4-frame window plus epoch ring | 7.7, 7.8 |
| DoS resistance | Stateless cookie plus rate limiting | 8.6 |
| Key freshness | Epoch rotation on time, packet budget and wrap | 7.7, 8.10 |

### 12.3 Known attacks and limits

- Replay is bounded by the window and epochs, not eliminated; an attacker within the window can delay or reorder.
- Cookie and rate limiting reduce, but do not eliminate, handshake flooding.
- Keys reused across an epoch label are prevented by the derivation input, but an epoch compromise exposes the grace window.
- No post-quantum protection: X25519 is not PQ-safe.
- No traffic-analysis resistance.
- A lost static private key compromises all future sessions with that identity.
- Media keys stay valid after a pairing record is deleted until session close or grace expiry (8.2).

### 12.4 Key management

Private static keys MUST be stored in protected storage where available. PSKs MUST be at least 32 random bytes and rotated on personnel change. Implementations MUST zeroize handshake secrets and MUST NEVER log keys; handshake and control plaintext MUST NOT be logged above debug level.

### 12.5 What the protocol does not provide

P1 provides no cryptography. P2.1 AEAD does not authenticate a device identity by itself: the identity comes from P3. P3 does not encrypt media directly; it establishes the keys P2.1 uses. Neither layer hides traffic volume or timing.

### 12.6 Malformed-input robustness

A receiver MUST NOT overrun its allocated memory, MUST NOT accept a forged frame_id or strip_size, and MUST NOT crash on malformed, truncated, oversized or replayed datagrams. It MUST validate all lengths against the datagram size before writing, and SHOULD be tested under AddressSanitizer and UndefinedBehaviorSanitizer.

## 13. Parameter Registry

### 13.1 P2.1 message types

| Value | Name | Status |
| ---: | :--- | :--- |
| 0x1 | DATA | Defined |
| 0x2 | PARITY | Defined |
| 0x3 | BURST_PARITY | Defined (extension; requires the burst-fec capability) |
| 0x4 | FEEDBACK | Defined |
| 0x5 | HELLO | Defined (P3 handshake) |
| 0x6 | CONTROL | Defined |
| 0x7 | FEEDBACK_EXT | Defined |
| 0x8 | AUDIO | Defined |
| 0x9–0xF | Unassigned | Skip by length |

### 13.2 Codec profile IDs

0x0 RAW, 0x1 AVC_422, 0x2 HEVC_422, 0x3 T4, 0x4 L3, 0x5 L2; 0x6–0xF unassigned.

### 13.3 Flags bits

Bit 0 IDR, bit 1 AUTH, bit 2 ENCRYPTED (requires AUTH), bit 3 LAST_STRIP.

### 13.4 fec_hint values

0 strip-local XOR (default), 1 burst-interleaved, 2 high redundancy / bitrate backoff; 3–255 reserved.

### 13.5 P3 handshake message types

0x1 HELLO_INIT, 0x2 HELLO_RESP, 0x3 HELLO_RETRY, 0x4 HELLO_CONFIRM; 0x5–0xFF unassigned. hs_flags bit 0 COOKIE_PRESENT; bits 1–7 reserved.

### 13.6 Control types

0x1 KEEPALIVE, 0x2 MTU_PROBE, 0x3 EPOCH_ADVANCE, 0x4 REKEY_REQUEST, 0x5 CLOSE, 0x6 STATS, 0x7 METADATA (extension), 0x8 TALLY (extension), 0x9 MTU_PROBE_ACK (extension); 0xA–0xFF unassigned.

### 13.7 Negotiation TLV types

0x01 VERSION, 0x02 ROLE, 0x03 CODEC_PROFILES, 0x04 VIDEO_FORMAT, 0x05 STRIPS, 0x06 MTU_WIDTH, 0x07 PACING, 0x08 FLAGS, 0x09 CAPABILITIES, 0xFF PADDING; others unassigned and skipped.

### 13.8 Error codes

As 10.1.

## 14. References

### 14.1 Normative References

As Section 2.

### 14.2 Informative References

- [RFC9000] Iyengar, J. and Thomson, M., "QUIC: A UDP-Based Multiplexed and Secure Transport", May 2021.
- [RFC9002] Iyengar, J. and Swett, I., "QUIC Loss Detection and Congestion Control", May 2021.
- [RFC9221] Pauly, T., Kinnear, E. and Schinazi, D., "UDP Options for QUIC (DATAGRAM)", 2022.
- [RFC9134] Dufeux, T., et al., "RTP Payload Format for JPEG XS", 2021.
- [RFC8627] Zanaty, M., et al., "RTP Payload Format for Flexible Forward Error Correction (FlexFEC)", May 2019.
- [RFC6184] Wang, Y.-K., et al., "RTP Payload Format for H.264 Video", March 2011.
- Potts, "Analysis of a linear programming heuristic for scheduling", Operations Research 28(6), 1980, doi:10.1287/opre.28.6.1436.
- Horn, "Some simple scheduling algorithms", Naval Research Logistics Quarterly 21, 1974, doi:10.1002/nav.3800210113.
- Bhatnagar, Chakraborty and Kumar, "Diagonal streaming codes", ISIT 2024, doi:10.1109/ISIT57864.2024.10619263.
- NDI documentation, "Bandwidth" pages for SpeedHQ2, SpeedHQ7, HX3 H.264 and HX3 H.265, docs.ndi.video.

---

# Annexes

## Annex A (Informative): Measurement Basis

All numbers in the annexes come from runs on the following basis unless a table says otherwise: Apple M6, arm64, macOS 27.3, Apple clang 21, FFmpeg 9.1, x264 0.165.3222, 1920×1080 8-bit 4:2:2. Test content: Xiph/NTIA sequences (Aspen, Controlled Burn, Rush Field Cuts) and three synthetic 32-picture clips (moving chart, chart with grain, fractal zoom), generated with FFmpeg. The source material was 29.97 Hz, treated as 60 Hz payload for these clip experiments. The [compatibility table](docs/interop-compatibility.md) records the separate sustained 1080p60 T4 loopback runs.

Methods:

- **Rate and bill**: coded strip sizes plus 110 bytes per packet and the ACK/early-check model of B.1. A rate is Modeled even when the coded sizes are measured.
- **Quality**: squared error on identical pixels before color conversion, per plane and per join, against the FFmpeg SpeedHQ2 control with qscale chosen closest to 132.14 Mb/s mean (Burn 8, Rush 6, Aspen 2).
- **Service and latency**: queue replay of measured traces (B.3) or live IPv4 UDP loopback, unpaced unless stated, one picture in flight. Latency runs from just before packetizing strip 0 to the last strip's completion. Goodput counts original payload bits only. p95 is the nearest-rank value.
- **Codec CPU**: single-thread probes, all nine strips encoded and then decoded, 12–48 alternating trials, nearest-rank p95, medians of per-run statistics, startup included; input staging, verification and transport excluded.
- **Hardware codec**: VideoToolbox HEVC Main 4:2:2 10 with hardware-accelerated flags checked every frame, no fallback or 4:2:0 conversion, error measured against the source.
- **Conformance**: in-memory byte-exact tests and AddressSanitizer / UndefinedBehaviorSanitizer builds; the P3 handshake is cross-checked against an independent Noise implementation.

Two-comparison discipline: a coded-size measurement is not a rate measurement, and a published NDI maximum is not a service measurement. Every table marks which kind of number it shows.

## Annex B (Informative): Modeled Rate and Service Results

### B.1 Rate and bill equations

- Uncompressed active rate: `R0 = 16 W H f = 1,990.656 Mb/s` at 1080p60.
- Fixed allowance: 0.30000 Mb/s audio and control + 0.20480 Mb/s feedback + 0.08992 Mb/s other transport = **0.59472 Mb/s**.
- IPv4 bill of a picture: `L = B + 110N + 1500P + 82·ceil((N+P)/2)` bytes.
- Modeled two-way rate: `R = 0.59472 + 0.00048·L` Mb/s.
- Admission: `R ≤ 132.14` and `N + P ≤ 256`; equivalently `L ≤ 274,052` variable bytes.
- Optimistic coded budget at the cap: `(132.14 − 0.59472) × (8/9) × (1024/(1134+41)) = 101.90 Mb/s`.

Worked example (Rush opening picture): 225,605 coded bytes in 166 originals and 89 ACKs give L = 267,663 bytes, R = 129.07296 Mb/s, leaving 6,389 bytes under the ceiling.

### B.2 Lossless capacity

Lossless 8-bit 4:2:2 needs 1,990.656 Mb/s before compression, and the best lossless codecs here need 241–1,952 Mb/s (Annex D), so lossless video cannot meet 132.14 Mb/s. P1 caps a strip at 354,450 bytes and a picture at nine full strips = 3,190,050 bytes, below the raw picture size. A 1 GbE link carries roughly 1,000 Mb/s of IPv4 payload, about 2,083,000 bytes per picture at 60 Hz.

### B.3 Service replay

Each picture's packet stream is replayed through a finite queue without resetting between pictures; the link serves at a fixed rate; each strip decodes for its measured decode time after its last byte. Outputs: joint p95, deadline hits at 16.67 ms, and the minimum service rate meeting a chosen fraction of observations. The minimum-rate search was cross-checked against independent enumeration over 1–1,000 Mb/s for 18 scene/profile/loss combinations in five windows, agreeing within 0.0000005 ms after rounding.

### B.4 Image-error metrics

Squared error per plane and join, measured on identical pixels. A 0.1 dB margin requires the candidate error to be at most `10^(−0.01) = 0.97724` times the control error. Three comparisons answer different questions: rate against a published maximum, quality against the control, and service against the deadline.

### B.5 Scheduling theory

Minimizing `max_i(C_i + q_i)` (last-byte arrival plus decode time) for one picture with idle independent decoders is Potts's single-machine delivery problem; for a common deadline it is equivalent to maximum lateness with strip deadlines `D − q_i`. Horn's preemption result makes earliest-strip-deadline-first an optimistic bound when decode times are known. Packet-boundary switching with estimates is only a heuristic; LPT (9.2) is such a heuristic.

### B.6 Startup model

The opening IDR is the binding case. Its wire bytes alone take about 14.9 ms at 132 Mb/s, and the serial decode tail after each strip's last byte is 1–3 ms per strip (up to 6 ms for the top strip of one Burn run). Even with ideal preemption and free ordering, the worst Rush opening needs 166 Mb/s with archived decode times; no scheduling policy reaches 132.14 Mb/s on the opening.

QUIC cold start: under loss-free slow start with no probe exceptions, no ACK sooner than R, and ignoring pacing, serialization and propagation, at most 15W bytes can leave strictly before 4R. A Rush opening needs 251,869 QUIC bytes at 1,452-byte datagrams against 15W = 217,800 (W = 1,452 × 10), an excess of 34,069 bytes (13.53%); at 1,200-byte datagrams the excess is 71,391 bytes (28.40%). These are bounds under optimistic assumptions, not measurements of QUIC.

### B.7 Decision rules

- A profile is admissible for a picture when peak modeled rate ≤ 132.14 Mb/s, forward packets ≤ 256, and the worst-plane margin (Y, U, V, joins) ≥ +0.1 dB against the control.
- A service claim must state the pacing profile and the reserve it leaves.
- A comparative win requires every simultaneous-95%-interval lower bound above zero on every primary metric, plus working required features.

## Annex C (Informative): Codec and Hardware Baselines

**First output** (ms, Burn / Rush, modeled 250 Mb/s service step): whole picture 34.561 / 35.316; one 272-row band 16.833 / 22.457; one 16-row strip 1.085 / 1.314; four 480×16 tiles 0.712 / 0.820. Four tiles finished under 1 ms in 68/72 and 67/72 trials (p95 1.054 / 1.053 ms); the full-picture priority replay took 28.40 / 24.47 ms.

**AVC UDP loopback, DIA, 80 observations per row, p50 / p95 ms** (Burn, Rush), top rows / full picture:

| Order | Burn top | Burn full | Rush top | Rush full |
| :--- | ---: | ---: | ---: | ---: |
| Barrier | 5.645 / 7.499 | 7.370 / 9.134 | 6.261 / 8.906 | 8.478 / 11.685 |
| Ready | 0.533 / 1.258 | 6.902 / 8.627 | 0.910 / 1.468 | 8.127 / 11.667 |
| Tail | 5.734 / 6.705 | 7.036 / 8.284 | 6.610 / 9.302 | 8.036 / 11.714 |
| Early | 0.526 / 1.172 | 6.964 / 8.028 | 0.896 / 1.428 | 7.959 / 11.587 |

Early repair restored the top strip before the final encoder finished in all 80 observations per scene; the top rows were under 1 ms in 69/80 (Burn) and 63/80 (Rush), with opening medians 1.576 / 1.737 ms. A sub-millisecond guarantee would fail.

**Hardware HEVC** (Apple M6, 1080p60 chart, 64 pictures, 60 Mb/s target = 57.81 Mb/s coded): encode including forced completion 4.835 / 4.949 ms p50 / p95; synchronous decode 0.958 / 1.101 ms; sum 5.792 / 6.029 ms. The first picture took 22.281 ms. CPU nine-strip AVC dispatch to last decoded strip: 1.463 / 1.646 ms. Speed-priority mode reduced encode p95 (5.000 → 3.683 ms on the chart) but reduced luma PSNR in all 12 paired runs (−0.32 to −6.66 dB); opt-in only.

**Async comparing**: sync return / async call return / async output retained / async wait complete (chart, ms): 1.1205 / 0.2365 / 1.0500 / 1.0630. All 768 pairs matched exactly. Async submission is not decode latency and no reliable latency win was established.

**P210 packing, CPU vs Metal wall** (768 pairs, µs p50): chart 100.50 vs 339.75; grain 115.25 vs 337.00; zoom 101.50 vs 318.75. CPU finished sooner in 744/768. GPU-resident sources, fused kernels and multiple frames in flight were not tested.

**Decode concurrency**: two-worker decode medians 6.278–7.448 ms vs one worker 12.054–13.196 ms (four pictures, 36 paired observations, all favoring two workers); two-worker encoder medians 11.636–12.427 ms.

## Annex D (Informative): Lossless Codec CPU and Compression Results

L1 on three 32-picture clips (Apple M6, single thread, 12 trials):

| Clip | Ratio | Coded Mb/s at 60 Hz | Encode p95 µs | Decode p95 µs | Total p50 / p95 µs |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Moving chart | 8.26× | 240.98 | 95 | 77 | 143 / 169 |
| Chart with noise | 1.02× | 1,952.17 | 263.5 | 128 | 322.5 / 370 |
| Fractal zoom | 2.18× | 911.21 | 295 | 180 | 435.5 / 484 |

Four-codec comparison (48 trials, encode+decode p95 ms / coded Mb/s; local misses of 384; pictures whose nine strips fit the 354,450-byte P1 limit of 96):

| Codec | Chart | Grain | Zoom | Misses | Fits |
| :--- | :--- | :--- | :--- | ---: | ---: |
| L1 | 0.173 / 241.0 | 0.346 / 1,952.2 | 0.663 / 911.2 | 0 | 59 |
| HuffYUV | 11.027 / 573.8 | 16.217 / 1,232.3 | 15.272 / 737.8 | 42 | 96 |
| Ut Video | 12.235 / 317.6 | 14.839 / 1,076.0 | 14.322 / 600.1 | 5 | 96 |
| FFV1 | 13.597 / 78.1 | 60.832 / 1,002.4 | 58.109 / 378.1 | 262 | 96 |

None kept all three clips under 132.14 Mb/s. Ut Video was the only codec whose strips all fit P1 and whose median run p95 stayed under 16.67 ms in every scene, yet it still missed five individual deadlines before transport.

L2 vs L1 (coded Mb/s): chart 240.98 → 155.19 (−35.60%), grain 1,952.17 → 1,132.54 (−41.99%), zoom 911.21 → 787.73 (−13.55%); CPU p95 rose 162.5 → 273.5, 390.5 → 1,303 and 511.5 → 1,202.5 µs. All 864 L2 strips recovered through the in-memory P1 path with every decoded sample matching.

L3 vs L2 (IPv4 Mb/s): chart 165.91 → 164.86 (−0.63%), grain 1,171.39 → 996.15 (−14.96%), zoom 816.68 → 812.08 (−0.56%). Grain decode p95 rose in all eight pairs (333.5 → 1,718 µs) and its median total p95 rose 83.94%.

## Annex E (Informative): P2.1 Conformance and Loopback Results

The P2.1 reference implementation passes its in-memory conformance tests (single-datagram loss recovery for every fragment position, header replication, XOR reconstruction, expiry rules), the UDP loopback benchmark and the P1 transport tests. Recorded reference data reproduces byte-for-byte.

**Transport-only UDP benchmark**: one picture in flight is the latency baseline. Allowing four outstanding pictures raised median verified goodput 5.7–16.2% across six comparisons but raised median per-run p95 latency 11.6–60.9%. IPv4 accounting: nine 1,390-byte checks plus 40 bytes per datagram (12 P1 + 8 UDP + 20 IPv4). p95 = 244th of 256 sorted latencies. Goodput counts original payload bits and includes credit waits, check draining and verification; one receiver credit is released per verified picture; there is no network ACK.

**Codec search (the evidence behind the default profiles):**

- First AVC sweep: 468 settings per scene (1,404 trials), gate 0.1 dB on three planes plus the luma join on pictures 0–7; all five frozen profiles overspent on picture zero.
- Initial profiles, modeled Mb/s opening / mean / peak / passes of 8: Burn selected 148.40 / 37.26 / 43.44 / 7; Burn fast 151.86 / 37.98 / 44.02 / 8; Rush selected 140.78 / 93.02 / 98.04 / 6; Rush fast 168.31 / 106.48 / 111.50 / 8; Aspen selected 183.55 / 167.99 / 172.42 / 0.
- Second search: 66 settings plus 8 motion variants at 3 offsets. Frozen: P8 period 8 variant 4 (Burn QP 27 offset −7, Rush 25 / −3); P1 period 1 variant 4; DIA period 8 variant 5 (Burn 27 / −6, Rush 25 / −4); fast preset, zero-latency, repeated headers, closed prediction groups, scene-cut and psychovisual optimization off. All frozen profiles passed six error tests, the 256-packet bound and the 132.14 Mb/s limit on all 24 pictures, identically in ten repetitions (1,440 observations); largest bill 129.073 Mb/s; at most 177 forward packets.
- Frozen DIA, Mb/s opening / mean / peak and local p50 / p95 ms (in time): Burn 118.96 / 40.33 / 46.75, 6.61 / 7.36, 80/80; Rush 129.07 / 92.86 / 101.12, 8.06 / 11.26, 80/80; Rush P8 129.04 / 98.03 / 105.62, 17.44 / 19.04, 11/80; Rush P1 129.02 / 127.88 / 128.51, 14.69 / 15.38, 79/80.
- P8 → DIA on the last eight pictures: median local time −53.77% and mean IP bill −5.28% on Rush (−31.04% and −7.08% on Burn).
- Unlimited-capacity lower bounds (DIA, pictures 16–23, ms): Burn best / median / p95 5.706 / 6.603 / 7.357, ≤ 6 ms in 21/80, speed factor 1.23× for 6 ms and 2.45× for 3 ms; Rush 7.205 / 8.061 / 11.255, 0/80, 1.88× and 3.75×.
- Even a modeled 1,000 Mb/s link leaves Rush at 12.07 ms joint p95 over all 240 observations.
- Aspen: no fast qualifier; 1 of 16 full-picture HEVC settings passed training. Profile 16: 130.14 Mb/s opening, mean 120.05 Mb/s on pictures 8–15, serial input copy + encode + decode median 618.68 ms.

## Annex F (Informative): P3 Conformance and Interop Results

A reference implementation of P3 exists and passes, under AddressSanitizer and UndefinedBehaviorSanitizer on macOS arm64:

| Area | Coverage |
| :--- | :--- |
| Handshake core | X25519 agreement; IK completion; key separation; wrong pairing code; wrong static key; tampered HELLO_RESP; truncation; P2 key schedule from the P3 session |
| Session layer | Framing round-trip and truncation; cookie source/bucket/previous secret; TLV encode/parse/intersection/rejection; control AEAD seal/open/replay/tamper/header mismatch; end-to-end INIT/RESP → agreed session → CONFIRM |
| Interop | Handshake hash and both Split keys byte-identical to an independent Noise implementation (`noiseprotocol`) on fixed seeds |

The interop test caught five deviations in the handshake core that paired self-tests could not: the IK pre-message hash, an extra key mix after the ephemeral token, the `se` token's DH pair, a missing HKDF extract in Split, and the AES-GCM nonce byte order. Against the conformance list of 11.4, items 2, 3 (except replay after cache expiry and oversized datagrams), 4 and 6 have coverage; items 1, 5, 7 and 8 remain open.

## Annex G (Informative): Design Rationale

**Why strips.** The top 16 rows can be delivered and decoded in about 1 ms, while a whole picture takes tens of milliseconds (Annex C). Splitting at row boundaries lets the display start early and isolates loss to one strip.

**Why strip-local XOR.** With one parity per strip, any single lost datagram per strip is recoverable without a round trip, and the parity follows the strip immediately. The cost is that two losses in one strip are unrecoverable.

**Why early repair.** Moving one check after the top strip recovers the top strip sooner (Rush top-row p95 9.302 → 1.428 ms with one known erasure) at the cost of one guaranteed burst loss (five → four). At 1% erasure the picture-level success probability rose from 75.17% to 83.59% on Rush.

**Why Noise IK rather than DTLS 1.3.** One round trip, no certificate chain, static-key authentication with a short auditable state machine, and a simple key export.

**Why LPT.** Among ready strips, sending the slowest-to-decode first minimizes the tail in replays (Rush p95 17.737 → 16.286 ms), though the live full-picture median did not change measurably.

**Why a staggered refresh.** With K = 8, the worst stale period after one lost picture is 133.3 ms, versus a full IDR of the whole picture.

**Why the strip 2 dominance.** In a balanced geometry, strip 2 finishes decoding last in 130 of 216 observations and is the largest strip in 140 of 216; later-picture service is set by bytes on the wire (141 Mb/s).

**Why T4 is opt-in.** T4's vertical runs reduce bytes but show local latency spikes that have not been investigated.

**Why the P3 cookie.** A stateless HMAC cookie keeps the responder from doing DH for unverified sources, and HELLO_RETRY is smaller than HELLO_INIT, so there is no amplification.

## Annex H (Informative): Comparison with NDI High Bandwidth

NDI publishes 132.14 Mb/s as the 1080p60 maximum for SpeedHQ2 8-bit 4:2:2, 165.17 Mb/s for SpeedHQ7, 62 Mb/s for HX3 H.264 and 50 Mb/s for HX3 H.265. These are Published stream rates. They do not establish two-way IP traffic, airtime or a deadline-service guarantee, and no paired NDI device has been measured here.

Against the FFmpeg SpeedHQ2 control on archived pairs:

| Axis | Result | Assessment |
| :--- | :--- | :--- |
| Volume at matched pictures | 25–59% of control (worst picture 118.96 / 129.07 Mb/s two-way) | Ahead on archived pairs |
| Versus HX3 rates | 40–93 Mb/s two-way 4:2:2 vs 62 / 50 Mb/s | Mixed |
| Aspen (difficult scene) | 178.72 Mb/s needed under real-time AVC (1.353× cap); non-real-time HEVC 129.20 Mb/s at +0.38 dB | Behind for real-time AVC |
| Packet count | 27–59% of control | Ahead |
| Objective quality | 0.6–1.9 dB observed against a 0.1 dB gate | Narrow margin; no blind test |
| Deadline service | 59–202 Mb/s needed; flat 132.14 gives 230/240 Burn, 176/240 Rush | Mixed / open |
| End-to-end latency | loopback: top rows p95 1.44 / 1.82 ms, full picture p95 1.1–4.8 ms; NDI: < 100 ms certified average, 16-line codec delay 0.237 ms | Not comparable |
| Wi-Fi airtime, optical latency, loss under a deadline | not measured / not compared | Open |

Paired per-picture ratios Prism / control (mean, 95% CI): Burn coded 0.246 (0.214–0.297), IPv4 0.292 (0.261–0.339), packets 0.269 (0.237–0.320); Rush coded 0.563 (0.543–0.588), IPv4 0.589 (0.570–0.613), packets 0.586 (0.566–0.610). Every picture, including opening IDRs (worst 0.76–0.81), is below control.

Aspen: of the archived 468-setting grid, 143 settings fit 256 packets, exactly one fits 132.14 Mb/s and it misses the quality margin by −1.67 dB; the cheapest setting that clears the margin needs 178.72 Mb/s, and the best margin crosses +0.1 dB only near 170–180 Mb/s. A grid-calibrated QP response (0.183 bits per QP step): static profile 169.92 Mb/s mean, 0/16 pictures under the cap; an oracle allocator at the cap is 132.14 Mb/s but −1.607 dB; a PI controller overshoots to 183.55 Mb/s max with 10/16 under the cap. Clearing the gate at the cap needs +1.71 dB of coding efficiency or about 49.6 Mb/s more rate.

## Annex I (Informative): Open Problems and Field Acceptance Checklist

Open problems:

- **Superiority over an NDI device** is not established: no paired NDI hardware, Wi-Fi or optical measurement exists; blind quality is missing; loss under a deadline was not compared.
- **Aspen-class content**: real-time AVC cannot meet the quality gate under 132.14 Mb/s; the only passing solution is non-real-time HEVC, and the fastest real-time HEVC variant is about 99 ms per picture.
- **Opening IDR**: bounded below about 166 Mb/s even with ideal scheduling; needs a 19–20% smaller first IDR or a 2–2.6× faster release; encode-shift is not demonstrated.
- **Sustained operation**: the samples are 8–32 pictures of 29.97 Hz material replayed at 60 Hz; capture, contention, display and sustained 60p are unmeasured; generalization to new scenes is untested.
- **Wi-Fi**: airtime, retries and radio stalls are unmeasured and unmodeled.
- **P3 completeness**: official Noise test vectors, rekey, zeroization checks, archived fixed-seed vectors, retransmission timers, duplicate cache and rate limiting are not fully implemented or tested; the ChaChaPoly and PSK suites are specified but untested.
- **HEVC p210le decode path**: negotiated but not specified for production.
- **Figures that differ across sources** because of different windows or computations: Burn opening service 173 / 178 / 167 / 163 Mb/s; Rush opening 202 / 204 / 186 / 168; Rush later 140 / 138 / 137 / 141; Rush joint p95 17.059 / 17.21 ms; Aspen HEVC 130.14 / 129.20 Mb/s at +0.41 / +0.38 dB; Aspen AVC margin −1.67 / −1.36 dB; jumbo strip maximum 18.27 MB (W = 8932) versus 18.21 MB (W = 8900). The P1 strip limit (354,450 B) and the P2.1 strip limit (2046·W) differ by layer, not by error.

Field acceptance checklist (a field trial must establish, with paired runs as the statistical unit):

- [ ] Paired NDI trial: source-ready to completed 4:2:2 output, matched refresh, unique source IDs counted.
- [ ] Equal-duration link-outage replay, including radio stalls.
- [ ] Wi-Fi airtime and retry measurement.
- [ ] Optical camera-to-display latency.
- [ ] Blind subjective quality at matched bitrate.
- [ ] Sustained 60p over at least three minutes.
- [ ] Service margin on unseen scenes with the reserve stated.
- [ ] P3 rekey, zeroization and official Noise vectors.
- [ ] 4K/8K profile: strip row table, codec wiring, wide-profile review.
- [ ] Rate control for extreme foliage; audio jitter buffering and resampling.

## Annex J (Informative): Change Log

| Version | Date | Summary |
| :--- | :--- | :--- |
| 0.1 | 2026-12-19 | First consolidated draft. |
| 1.0-draft | 2026-12-19 | Restructured to standards form: numbered clauses, BCP 14 requirements, parameter registry, measurements moved to informative annexes. |
