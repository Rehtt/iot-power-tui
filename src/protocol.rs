//! CC framing and calibration. No device control commands are implemented here.
use std::sync::Arc;

use anyhow::{bail, ensure, Result};
use chrono::{DateTime, TimeDelta, Utc};

use crate::{domain::Measurement, source::Batch};

pub const SAMPLES: usize = 800;
pub const SAMPLE_FRAME_LEN: usize = 3212;
pub const SAMPLE_US: i64 = 100;

pub fn status_query() -> [u8; 64] {
    let mut bytes = [0; 64];
    bytes[..4].copy_from_slice(&[0x55, 0xaa, 0x40, 0x04]);
    bytes[62..].copy_from_slice(&[0x0a, 0x0d]);
    bytes
}

#[derive(Default)]
pub struct Framer {
    buffer: Vec<u8>,
    pub discarded: u64,
}
impl Framer {
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        self.buffer.extend_from_slice(data);
        let mut start = 0;
        loop {
            let rest = &self.buffer[start..];
            if rest.len() < 2 {
                break;
            }
            if rest[..2] != [0xaa, 0x55] {
                // Skip to the next possible header start; every skipped byte is discarded.
                // Without one, keep the final byte, as the one-byte-at-a-time scan would.
                let skip = rest[1..]
                    .iter()
                    .position(|&b| b == 0xaa)
                    .map_or(rest.len() - 1, |i| i + 1);
                start += skip;
                self.discarded += skip as u64;
                continue;
            }
            if rest.len() < 6 {
                break;
            }
            let length = u16::from_le_bytes([rest[2], rest[3]]) as usize;
            if !matches!((length, rest[4]), (64, 4) | (SAMPLE_FRAME_LEN, 1)) {
                start += 1;
                self.discarded += 1;
                continue;
            }
            if rest.len() < length {
                break;
            }
            if rest[length - 2..length] != [0x0a, 0x0d] {
                start += 1;
                self.discarded += 1;
                continue;
            }
            frames.push(rest[..length].to_vec());
            start += length;
        }
        // The loop only stops with an incomplete candidate: fewer than 6 bytes, or fewer
        // than `length` <= SAMPLE_FRAME_LEN bytes after a valid header. Everything before
        // `start` is consumed, so the retained tail is always shorter than SAMPLE_FRAME_LEN.
        self.buffer.drain(..start);
        frames
    }
    #[cfg(test)]
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }
}

#[derive(Clone, Debug)]
pub struct Calibration(pub [f64; 8]);
impl Calibration {
    pub fn parse(frame: &[u8]) -> Result<Self> {
        validate(frame, 64, 4)?;
        let mut values = [0.0; 8];
        for (i, value) in values.iter_mut().enumerate() {
            *value = f32::from_le_bytes(frame[6 + i * 4..10 + i * 4].try_into()?) as f64;
            ensure!(
                value.is_finite(),
                "nonfinite CC calibration coefficient {i}"
            );
        }
        for i in [0, 2, 4, 6] {
            ensure!(values[i] > 0.0, "invalid CC calibration gain {i}");
        }
        Ok(Self(values))
    }
    fn convert(&self, voltage: u16, current: u16) -> Result<(f64, f64)> {
        let range = (current >> 14) as usize;
        ensure!((1..=3).contains(&range), "invalid CC current range {range}");
        let v = voltage as f64 * self.0[0] * 100.0 + self.0[1];
        let a = ((current & 0x0fff) as f64 * self.0[range * 2] * 100.0 - v + self.0[range * 2 + 1])
            / 1_000_000.0;
        ensure!(
            v.is_finite() && a.is_finite() && (v * a).is_finite(),
            "nonfinite CC measurement"
        );
        Ok((v, a))
    }
}
fn validate(frame: &[u8], length: usize, kind: u8) -> Result<()> {
    ensure!(frame.len() == length, "wrong CC frame length");
    ensure!(
        frame[..2] == [0xaa, 0x55] && frame[length - 2..] == [10, 13],
        "invalid CC frame markers"
    );
    ensure!(
        u16::from_le_bytes([frame[2], frame[3]]) as usize == length,
        "invalid declared CC length"
    );
    ensure!(
        frame[4] == kind && frame[5] == 4,
        "unsupported CC frame type/class"
    );
    Ok(())
}

