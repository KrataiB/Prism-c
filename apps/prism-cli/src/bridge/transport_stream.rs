//! Single-program H.264 MPEG-TS framing between Prism and `FFmpeg`.

use std::io::{self, Read};

const PACKET_BYTES: usize = 188;
const VIDEO_PID: u16 = 0x100;
const PMT_PID: u16 = 0x1000;
// Program 1, one AVC elementary stream on VIDEO_PID, with MPEG-2 CRC-32.
const PAT: [u8; 17] = [
    0, 0x00, 0xb0, 0x0d, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0, 0x2a, 0xb1, 0x04, 0xb2,
];
const PMT: [u8; 22] = [
    0, 0x02, 0xb0, 0x12, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0, 0x1b, 0xe1, 0, 0xf0, 0, 0x15, 0xbd,
    0x4d, 0x56,
];

#[derive(Default)]
pub(super) struct Writer {
    bytes: Vec<u8>,
    table_sequence: u8,
    video_sequence: u8,
    previous_pts: Option<u32>,
    pts: u64,
    frames_until_tables: u8,
    srt_payload_packets: usize,
}

impl Writer {
    pub(super) fn frame(&mut self, annexb: &[u8], pts: u32, idr: bool) -> &[u8] {
        self.bytes.clear();
        if idr || self.frames_until_tables == 0 {
            append_table(&mut self.bytes, 0, self.table_sequence, &PAT);
            append_table(&mut self.bytes, PMT_PID, self.table_sequence, &PMT);
            self.table_sequence = (self.table_sequence + 1) & 15;
            self.frames_until_tables = 30;
        }
        self.frames_until_tables -= 1;
        self.pts = self.previous_pts.map_or(u64::from(pts), |previous| {
            self.pts
                .wrapping_add_signed(i64::from(pts.wrapping_sub(previous).cast_signed()))
        });
        self.previous_pts = Some(pts);
        let ticks = self.pts & ((1 << 33) - 1);
        let stamp = [
            0x21 | ((ticks >> 29) as u8 & 0x0e),
            (ticks >> 22) as u8,
            1 | ((ticks >> 14) as u8 & 0xfe),
            (ticks >> 7) as u8,
            1 | ((ticks << 1) as u8),
        ];
        // Video PES may use an unspecified length, including for access units
        // larger than the 16-bit length field. The next start flag ends it.
        let mut header = [0, 0, 1, 0xe0, 0, 0, 0x84, 0x80, 5, 0, 0, 0, 0, 0];
        header[9..].copy_from_slice(&stamp);
        let mut first = true;
        let mut remaining = annexb;
        while first || !remaining.is_empty() {
            let mut packet = packet_header(VIDEO_PID, first, self.video_sequence);
            let header_len = if first { header.len() } else { 0 };
            let max_payload = if first { 176 } else { 184 };
            let copied = remaining.len().min(max_payload - header_len);
            let payload_start = PACKET_BYTES - header_len - copied;
            if payload_start > 4 {
                packet[3] |= 0x20;
                packet[4] = (payload_start - 5) as u8;
                if payload_start > 5 {
                    packet[5] = 0;
                }
            }
            if first {
                packet[5] = 0x10 | if idr { 0x40 } else { 0 };
                packet[6..12].copy_from_slice(&[
                    (ticks >> 25) as u8,
                    (ticks >> 17) as u8,
                    (ticks >> 9) as u8,
                    (ticks >> 1) as u8,
                    ((ticks << 7) as u8) | 0x7e,
                    0,
                ]);
                packet[payload_start..payload_start + header_len].copy_from_slice(&header);
            }
            packet[payload_start + header_len..].copy_from_slice(&remaining[..copied]);
            self.bytes.extend_from_slice(&packet);
            self.video_sequence = (self.video_sequence + 1) & 15;
            remaining = &remaining[copied..];
            first = false;
        }
        self.srt_payload_packets = (self.srt_payload_packets + self.bytes.len() / PACKET_BYTES) % 7;
        &self.bytes
    }

    pub(super) fn pad_srt_payload(&mut self) -> &[u8] {
        self.bytes.clear();
        if self.srt_payload_packets != 0 {
            let null_packet = packet_header(0x1fff, false, 0);
            for _ in self.srt_payload_packets..7 {
                self.bytes.extend_from_slice(&null_packet);
            }
            self.srt_payload_packets = 0;
        }
        &self.bytes
    }
}

fn packet_header(pid: u16, first: bool, sequence: u8) -> [u8; PACKET_BYTES] {
    let mut packet = [0xff; PACKET_BYTES];
    packet[0] = 0x47;
    packet[1] = (pid >> 8) as u8 | if first { 0x40 } else { 0 };
    packet[2] = pid as u8;
    packet[3] = 0x10 | sequence;
    packet
}

