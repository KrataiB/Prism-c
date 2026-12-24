//! Transmit several strips in a single schedule without copying their data.
//! The wire representation and group membership are identical to ordinary
//! interleaved burst XOR. Both original and repair packets share the schedule.

use super::{
    Config, MediaContext, MsgType, Result, Status, Strip, valid_config, valid_strip, wire, xor_into,
};
use prism_core::protocol::{BurstGroupSize, flags};

struct Group {
    strip: u8,
    stride: u8,
    index: u8,
    packets: u8,
    next: u8,
}

/// Single-owner scratch for sending one batch of independently protected
/// strips. Reuses scheduling storage. No key material or data is retained.
#[derive(Default)]
pub struct BurstWindow {
    groups: Vec<Group>,
    order: Vec<u16>,
    rounds: usize,
    packets: usize,
}

impl BurstWindow {
    fn reset(&mut self) {
        self.groups.clear();
        self.order.clear();
        self.rounds = 0;
        self.packets = 0;
    }

    fn add_strip(&mut self, strip: u8, originals: u16, size: BurstGroupSize) -> Result<()> {
        let stride = wire::burst_num_groups(originals, size).ok_or(Status::Invalid)?;
        self.groups
            .try_reserve(usize::from(stride))
            .map_err(|_| Status::OutOfMemory)?;
        for index in 0..stride {
            let count = (originals - u16::from(index)).div_ceil(u16::from(stride));
            let packets = count as u8 + 1;
            self.rounds = self.rounds.max(usize::from(packets));
            self.packets += usize::from(packets);
            self.groups.push(Group {
                strip,
                stride,
                index,
                packets,
                next: 0,
            });
        }
        Ok(())
    }

    fn plan(&mut self) -> Result<()> {
        self.order
            .try_reserve(self.packets)
            .map_err(|_| Status::OutOfMemory)?;
        self.order.resize(self.packets, 0);
        // Place each group's packets down consecutive rows of a table,
        // wrapping into the next column. Then read across the rows. There
        // are as many rows as packets in the longest group, so no group
        // appears twice in a row. Its column can change by at most one.
        let columns = self.packets / self.rounds;
        let extra = self.packets % self.rounds;
        let mut offset = 0;
        for (id, group) in self.groups.iter().enumerate() {
            // At most 32 strips * 255 groups. Every slot is assigned once.
            for _ in 0..group.packets {
                let row = offset % self.rounds;
                let column = offset / self.rounds;
                self.order[row * columns + row.min(extra) + column] = id as u16;
                offset += 1;
            }
        }
        Ok(())
    }

