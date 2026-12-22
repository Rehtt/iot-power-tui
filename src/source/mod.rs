use crate::{
    domain::Measurement,
    runtime::{Shared, State},
};
use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{SyncSender, TrySendError},
    Arc, Condvar, Mutex,
};

pub mod mock;
pub mod replay;
pub mod serial;
pub mod usb;

#[derive(Clone)]
pub struct Batch {
    pub frame: Vec<u8>,
    pub packet_id: Option<u32>,
    pub received: DateTime<Utc>,
    pub samples: Vec<(u32, Measurement)>,
    pub gaps: u64,
    pub invalid: u64,
    pub usb: Option<crate::protocol::UsbFrameInfo>,
}
/// USB samples carry numeric values only; metadata belongs to their packet.
#[derive(Clone, Copy, Debug)]
pub struct UsbSample {
    pub index: u32,
    pub voltage_v: f64,
    pub current_a: f64,
    pub energy_wh: f64,
}
impl UsbSample {
    pub fn update_measurement(
        &self,
        first_timestamp: DateTime<Utc>,
        measurement: &mut Measurement,
    ) {
        measurement.timestamp = first_timestamp
            + chrono::TimeDelta::microseconds(i64::from(self.index) * crate::protocol::SAMPLE_US);
        measurement.voltage_v = self.voltage_v;
        measurement.current_a = self.current_a;
        measurement.power_w = self.voltage_v * self.current_a;
        measurement.energy_wh = self.energy_wh;
    }
    pub fn measurement(
        &self,
        first_timestamp: DateTime<Utc>,
        device_id: Arc<str>,
        status: Arc<str>,
    ) -> Measurement {
        let mut measurement = Measurement {
            timestamp: first_timestamp,
            device_id,
            voltage_v: 0.0,
            current_a: 0.0,
            power_w: 0.0,
            energy_wh: 0.0,
            status,
            raw: Vec::new(),
        };
        self.update_measurement(first_timestamp, &mut measurement);
        measurement
    }
}

#[derive(Clone)]
pub struct UsbBatch {
    pub frame: Vec<u8>,
    pub packet_id: u32,
    pub received: DateTime<Utc>,
    pub samples: Vec<UsbSample>,
    pub device_id: Arc<str>,
    pub status: Arc<str>,
    pub gaps: u64,
    pub invalid: u64,
    pub usb: crate::protocol::UsbFrameInfo,
}
impl UsbBatch {
    pub fn into_batch(self) -> Batch {
        let samples = self
            .samples
            .iter()
            .map(|sample| {
                (
                    sample.index,
                    sample.measurement(
                        self.usb.first_timestamp,
                        Arc::clone(&self.device_id),
                        Arc::clone(&self.status),
                    ),
                )
            })
            .collect();
        Batch {
            frame: self.frame,
            packet_id: Some(self.packet_id),
            received: self.received,
            samples,
            gaps: self.gaps,
            invalid: self.invalid,
            usb: Some(self.usb),
        }
    }
}

#[derive(Clone)]
pub struct SessionInfo {
    pub device: String,
    pub transport: &'static str,
    pub calibration: Vec<u8>,
    pub received: DateTime<Utc>,
    pub name: Option<String>,
}
pub enum Message {
    Ready(SessionInfo),
    Batch(Batch),
    Usb(UsbBatch),
    Snapshot(crate::runtime::SnapshotReply),
    End,
}
pub struct Sink {
    pub tx: SyncSender<Message>,
    pub cancel: Arc<AtomicBool>,
    pub shared: Arc<Mutex<Shared>>,
    pub capacity: Arc<(Mutex<()>, Condvar)>,
}
impl Sink {
    pub fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    pub fn state(&self, state: State) {
        let mut s = self.shared.lock().unwrap();
        if s.error.is_none() {
            s.state = state;
        }
    }
    pub fn ready(
        &self,
        device: String,
        transport: &'static str,
        calibration: Vec<u8>,
    ) -> Result<()> {
        self.shared.lock().unwrap().device = Some(device.clone());
        self.send(Message::Ready(SessionInfo {
            device,
            transport,
            calibration,
            received: Utc::now(),
            name: None,
        }))?;
        self.state(State::Capturing);
        Ok(())
    }
    fn send(&self, message: Message) -> Result<()> {
        match self.tx.try_send(message) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(message)) => {
                let dropped = match message {
                    Message::Batch(batch) => batch.samples.len(),
                    Message::Usb(batch) => batch.samples.len(),
                    _ => 0,
                };
                self.shared.lock().unwrap().dropped += dropped as u64;
                bail!("acquisition queue full; capture stopped (data loss)")
            }
            Err(TrySendError::Disconnected(_)) => bail!("database writer disconnected"),
        }
    }
    pub fn batch(&self, batch: Batch) -> Result<()> {
        let n = batch.samples.len() as u64;
        {
            let mut s = self.shared.lock().unwrap();
            s.received += n;
            s.gaps += batch.gaps;
            s.invalid += batch.invalid;
        }
        self.send(Message::Batch(batch))?;
        self.shared.lock().unwrap().accepted += n;
        Ok(())
    }
    pub fn usb(&self, batch: UsbBatch) -> Result<()> {
        let count = batch.samples.len() as u64;
        {
            let mut state = self.shared.lock().unwrap();
            state.received += count;
            state.gaps += batch.gaps;
            state.invalid += batch.invalid;
        }
        self.send(Message::Usb(batch))?;
        self.shared.lock().unwrap().accepted += count;
        Ok(())
    }
    pub fn measurement(&self, m: Measurement) -> Result<()> {
        self.measurements(vec![(0, m)])
    }
    /// Replay and JSONL sources can wait for bounded ingress without dropping samples.
    pub fn measurements(&self, samples: Vec<(u32, Measurement)>) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        for (_, measurement) in &samples {
            measurement.validate()?;
        }
        let count = samples.len() as u64;
        let mut message = Message::Batch(Batch {
            frame: Vec::new(),
            packet_id: None,
            received: Utc::now(),
            samples,
            gaps: 0,
            invalid: 0,
            usb: None,
        });
        let (lock, available) = &*self.capacity;
        let mut guard = lock.lock().unwrap();
        while !self.stopped() {
            match self.tx.try_send(message) {
                Ok(()) => {
                    drop(guard);
                    let mut s = self.shared.lock().unwrap();
                    s.received += count;
                    s.accepted += count;
                    return Ok(());
                }
                Err(TrySendError::Full(returned)) => {
                    message = returned;
                    guard = available
                        .wait_timeout(guard, std::time::Duration::from_millis(20))
                        .unwrap()
                        .0;
                }
                Err(TrySendError::Disconnected(_)) => bail!("database writer disconnected"),
            }
        }
        Ok(())
    }
}
pub trait DataSource: Send + 'static {
    fn run(self: Box<Self>, sink: &Sink) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn cancellation_wakes_a_full_replay_queue() {
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        tx.send(Message::End).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let capacity = Arc::new((Mutex::new(()), Condvar::new()));
        let sink = Sink {
            tx,
            cancel: cancel.clone(),
            shared: Arc::new(Mutex::new(Shared::default())),
            capacity: capacity.clone(),
        };
        let worker = std::thread::spawn(move || {
            sink.measurement(crate::recording::tests::batch(0, 1).samples.remove(0).1)
                .unwrap();
            assert_eq!(sink.shared.lock().unwrap().accepted, 0);
        });
        std::thread::sleep(Duration::from_millis(10));
        let started = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        capacity.1.notify_all();
        worker.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