fn append_table(bytes: &mut Vec<u8>, pid: u16, sequence: u8, table: &[u8]) {
    let mut packet = packet_header(pid, true, sequence);
    packet[4..4 + table.len()].copy_from_slice(table);
    bytes.extend_from_slice(&packet);
}

pub(super) struct Unit {
    pub(super) annexb: Vec<u8>,
    pub(super) pts: u32,
}

pub(super) struct Reader<R> {
    input: R,
    packet: [u8; PACKET_BYTES],
    pending: Vec<u8>,
    pts: u32,
    expected_len: Option<usize>,
    limit: usize,
}

impl<R: Read> Reader<R> {
    pub(super) fn new(input: R, limit: usize) -> Self {
        Self {
            input,
            packet: [0; PACKET_BYTES],
            pending: Vec::new(),
            pts: 0,
            expected_len: None,
            limit,
        }
    }

    pub(super) fn next(&mut self) -> io::Result<Option<Unit>> {
        loop {
            if self.input.read(&mut self.packet[..1])? == 0 {
                return self.finish();
            }
            self.input.read_exact(&mut self.packet[1..])?;
            if self.packet[0] != 0x47 {
                return Err(invalid("missing MPEG-TS sync byte"));
            }
            let pid = u16::from_be_bytes([self.packet[1] & 0x1f, self.packet[2]]);
            if pid != VIDEO_PID || self.packet[3] & 0x10 == 0 {
                continue;
            }
            let offset = if self.packet[3] & 0x20 != 0 {
                5 + usize::from(self.packet[4])
            } else {
                4
            };
            let previous = if self.packet[1] & 0x40 != 0 {
                self.finish()?
            } else {
                None
            };
            let mut payload = self
                .packet
                .get(offset..)
                .ok_or_else(|| invalid("invalid MPEG-TS adaptation length"))?;
            if self.packet[1] & 0x40 != 0 {
                let stamp = payload
                    .get(9..14)
                    .filter(|_| payload.starts_with(&[0, 0, 1, 0xe0]) && payload[7] & 0x80 != 0)
                    .ok_or_else(|| invalid("MPEG-TS H.264 access unit has no PTS"))?;
                let header_len = 9 + usize::from(payload[8]);
                self.pts = (u32::from(stamp[0] & 0x0e) << 29)
                    | (u32::from(stamp[1]) << 22)
                    | (u32::from(stamp[2] & 0xfe) << 14)
                    | (u32::from(stamp[3]) << 7)
                    | (u32::from(stamp[4]) >> 1);
                let length = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
                self.expected_len = if length == 0 {
                    None
                } else {
                    Some(
                        (length + 6)
                            .checked_sub(header_len)
                            .ok_or_else(|| invalid("invalid MPEG-TS access-unit length"))?,
                    )
                };
                payload = payload
                    .get(header_len..)
                    .ok_or_else(|| invalid("truncated MPEG-TS access-unit header"))?;
            }
            if self.pending.len() + payload.len() > self.limit {
                return Err(invalid("H.264 access unit exceeds Prism fragment capacity"));
            }
            self.pending.extend_from_slice(payload);
            if previous.is_some() {
                return Ok(previous);
            }
            if self.expected_len == Some(self.pending.len()) {
                return self.finish();
            }
        }
    }

    fn finish(&mut self) -> io::Result<Option<Unit>> {
        if self.pending.is_empty() {
            return Ok(None);
        }
        if self
            .expected_len
            .is_some_and(|len| len != self.pending.len())
        {
            return Err(invalid("incomplete MPEG-TS access unit"));
        }
        self.expected_len = None;
        Ok(Some(Unit {
            annexb: std::mem::take(&mut self.pending),
            pts: self.pts,
        }))
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_pts_keeps_variable_timing_through_prism_wrap() {
        let mut writer = Writer::default();
        let data = [0, 0, 1, 0x65, 0xab];
        let wire = writer.frame(&data, 0xffff_fc18, true);
        let pes = &wire[wire.len() - 19..];
        assert_eq!(&pes[..9], &[0, 0, 1, 0xe0, 0, 0, 0x84, 0x80, 5]);
        assert_eq!(&pes[9..14], &[0x27, 0xff, 0xff, 0xf8, 0x31]);
        assert_eq!(&pes[14..], &data);

        let wire = writer.frame(&data, 500, false);
        assert_eq!(
            &wire[wire.len() - 10..wire.len() - 5],
            &[0x29, 0, 1, 3, 0xe9]
        );
        let wire = writer.frame(&data, 2750, false);
        assert_eq!(
            &wire[wire.len() - 10..wire.len() - 5],
            &[0x29, 0, 1, 0x15, 0x7d]
        );
    }
}
