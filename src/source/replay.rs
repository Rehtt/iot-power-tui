use crate::{
    domain::Measurement,
    source::{DataSource, Sink},
};
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
};
pub struct ReplaySource {
    pub path: String,
}
impl DataSource for ReplaySource {
    fn run(self: Box<Self>, sink: &Sink) -> Result<()> {
        let mut reader = BufReader::new(
            File::open(&self.path).with_context(|| format!("open replay {}", self.path))?,
        );
        let mut ready = false;
        let mut line = String::new();
        let mut samples = Vec::with_capacity(800);
        let mut bytes = 0;
        while !sink.stopped() {
            line.clear();
            let next = (|| -> Result<Option<Measurement>> {
                // Limit every line before parsing, including a missing newline.
                let n = std::io::Read::by_ref(&mut reader)
                    .take(1_048_577)
                    .read_line(&mut line)?;
                anyhow::ensure!(n <= 1_048_576, "JSONL record exceeds 1 MiB");
                if n == 0 {
                    return Ok(None);
                }
                let measurement: Measurement =
                    serde_json::from_str(&line).context("decode replay JSONL")?;
                measurement.validate()?;
                Ok(Some(measurement))
            })();
            let m = match next {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(error) => {
                    sink.measurements(samples)?;
                    return Err(error);
                }
            };
            if !ready {
                sink.ready(m.device_id.to_string(), "replay", Vec::new())?;
                ready = true;
            }
            let size = std::mem::size_of::<(u32, Measurement)>() + m.heap_bytes();
            if !samples.is_empty() && bytes + size > 1_048_576 {
                sink.measurements(std::mem::replace(&mut samples, Vec::with_capacity(800)))?;
                bytes = 0;
            }
            samples.push((samples.len() as u32, m));
            bytes += size;
            if samples.len() >= 800 || bytes >= 1_048_576 {
                sink.measurements(std::mem::replace(&mut samples, Vec::with_capacity(800)))?;
                bytes = 0;
            }
        }
        sink.measurements(samples)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{runtime::Shared, source::Message};
    use std::{
        io::Write,
        sync::{atomic::AtomicBool, mpsc::sync_channel, Arc, Condvar, Mutex},
    };

    #[test]
    fn batches_replay_and_drains_valid_tail_before_bad_json() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for i in 0..1601 {
            let mut measurement = crate::recording::tests::batch(i, 1).samples.remove(0).1;
            measurement.status = format!("status-{i}").into();
            serde_json::to_writer(&mut file, &measurement).unwrap();
            writeln!(file).unwrap();
        }
        writeln!(file, "bad-json").unwrap();
        let (tx, rx) = sync_channel(8);
        let sink = Sink {
            tx,
            cancel: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(Mutex::new(Shared::default())),
            capacity: Arc::new((Mutex::new(()), Condvar::new())),
        };
        let error = Box::new(ReplaySource {
            path: file.path().to_str().unwrap().into(),
        })
        .run(&sink)
        .unwrap_err();
        assert!(error.to_string().contains("decode replay JSONL"));
        assert!(matches!(rx.try_recv().unwrap(), Message::Ready(_)));
        for (offset, count) in [(0, 800), (800, 800), (1600, 1)] {
            let Message::Batch(batch) = rx.try_recv().unwrap() else {
                panic!("expected batch")
            };
            assert_eq!(batch.samples.len(), count);
            for (index, measurement) in batch.samples {
                assert_eq!(&*measurement.status, format!("status-{}", offset + index));
            }
        }
        assert_eq!(sink.shared.lock().unwrap().accepted, 1601);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn string_payloads_trigger_byte_limit_before_sample_limit() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut measurement = crate::recording::tests::batch(0, 1).samples.remove(0).1;
        measurement.status = "s".repeat(600_000).into();
        for _ in 0..3 {
            serde_json::to_writer(&mut file, &measurement).unwrap();
            writeln!(file).unwrap();
        }
        let (tx, rx) = sync_channel(8);
        let sink = Sink {
            tx,
            cancel: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(Mutex::new(Shared::default())),
            capacity: Arc::new((Mutex::new(()), Condvar::new())),
        };
        Box::new(ReplaySource {
            path: file.path().to_str().unwrap().into(),
        })
        .run(&sink)
        .unwrap();
        assert!(matches!(rx.try_recv().unwrap(), Message::Ready(_)));
        for _ in 0..3 {
            let Message::Batch(batch) = rx.try_recv().unwrap() else {
                panic!("expected batch")
            };
            assert_eq!(batch.samples.len(), 1);
        }
        assert_eq!(sink.shared.lock().unwrap().accepted, 3);
    }
}