pub struct Decoder {
    calibration: Calibration,
    device: Arc<str>,
    status: Arc<str>,
    previous: Option<u32>,
    anchor: Option<DateTime<Utc>>,
    packet_offset: u64,
    energy_wh: f64,
}
impl Decoder {
    pub fn new(calibration: Calibration, device: String) -> Self {
        Self {
            calibration,
            device: device.into(),
            status: "estimated_timestamp".into(),
            previous: None,
            anchor: None,
            packet_offset: 0,
            energy_wh: 0.0,
        }
    }
    pub fn decode(&mut self, frame: Vec<u8>, received: DateTime<Utc>) -> Result<Batch> {
        validate(&frame, SAMPLE_FRAME_LEN, 1)?;
        let id = u32::from_le_bytes(frame[3206..3210].try_into()?);
        let delta = self.previous.map(|p| id.wrapping_sub(p)).unwrap_or(1);
        if delta == 0 || delta > i32::MAX as u32 {
            bail!("duplicate/backward CC packet ID {id}");
        }
        let gaps = if self.previous.is_some() {
            (delta - 1) as u64
        } else {
            0
        };
        if self.previous.is_some() {
            self.packet_offset += delta as u64;
        }
        self.previous = Some(id);
        let anchor = *self
            .anchor
            .get_or_insert(received - TimeDelta::microseconds((SAMPLES as i64 - 1) * SAMPLE_US));
        let mut samples = Vec::with_capacity(SAMPLES);
        let mut invalid = 0;
        for index in 0..SAMPLES {
            let offset = 6 + index * 4;
            let v = u16::from_le_bytes(frame[offset..offset + 2].try_into()?);
            let a = u16::from_le_bytes(frame[offset + 2..offset + 4].try_into()?);
            match self.calibration.convert(v, a) {
                Ok((voltage_v, current_a)) => {
                    let power_w = voltage_v * current_a;
                    self.energy_wh += power_w * 0.0001 / 3600.0;
                    let elapsed =
                        (self.packet_offset * SAMPLES as u64 + index as u64) as i64 * SAMPLE_US;
                    samples.push((
                        index as u32,
                        Measurement {
                            timestamp: anchor + TimeDelta::microseconds(elapsed),
                            device_id: Arc::clone(&self.device),
                            voltage_v,
                            current_a,
                            power_w,
                            energy_wh: self.energy_wh,
                            status: Arc::clone(&self.status),
                            raw: Vec::new(),
                        },
                    ));
                }
                Err(_) => invalid += 1,
            }
        }
        Ok(Batch {
            frame,
            packet_id: Some(id),
            received,
            samples,
            gaps,
            invalid,
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    pub fn status() -> Vec<u8> {
        let mut f = vec![0; 64];
        f[..6].copy_from_slice(&[0xaa, 0x55, 64, 0, 4, 4]);
        for (i, v) in [0.001_f32, 0.0, 1.0, 0.0, 2.0, 0.0, 3.0, 0.0]
            .iter()
            .enumerate()
        {
            f[6 + i * 4..10 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        f[62..].copy_from_slice(&[10, 13]);
        f
    }
    pub fn packet(id: u32) -> Vec<u8> {
        let mut f = vec![0; SAMPLE_FRAME_LEN];
        f[..6].copy_from_slice(&[0xaa, 0x55, 0x8c, 0x0c, 1, 4]);
        for i in 0..SAMPLES {
            f[6 + i * 4..8 + i * 4].copy_from_slice(&50_u16.to_le_bytes());
            f[8 + i * 4..10 + i * 4].copy_from_slice(&0x400a_u16.to_le_bytes());
        }
        f[3206..3210].copy_from_slice(&id.to_le_bytes());
        f[3210..].copy_from_slice(&[10, 13]);
        f
    }
    #[test]
    fn frames_fragmented_concatenated_and_resynchronized() {
        let mut parser = Framer::default();
        let mut data = vec![0xaa, 0x55, 0xff, 0xff, 1, 4, 23];
        let mut corrupt = status();
        corrupt[63] = 0;
        data.extend(corrupt);
        data.extend(status());
        data.extend(packet(2));
        let mut frames = Vec::new();
        for bytes in data.chunks(7) {
            frames.extend(parser.push(bytes));
        }
        assert_eq!(frames, vec![status(), packet(2)]);
        assert!(parser.discarded > 0);
        parser.push(&vec![0xaa; 100_000]);
        assert!(parser.buffer.len() < SAMPLE_FRAME_LEN);
    }
    fn reference_push(buffer: &mut Vec<u8>, discarded: &mut u64, data: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for &byte in data {
            buffer.push(byte);
            loop {
                if buffer.len() < 2 {
                    break;
                }
                if buffer[..2] != [0xaa, 0x55] {
                    buffer.remove(0);
                    *discarded += 1;
                    continue;
                }
                if buffer.len() < 6 {
                    break;
                }
                let length = u16::from_le_bytes([buffer[2], buffer[3]]) as usize;
                if !matches!((length, buffer[4]), (64, 4) | (SAMPLE_FRAME_LEN, 1)) {
                    buffer.remove(0);
                    *discarded += 1;
                    continue;
                }
                if buffer.len() < length {
                    break;
                }
                if buffer[length - 2..length] != [0x0a, 0x0d] {
                    buffer.remove(0);
                    *discarded += 1;
                    continue;
                }
                frames.push(std::mem::take(buffer));
                break;
            }
        }
        frames
    }
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
    }
    fn mixed_input() -> Vec<u8> {
        let mut rng = Lcg(42);
        let mut data = Vec::new();
        for n in 0..400 {
            match rng.next() % 8 {
                0 => data.extend(status()),
                1 => data.extend(packet(n)),
                2 => {
                    let mut f = status();
                    f[2] = 65;
                    data.extend(f);
                }
                3 => {
                    let mut f = packet(n);
                    f[4] = 4;
                    data.extend(f);
                }
                4 => {
                    let mut f = if n.is_multiple_of(2) {
                        status()
                    } else {
                        packet(n)
                    };
                    let last = f.len() - 1;
                    f[last] = 0;
                    data.extend(f);
                }
                5 => data.extend([0xaa, 0x55, 0xaa, 0x55, 0xaa]),
                _ => {
                    for _ in 0..(rng.next() % 100) {
                        let b = rng.next() as u8;
                        data.push(if b.is_multiple_of(5) { 0xaa } else { b });
                    }
                }
            }
        }
        data
    }
    #[test]
    fn framer_matches_byte_shifting_reference_for_all_chunkings() {
        let data = mixed_input();
        let mut rng = Lcg(7);
        // Size 0 means LCG-random chunk sizes.
        for size in [1, 7, 64, SAMPLE_FRAME_LEN, 16384, 0, 0, 0] {
            let mut framer = Framer::default();
            let (mut buffer, mut discarded) = (Vec::new(), 0);
            let (mut got, mut want) = (Vec::new(), Vec::new());
            let mut pos = 0;
            while pos < data.len() {
                let n = if size == 0 {
                    1 + rng.next() as usize % 5000
                } else {
                    size
                };
                let end = (pos + n).min(data.len());
                got.extend(framer.push(&data[pos..end]));
                want.extend(reference_push(&mut buffer, &mut discarded, &data[pos..end]));
                assert!(framer.buffered_len() < SAMPLE_FRAME_LEN);
                assert_eq!(framer.discarded, discarded);
                pos = end;
            }
            assert_eq!(got, want, "chunk size {size}");
            assert!(!got.is_empty());
        }
    }
    #[test]
    fn megabyte_of_header_lookalikes_yields_no_frames() {
        let data: Vec<u8> = [0xaa, 0x55, 0x00]
            .iter()
            .copied()
            .cycle()
            .take(1 << 20)
            .collect();
        let mut framer = Framer::default();
        let mut frames = Vec::new();
        for chunk in data.chunks(4096) {
            frames.extend(framer.push(chunk));
        }
        assert!(frames.is_empty());
        assert_eq!(
            framer.discarded as usize + framer.buffered_len(),
            data.len()
        );
        assert!(framer.buffered_len() < 6);
    }
    #[test]
    fn all_ranges_units_mask_and_invalid_calibration() {
        let c = Calibration::parse(&status()).unwrap();
        for r in 1..=3 {
            let (v, a) = c.convert(50, (r << 14) | 0x300a).unwrap();
            assert!((v - 5.0).abs() < 1e-6);
            assert!((a - (1000.0 * r as f64 - 5.0) / 1e6).abs() < 1e-12);
        }
        assert!(c.convert(0, 0).is_err());
        assert!(c.convert(50, 0x4000).unwrap().1 < 0.0);
        let mut bad = status();
        bad[6..10].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(Calibration::parse(&bad).is_err());
        bad = status();
        bad[5] = 1;
        assert!(Calibration::parse(&bad).is_err());
    }
    #[test]
    fn packet_wrap_gaps_energy_and_invalid_sample_indices() {
        let mut decoder = Decoder::new(Calibration::parse(&status()).unwrap(), "synthetic".into());
        let now = Utc::now();
        let first = decoder.decode(packet(u32::MAX), now).unwrap();
        let second = decoder.decode(packet(0), now).unwrap();
        assert_eq!(second.gaps, 0);
        let mut raw = packet(3);
        raw[8..10].copy_from_slice(&0_u16.to_le_bytes());
        let third = decoder.decode(raw, now).unwrap();
        assert_eq!(third.gaps, 2);
        assert_eq!(third.invalid, 1);
        assert_eq!(third.samples[0].0, 1);
        assert_eq!(
            (third.samples[0].1.timestamp - first.samples[0].1.timestamp).num_microseconds(),
            Some(320100)
        );
        let last = &third.samples.last().unwrap().1;
        assert!((last.energy_wh - last.power_w * 2399.0 * 0.0001 / 3600.0).abs() < 1e-15);
        assert!(decoder.decode(packet(3), now).is_err());
    }

    #[test]
    fn samples_from_one_packet_share_device_and_status_allocations() {
        let mut decoder = Decoder::new(Calibration::parse(&status()).unwrap(), "synthetic".into());
        let batch = decoder.decode(packet(0), Utc::now()).unwrap();
        let (a, b) = (&batch.samples[0].1, &batch.samples[1].1);
        assert!(Arc::ptr_eq(&a.device_id, &b.device_id));
        assert!(Arc::ptr_eq(&a.status, &b.status));
    }
}
