//! Versioned column blocks for non-native and aggregated measurements.
use super::ReadRecord;
use anyhow::{ensure, Context, Result};
use std::{collections::HashMap, sync::Arc};

const MAGIC: &[u8; 8] = b"IOTPBL01";
const MAX_RECORDS: usize = 256;

pub(super) fn encode(records: &[ReadRecord]) -> Result<Vec<u8>> {
    ensure!(
        records.len() <= MAX_RECORDS,
        "measurement block is too large"
    );
    let mut output = Vec::new();
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&(records.len() as u32).to_le_bytes());
    let mut dictionary = Vec::<&str>::new();
    let mut identifiers = HashMap::<&str, u32>::new();
    for record in records {
        for value in [&*record.measurement.device_id, &*record.measurement.status] {
            if !identifiers.contains_key(value) {
                let index = dictionary.len() as u32;
                identifiers.insert(value, index);
                dictionary.push(value);
            }
        }
    }
    output.extend_from_slice(&(dictionary.len() as u32).to_le_bytes());
    for value in dictionary {
        write_bytes(&mut output, value.as_bytes())?;
    }
    for field in 0..4 {
        for record in records {
            let value = match field {
                0 => record.id,
                1 => record.start_us,
                2 => record.end_us,
                _ => record.samples as i64,
            };
            output.extend_from_slice(&value.to_le_bytes());
        }
    }
    for field in 0..11 {
        for record in records {
            let value = match field {
                0 => record.measurement.voltage_v,
                1 => record.measurement.current_a,
                2 => record.measurement.power_w,
                3 => record.measurement.energy_wh,
                4 => record.energy_before_wh,
                5..=7 => record.min[field - 5],
                _ => record.max[field - 8],
            };
            output.extend_from_slice(&value.to_le_bytes());
        }
    }
    for record in records {
        output.extend_from_slice(&identifiers[&*record.measurement.device_id].to_le_bytes());
        output.extend_from_slice(&identifiers[&*record.measurement.status].to_le_bytes());
        output.push(u8::from(record.partial) | (u8::from(record.break_before) << 1));
        for reference in [record.first, record.last] {
            output.push(u8::from(reference.is_some()));
            if let Some(reference) = reference {
                output.extend_from_slice(&reference.sequence.to_le_bytes());
                output.extend_from_slice(&reference.index.to_le_bytes());
            }
        }
        write_bytes(&mut output, &record.measurement.raw)?;
    }
    Ok(output)
}
fn write_bytes(output: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let length = u32::try_from(bytes.len()).context("measurement field exceeds block limit")?;
    output.extend_from_slice(&length.to_le_bytes());
    output.extend_from_slice(bytes);
    Ok(())
}
struct Cursor<'a>(&'a [u8]);
impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        ensure!(count <= self.0.len(), "truncated measurement block");
        let (value, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(value)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn f64(&mut self) -> Result<f64> {
        let value = f64::from_le_bytes(self.take(8)?.try_into()?);
        ensure!(value.is_finite(), "nonfinite measurement block value");
        Ok(value)
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let count = self.u32()? as usize;
        self.take(count)
    }
    fn reference(&mut self) -> Result<Option<crate::recording::FrameRef>> {
        match self.take(1)?[0] {
            0 => Ok(None),
            1 => Ok(Some(crate::recording::FrameRef {
                sequence: self.i64()? as u64,
                index: self.u32()?,
            })),
            _ => anyhow::bail!("invalid frame reference flag"),
        }
    }
}
pub(super) fn decode(payload: &[u8]) -> Result<Vec<ReadRecord>> {
    let mut input = Cursor(payload);
    ensure!(
        input.take(8)? == MAGIC,
        "unsupported measurement block version"
    );
    let count = input.u32()? as usize;
    ensure!(
        count <= MAX_RECORDS,
        "measurement block record limit exceeded"
    );
    let strings = input.u32()? as usize;
    ensure!(
        strings <= count * 2,
        "measurement block dictionary limit exceeded"
    );
    let mut dictionary = Vec::<Arc<str>>::with_capacity(strings);
    for _ in 0..strings {
        dictionary.push(std::str::from_utf8(input.bytes()?)?.into());
    }
    let mut integers = vec![[0_i64; 4]; count];
    for field in 0..4 {
        for values in &mut integers {
            values[field] = input.i64()?;
        }
    }
    let mut numbers = vec![[0.0_f64; 11]; count];
    for field in 0..11 {
        for values in &mut numbers {
            values[field] = input.f64()?;
        }
    }
    let mut records = Vec::with_capacity(count);
    for (integers, numbers) in integers.into_iter().zip(numbers) {
        ensure!(
            integers[0] > 0 && integers[3] > 0,
            "invalid measurement block counters"
        );
        let device = dictionary
            .get(input.u32()? as usize)
            .context("invalid device dictionary reference")?
            .clone();
        let status = dictionary
            .get(input.u32()? as usize)
            .context("invalid status dictionary reference")?
            .clone();
        let flags = input.take(1)?[0];
        ensure!(flags & !3 == 0, "invalid measurement block flags");
        let first = input.reference()?;
        let last = input.reference()?;
        let raw = input.bytes()?.to_vec();
        let timestamp = chrono::DateTime::from_timestamp_micros(integers[1])
            .context("invalid measurement timestamp")?;
        records.push(ReadRecord {
            id: integers[0],
            start_us: integers[1],
            end_us: integers[2],
            samples: integers[3] as u64,
            measurement: crate::domain::Measurement {
                timestamp,
                device_id: device,
                voltage_v: numbers[0],
                current_a: numbers[1],
                power_w: numbers[2],
                energy_wh: numbers[3],
                status,
                raw,
            },
            energy_before_wh: numbers[4],
            min: [numbers[5], numbers[6], numbers[7]],
            max: [numbers[8], numbers[9], numbers[10]],
            partial: flags & 1 != 0,
            break_before: flags & 2 != 0,
            first,
            last,
        });
    }
    ensure!(input.0.is_empty(), "trailing measurement block data");
    Ok(records)
}