    /// Send distinct strips of one picture with interleaved burst XOR.
    /// Keep the same group size, frame, PTS and session across its batches.
    /// Set `final_batch` only for the batch containing the last strip.
    /// The final input strip in that batch carries `LAST_STRIP`.
    ///
    /// With N datagrams in this batch and M packets in the longest repair
    /// group (at most group size plus one), packets from a group are at
    /// least floor(N / M) - 1 places apart. For example, 54 packets with
    /// G8 tolerate a single five-packet burst, including lost repairs.
    ///
    /// # Errors
    /// Returns [`Status::Invalid`] for invalid geometry, duplicate IDs or
    /// unsupported group counts before emitting any packet. Propagates
    /// allocation, sealing and emission failures. A failed send can be
    /// partial. Never submit the same picture a second time.
    #[allow(clippy::too_many_arguments)]
    pub fn send(
        &mut self,
        cfg: &Config,
        keys: &mut MediaContext,
        frame_id: u32,
        pts_90khz: u32,
        strips: &[Strip<'_>],
        final_batch: bool,
        size: BurstGroupSize,
        emit: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        if !valid_config(cfg) || strips.is_empty() || strips.len() > usize::from(cfg.strip_count) {
            return Err(Status::Invalid.into());
        }
        self.reset();
        let mut seen = 0u32;
        for (slot, strip) in strips.iter().enumerate() {
            if !valid_strip(cfg, strip) || seen & (1 << strip.strip_id) != 0 {
                return Err(Status::Invalid.into());
            }
            seen |= 1 << strip.strip_id;
            let originals = wire::frag_count(strip.data.len() as u32, cfg.mtu_width);
            self.add_strip(slot as u8, originals, size)?;
        }
        self.plan()?;
        let mtu = usize::from(cfg.mtu_width);
        let mut repair = [0; wire::MAX_MTU_WIDTH];
        let mut packet = [0; wire::MAX_PACKET];
        for &id in &self.order {
            let group = &mut self.groups[usize::from(id)];
            let slot = usize::from(group.strip);
            let strip = strips[slot];
            let mut flags = cfg.flags;
            if strip.is_idr {
                flags |= flags::IDR;
            }
            if final_batch && slot + 1 == strips.len() {
                flags |= flags::LAST_STRIP;
            }
            // Visit originals in increasing fragment order within the
            // group. Its last visit emits parity from the borrowed input.
            let member = |step: u8| {
                let frag = u16::from(group.index) + u16::from(step) * u16::from(group.stride);
                let offset = usize::from(frag) * mtu;
                (
                    frag,
                    &strip.data[offset..(offset + mtu).min(strip.data.len())],
                )
            };
            let (kind, index, body) = if group.next + 1 < group.packets {
                let (frag, bytes) = member(group.next);
                (MsgType::DATA, frag, bytes)
            } else {
                let bytes = &mut repair[..mtu.min(strip.data.len())];
                bytes.fill(0);
                for i in 0..group.next {
                    xor_into(bytes, member(i).1);
                }
                let frag = wire::encode_burst_frag_idx(wire::BurstParitySpec {
                    group_size: size,
                    interleaved: true,
                    group_idx: group.index,
                })
                .ok_or(Status::Invalid)?;
                (MsgType::BURST_PARITY, frag, &*bytes)
            };
            group.next += 1;
            let header = wire::Header {
                msg_type: kind.0,
                flags,
                codec_profile: cfg.profile,
                key_epoch: keys.current_epoch(),
                session_id: cfg.session_id,
                frame_id,
                pts_90khz,
                strip_id: strip.strip_id,
                frag_idx: index,
                mtu_width: cfg.mtu_width,
                strip_size: strip.data.len() as u32,
            };
            let len = wire::seal_packet(&header, Some(keys), 0, body, &mut packet)?;
            emit(&packet[..len])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{BurstGroupSize, BurstWindow, Config, Status, Strip};
    use crate::media::sender::tests::init_test_keys;

    #[test]
    fn schedule_separates_short_and_full_groups_for_all_repair_sizes() {
        let mut window = BurstWindow::default();
        for size in [
            BurstGroupSize::G4,
            BurstGroupSize::G8,
            BurstGroupSize::G16,
            BurstGroupSize::G32,
        ] {
            for tail in 1..=75 {
                window.reset();
                for (id, fragments) in [1, 3, 22, 27, 35, 15, 17, 53, tail].into_iter().enumerate()
                {
                    window.add_strip(id as u8, fragments, size).unwrap();
                }
                window.plan().unwrap();
                let mut last = vec![None; window.groups.len()];
                let mut visits = vec![0; window.groups.len()];
                let spacing = window.order.len() / window.rounds - 1;
                for (pos, &id) in window.order.iter().enumerate() {
                    let id = usize::from(id);
                    if let Some(prior) = last[id] {
                        assert!(pos - prior >= spacing);
                    }
                    visits[id] += 1;
                    last[id] = Some(pos);
                }
                for (seen, group) in visits.iter().zip(&window.groups) {
                    assert_eq!(*seen, usize::from(group.packets));
                }
            }
        }
    }

    #[test]
    fn reject_invalid_windows_before_emission_and_abort_on_first_error() {
        let mut window = BurstWindow::default();
        let cfg = Config {
            session_id: 57,
            strip_count: 2,
            ..Config::default()
        };
        let sample = Strip {
            strip_id: 0,
            data: &[17; 2000],
            is_idr: true,
            est_decode_us: 0,
        };
        let other = Strip {
            strip_id: 1,
            ..sample
        };
        let empty = Strip { data: &[], ..other };
        let size = BurstGroupSize::G8;
        let mut sent = 0;
        let mut keys = init_test_keys(57);
        let mut emit = |_: &[u8]| {
            sent += 1;
            Err(Status::Io.into())
        };
        for bad in [&[][..], &[sample, sample], &[sample, empty]] {
            assert_eq!(
                window.send(&cfg, &mut keys, 1, 1500, bad, true, size, &mut emit),
                Err(Status::Invalid.into())
            );
        }
        assert_eq!(
            window.send(
                &cfg,
                &mut keys,
                1,
                1500,
                &[sample, other],
                true,
                size,
                &mut emit
            ),
            Err(Status::Io.into())
        );
        assert_eq!(sent, 1);
    }
}
