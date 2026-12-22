//! Read-only, bounded history queries shared by local and remote viewers.
use anyhow::{ensure, Context, Result};
use ratatui::symbols::Marker;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Query {
    pub from: Option<String>,
    pub to: Option<String>,
    pub points: Option<usize>,
}
impl Query {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=2000).contains(&self.points.unwrap_or(600)),
            "points must be 1..2000"
        );
        let a = self.from.as_deref().map(time).transpose()?;
        let b = self.to.as_deref().map(time).transpose()?;
        ensure!(
            !matches!((a,b), (Some(a),Some(b)) if a>b),
            "from must not exceed to"
        );
        Ok(())
    }
}
fn time(s: &str) -> Result<i64> {
    Ok(chrono::DateTime::parse_from_rfc3339(s)
        .context("invalid RFC3339 time")?
        .timestamp_micros())
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Point {
    pub ts: String,
    pub voltage_v: f64,
    pub current_a: f64,
    pub power_w: f64,
    pub samples: u64,
    pub min: [f64; 3],
    pub max: [f64; 3],
    pub break_before: bool,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Statistics {
    pub average_voltage_v: f64,
    pub maximum_voltage_v: f64,
    pub average_current_a: f64,
    pub maximum_current_a: f64,
    pub average_power_w: f64,
    pub maximum_power_w: f64,
    pub duration_secs: f64,
    pub energy_wh: f64,
    pub samples: u64,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Response {
    pub from: Option<String>,
    pub to: Option<String>,
    pub points: Vec<Point>,
    #[serde(default)]
    pub statistics: Statistics,
}
pub fn read(path: &Path, id: i64, query: &Query, cancel: &AtomicBool) -> Result<Response> {
    query.validate()?;
    ensure!(id == 1, "session not found");
    ensure!(!cancel.load(Ordering::Relaxed), "history query cancelled");
    let conn = crate::storage::read_connection(path)?;
    conn.execute_batch("BEGIN")?;
    let (first, last): (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT first_us,last_us FROM sessions WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("session not found")?;
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(Response {
            from: None,
            to: None,
            points: Vec::new(),
            statistics: Statistics::default(),
        });
    };
    let start = query
        .from
        .as_deref()
        .map(time)
        .transpose()?
        .unwrap_or(first);
    let end = query.to.as_deref().map(time).transpose()?.unwrap_or(last);
    let span = end as i128 - start as i128;
    let capacity = query.points.unwrap_or(600);
    let mut buckets = BTreeMap::<usize, Point>::new();
    let mut previous = None::<i64>;
    let mut stats = Statistics {
        duration_secs: end.saturating_sub(start) as f64 / 1e6,
        maximum_voltage_v: f64::NEG_INFINITY,
        maximum_current_a: f64::NEG_INFINITY,
        maximum_power_w: f64::NEG_INFINITY,
        ..Statistics::default()
    };
    crate::storage::visit_history(
        &conn,
        crate::storage::HistoryRange {
            start,
            end,
            points: capacity,
        },
        cancel,
        |record| {
            let index = (((record.start_us as i128 - start as i128) * capacity as i128
                / (span + 1).max(1)) as usize)
                .min(capacity - 1);
            let gap = record.break_before
                || previous.is_some_and(|value| {
                    record.start_us < value || record.start_us.saturating_sub(value) > 100_000
                });
            previous = Some(record.end_us);
            let m = record.measurement;
            let values = [m.voltage_v, m.current_a, m.power_w];
            let count = record.samples;
            stats.samples += count;
            stats.average_voltage_v += values[0] * count as f64;
            stats.average_current_a += values[1] * count as f64;
            stats.average_power_w += values[2] * count as f64;
            stats.maximum_voltage_v = stats.maximum_voltage_v.max(record.max[0]);
            stats.maximum_current_a = stats.maximum_current_a.max(record.max[1]);
            stats.maximum_power_w = stats.maximum_power_w.max(record.max[2]);
            stats.energy_wh += m.energy_wh - record.energy_before_wh;
            if let Some(point) = buckets.get_mut(&index) {
                let total = point.samples + count;
                point.voltage_v += (values[0] - point.voltage_v) * count as f64 / total as f64;
                point.current_a += (values[1] - point.current_a) * count as f64 / total as f64;
                point.power_w += (values[2] - point.power_w) * count as f64 / total as f64;
                point.samples = total;
                for i in 0..3 {
                    point.min[i] = point.min[i].min(record.min[i]);
                    point.max[i] = point.max[i].max(record.max[i]);
                }
                point.break_before |= gap;
            } else {
                buckets.insert(
                    index,
                    Point {
                        ts: m
                            .timestamp
                            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                        voltage_v: values[0],
                        current_a: values[1],
                        power_w: values[2],
                        samples: count,
                        min: record.min,
                        max: record.max,
                        break_before: gap,
                    },
                );
            }
            Ok(())
        },
    )?;
    if stats.samples > 0 {
        let count = stats.samples as f64;
        stats.average_voltage_v /= count;
        stats.average_current_a /= count;
        stats.average_power_w /= count;
    } else {
        stats.maximum_voltage_v = 0.0;
        stats.maximum_current_a = 0.0;
        stats.maximum_power_w = 0.0;
    }
    let stamp = |value| {
        chrono::DateTime::from_timestamp_micros(value)
            .context("historical time is out of range")
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
    };
    Ok(Response {
        from: Some(stamp(start)?),
        to: Some(stamp(end)?),
        points: buckets.into_values().collect(),
        statistics: stats,
    })
}

pub fn render(f: &mut ratatui::Frame<'_>, response: &Response, metric: usize) {
    use ratatui::{
        prelude::*,
        widgets::{Axis, Block, Borders, Chart, Clear, Dataset, GraphType, Paragraph},
    };
    let area = f.area();
    f.render_widget(Clear, area);
    let rows = Layout::vertical([Constraint::Min(4), Constraint::Length(5)]).split(area);
    let mut groups: Vec<Vec<(f64, f64)>> = vec![vec![]];
    let mut low = vec![];
    let mut high = vec![];
    let origin = response
        .from
        .as_deref()
        .and_then(|s| time(s).ok())
        .unwrap_or(0);
    let end = response
        .to
        .as_deref()
        .and_then(|s| time(s).ok())
        .unwrap_or(origin + 1);
    let mut bounds = [f64::INFINITY, f64::NEG_INFINITY];
    for p in &response.points {
        let x = (time(&p.ts).unwrap_or(origin) - origin) as f64 / 1e6;
        if p.break_before && !groups.last().unwrap().is_empty() {
            groups.push(vec![]);
        }
        let value = [p.voltage_v, p.current_a, p.power_w][metric];
        groups.last_mut().unwrap().push((x, value));
        low.push((x, p.min[metric]));
        high.push((x, p.max[metric]));
        bounds[0] = bounds[0].min(p.min[metric]);
        bounds[1] = bounds[1].max(p.max[metric]);
    }
    if !bounds[0].is_finite() {
        bounds = [0., 1.];
    }
    let pad = ((bounds[1] - bounds[0]) * 0.05)
        .max(bounds[0].abs() * 0.01)
        .max(1e-9);
    bounds = [bounds[0] - pad, bounds[1] + pad];
    let mut sets: Vec<_> = groups
        .iter()
        .map(|g| {
            Dataset::default()
                .data(g)
                .graph_type(GraphType::Line)
                .marker(Marker::Braille)
                .style(Color::Yellow)
        })
        .collect();
    sets.push(
        Dataset::default()
            .data(&low)
            .style(Color::LightBlue)
            .marker(Marker::Braille),
    );
    sets.push(
        Dataset::default()
            .data(&high)
            .style(Color::LightBlue)
            .marker(Marker::Braille),
    );
    let unit = ["V", "A", "W"][metric];
    let seconds = ((end - origin) as f64 / 1e6).max(1e-6);
    let xlabels =
        [0., seconds * 0.25, seconds * 0.5, seconds * 0.75, seconds].map(|v| format!("{v:.2}s"));
    let ylabels = [0., 0.25, 0.5, 0.75, 1.]
        .map(|v| format!("{:.4}", bounds[0] + (bounds[1] - bounds[0]) * v));
    f.render_widget(
        Chart::new(sets)
            .block(Block::default().borders(Borders::ALL).title(format!(
                "历史会话 · {} · {} 桶",
                unit,
                response.points.len()
            )))
            .x_axis(
                Axis::default()
                    .bounds([0., seconds])
                    .labels(xlabels)
                    .title("相对时间"),
            )
            .y_axis(Axis::default().bounds(bounds).labels(ylabels).title(unit)),
        rows[0],
    );
    let s = &response.statistics;
    f.render_widget(Paragraph::new(format!("{} — {}\n平均电压 {:.4} V · 最高电压 {:.4} V · 平均电流 {:.4} A · 最高电流 {:.4} A\n平均功率 {:.4} W · 最高功率 {:.4} W · 总时长 {:.3} s · 总计电能 {:.6} Wh\n1/2/3 指标 · [/] 缩放 · ←/→ 移动 · Home 全部 · Esc 返回 · r 刷新",response.from.as_deref().unwrap_or("空会话"),response.to.as_deref().unwrap_or(""),s.average_voltage_v,s.maximum_voltage_v,s.average_current_a,s.maximum_current_a,s.average_power_w,s.maximum_power_w,s.duration_secs,s.energy_wh)),rows[1]);
}

/// A local browser owns only its terminal event loop; capture workers keep running.
pub fn browse(paths: Vec<std::path::PathBuf>) -> Result<()> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind};
    use ratatui::{
        backend::CrosstermBackend,
        widgets::{Block, Borders, Paragraph},
        Terminal,
    };
    let _guard = crate::TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    let mut rows = Vec::new();
    let mut notice = String::new();
    for root in paths {
        let files = crate::workspace::list_files(&root)?;
        for path in files {
            match crate::storage::session_metadata(&path) {
                Ok(metadata) => {
                    let label = if metadata.name.is_empty() {
                        crate::storage::time_range_name(
                            &metadata.started_at,
                            metadata
                                .ended_at
                                .as_deref()
                                .unwrap_or("采集中，仅已落盘数据"),
                        )
                    } else {
                        metadata.name
                    };
                    rows.push((path, 1_i64, label, metadata.saved));
                }
                Err(error) => notice = format!("{}: {error:#}", path.display()),
            }
        }
    }
    let mut selection = 0usize;
    let mut delete_prompt: Option<crate::ui::DeletePrompt> = None;
    let mut delete_target: Option<(std::path::PathBuf, i64, String, u64)> = None;
    let mut delete_task: Option<std::thread::JoinHandle<Result<()>>> = None;
    let mut metric = 1;
    let mut response = None::<Response>;
    let mut task: Option<std::thread::JoinHandle<Result<Response>>> = None;
    let mut cancel = std::sync::Arc::new(AtomicBool::new(false));
    loop {
        if task.as_ref().is_some_and(|h| h.is_finished()) {
            match task.take().unwrap().join() {
                Ok(Ok(value)) => {
                    response = Some(value);
                    notice.clear();
                }
                Ok(Err(e)) => notice = format!("{e:#}"),
                Err(_) => notice = "历史查询线程失败".into(),
            }
        }
        if delete_task.as_ref().is_some_and(|h| h.is_finished()) {
            let target = delete_target.clone();
            let result = delete_task
                .take()
                .unwrap()
                .join()
                .map_err(|_| anyhow::anyhow!("删除线程失败"))?;
            match result {
                Ok(()) => {
                    if let Some((path, _, _, _)) = target {
                        rows.retain(|row| row.0 != path);
                        selection = selection.min(rows.len().saturating_sub(1));
                    }
                    delete_prompt = None;
                    delete_target = None;
                    notice = "删除成功，历史列表已更新".into();
                }
                Err(e) => {
                    notice = format!("删除失败：{e:#}");
                    if let Some(prompt) = delete_prompt.as_mut() {
                        prompt.busy = false;
                        prompt.error = Some(notice.clone());
                    }
                }
            }
        }
        terminal.draw(|f| {
            if let Some(data) = &response {
                render(f, data, metric);
            } else {
                let visible = f.area().height.saturating_sub(5) as usize;
                let offset = selection.saturating_sub(visible.saturating_sub(1));
                let mut text = format!("↑/↓ 选择 Enter 查看 Delete 删除 Esc 返回 · {}\n", notice);
                for (index, (path, _, label, count)) in
                    rows.iter().enumerate().skip(offset).take(visible)
                {
                    text.push_str(&format!(
                        "{} #{} {} · {} 条记录 [{}]\n",
                        if index == selection { ">" } else { " " },
                        path.file_stem().unwrap_or_default().to_string_lossy(),
                        label,
                        count,
                        path.display()
                    ));
                }
                f.render_widget(
                    Paragraph::new(text)
                        .block(Block::default().borders(Borders::ALL).title("历史会话")),
                    f.area(),
                );
            }
            if let (Some(prompt), Some((path, _, name, count))) = (&delete_prompt, &delete_target) {
                prompt.render(
                    f,
                    path.file_stem().unwrap_or_default().to_string_lossy(),
                    name,
                    *count,
                );
            }
        })?;
        if !event::poll(std::time::Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if task.is_none() && delete_task.is_none() {
            if let Some(query) = response.as_ref().and_then(|r| navigate(r, key.code)) {
                if let Some((path, id, _, _)) = rows.get(selection) {
                    let (path, id) = (path.clone(), *id);
                    cancel = std::sync::Arc::new(AtomicBool::new(false));
                    let token = cancel.clone();
                    task = Some(std::thread::spawn(move || read(&path, id, &query, &token)));
                }
                continue;
            }
        }
        if let Some(prompt) = delete_prompt.as_mut() {
            if let Some(action) = prompt.key(key) {
                match action {
                    crate::ui::DeleteChoice::Cancel => {
                        delete_prompt = None;
                        delete_target = None;
                    }
                    crate::ui::DeleteChoice::Confirm => {
                        if let Some((path, id, _, _)) = delete_target.clone() {
                            prompt.busy = true;
                            notice = format!(
                                "正在删除会话 {}…",
                                path.file_stem().unwrap_or_default().to_string_lossy()
                            );
                            delete_task = Some(std::thread::spawn(move || {
                                crate::storage::delete_session(&path, id)
                            }));
                        }
                    }
                }
            }
            continue;
        }
        match key.code {
            KeyCode::Delete if response.is_none() => {
                if let Some(row) = rows.get(selection) {
                    if row
                        .0
                        .parent()
                        .and_then(Path::parent)
                        .and_then(Path::file_name)
                        .is_some_and(|name| name == "pending")
                    {
                        notice = "暂存会话请使用恢复命令整体保存或丢弃".into();
                        continue;
                    }
                    delete_target = Some(row.clone());
                    delete_prompt = Some(crate::ui::DeletePrompt::new());
                }
            }
            KeyCode::Esc => {
                cancel.store(true, Ordering::Relaxed);
                // Wait only for the cancelled read worker; it checks cancellation per row.
                if let Some(h) = task.take() {
                    let _ = h.join();
                }
                if response.take().is_none() {
                    break;
                }
            }
            KeyCode::Char('q') => {
                cancel.store(true, Ordering::Relaxed);
                break;
            }
            KeyCode::Up if response.is_none() => selection = selection.saturating_sub(1),
            KeyCode::Down if response.is_none() => {
                selection = (selection + 1).min(rows.len().saturating_sub(1))
            }
            KeyCode::Char(c @ '1'..='3') => metric = c as usize - '1' as usize,
            KeyCode::Enter | KeyCode::Char('r') if task.is_none() => {
                if let Some((path, id, _, _)) = rows.get(selection) {
                    let (path, id) = (path.clone(), *id);
                    cancel = std::sync::Arc::new(AtomicBool::new(false));
                    let token = cancel.clone();
                    notice = "读取历史中…".into();
                    task = Some(std::thread::spawn(move || {
                        read(&path, id, &Query::default(), &token)
                    }));
                }
            }
            _ => {}
        }
    }
    cancel.store(true, Ordering::Relaxed);
    if let Some(h) = task {
        let _ = h.join();
    }
    Ok(())
}

pub fn navigate(response: &Response, key: crossterm::event::KeyCode) -> Option<Query> {
    use crossterm::event::KeyCode;
    if key == KeyCode::Home {
        return Some(Query::default());
    }
    let (mut a, mut b) = (
        time(response.from.as_deref()?).ok()?,
        time(response.to.as_deref()?).ok()?,
    );
    let span = (b - a).max(2);
    match key {
        KeyCode::Char('[') => {
            a += span / 4;
            b -= span / 4;
        }
        KeyCode::Char(']') => {
            a = a.saturating_sub(span / 2);
            b = b.saturating_add(span / 2);
        }
        KeyCode::Left => {
            a = a.saturating_sub(span / 2);
            b = b.saturating_sub(span / 2);
        }
        KeyCode::Right => {
            a = a.saturating_add(span / 2);
            b = b.saturating_add(span / 2);
        }
        KeyCode::Char('r') => {}
        _ => return None,
    }
    Some(Query {
        from: Some(chrono::DateTime::from_timestamp_micros(a)?.to_rfc3339()),
        to: Some(chrono::DateTime::from_timestamp_micros(b)?.to_rfc3339()),
        points: Some(600),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::Measurement,
        protocol::{
            tests::{packet, status},
            Calibration, Decoder,
        },
        recording::{Config, RecordedBatch, Resampler},
        source::{Batch, SessionInfo},
        storage::Store,
    };
    fn info() -> SessionInfo {
        SessionInfo {
            device: "synthetic".into(),
            transport: "usb-cc",
            calibration: status(),
            received: chrono::DateTime::from_timestamp_micros(1_700_000_000_000_000).unwrap(),
            name: None,
        }
    }
    #[test]
    fn integer_ranges_preserve_first_point_negative_energy_and_timestamp_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let mut info = info();
        info.transport = "jsonl";
        let start = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        let samples = (0..3)
            .map(|index| {
                (
                    index,
                    Measurement {
                        timestamp: start + chrono::TimeDelta::microseconds(index as i64 * 100),
                        device_id: "generic".into(),
                        voltage_v: 1.0,
                        current_a: -1.0,
                        power_w: -1.0,
                        energy_wh: -(index as f64 + 1.0),
                        status: "valid".into(),
                        raw: vec![],
                    },
                )
            })
            .collect();
        store
            .insert_batches(&[Batch {
                frame: vec![],
                packet_id: None,
                received: start,
                samples,
                gaps: 0,
                invalid: 0,
                usb: None,
            }])
            .unwrap();
        let cancel = AtomicBool::new(false);
        let full = read(
            &path,
            1,
            &Query {
                points: Some(1),
                ..Default::default()
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(full.statistics.samples, 3);
        assert_eq!(full.statistics.energy_wh, -3.0);
        assert_eq!(full.points[0].voltage_v, 1.0);
        let range = Query {
            from: Some("2026-01-01T01:00:00.0001+01:00".into()),
            to: Some("2026-01-01T00:00:00.000200Z".into()),
            points: Some(2),
        };
        let narrow = read(&path, 1, &range, &cancel).unwrap();
        assert_eq!(narrow.statistics.samples, 2);
        assert_eq!(narrow.statistics.energy_wh, -2.0);
        assert!(read(&path, 2, &Query::default(), &cancel).is_err());
        assert!(read(&path, 1, &Query::default(), &AtomicBool::new(true)).is_err());
    }
    #[test]
    fn native_history_uses_summaries_and_decodes_boundary_frames_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let info = info();
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        let mut expected = Vec::new();
        for id in [u32::MAX, 1] {
            let mut raw = packet(id);
            raw[6 + 3 * 4..8 + 3 * 4].copy_from_slice(&100_u16.to_le_bytes());
            let batch = decoder.decode(raw, info.received).unwrap();
            expected.extend(batch.samples.iter().map(|(_, value)| value.clone()));
            store.insert_batches(&[batch]).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let full = read(
            &path,
            1,
            &Query {
                points: Some(1),
                ..Default::default()
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(full.statistics.samples, 1600);
        assert!((full.statistics.energy_wh - expected.last().unwrap().energy_wh).abs() < 1e-15);
        assert_eq!(full.points.len(), 1);
        assert!(full.points[0].break_before);
        assert_eq!(full.statistics.maximum_voltage_v, expected[3].voltage_v);
        let range = Query {
            from: Some(expected[4].timestamp.to_rfc3339()),
            to: Some(expected[9].timestamp.to_rfc3339()),
            points: Some(2),
        };
        let narrow = read(&path, 1, &range, &cancel).unwrap();
        assert_eq!(narrow.statistics.samples, 6);
        assert_eq!(narrow.statistics.maximum_voltage_v, expected[4].voltage_v);
        let expected_energy = expected[9].energy_wh - expected[3].energy_wh;
        assert!((narrow.statistics.energy_wh - expected_energy).abs() < 1e-15);
        let c = crate::storage::read_connection(&path).unwrap();
        let plan:String=c.query_row("EXPLAIN QUERY PLAN SELECT id FROM frames WHERE native=1 AND start_us>=?1 AND start_us<=?2 AND end_us>=?3",rusqlite::params![0_i64,1_i64,0_i64],|row|row.get(3)).unwrap();
        assert!(plan.contains("frames_time"), "{plan}");
    }
    #[test]
    fn aggregate_history_preserves_extrema_counts_and_packet_gap_breaks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let info = info();
        let mut store = Store::open_config(
            path.to_str().unwrap(),
            &info,
            Config {
                sample_rate_hz: 100,
                ..Config::default()
            },
        )
        .unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        let mut sampler = Resampler::new(100);
        let mut last_energy = 0.0;
        for id in [0, 2] {
            let batch = decoder.decode(packet(id), info.received).unwrap();
            last_energy = batch.samples.last().unwrap().1.energy_wh;
            store.insert_recorded(&[sampler.process(batch)]).unwrap();
        }
        if let Some(record) = sampler.finish() {
            store
                .insert_recorded(&[RecordedBatch {
                    records: vec![record],
                    ..Default::default()
                }])
                .unwrap();
        }
        let full = read(
            &path,
            1,
            &Query {
                points: Some(50),
                ..Default::default()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(full.statistics.samples, 1600);
        assert!(full.points.iter().any(|point| point.break_before));
        assert!((full.statistics.energy_wh - last_energy).abs() < 1e-15);
        assert_eq!(
            full.statistics.average_voltage_v,
            full.statistics.maximum_voltage_v
        );
    }
    #[test]
    fn invalid_samples_keep_original_indexes_and_do_not_gain_energy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.db");
        let info = info();
        let mut store = Store::open(path.to_str().unwrap(), &info).unwrap();
        let mut decoder = Decoder::new(
            Calibration::parse(&info.calibration).unwrap(),
            info.device.clone(),
        );
        let mut raw = packet(0);
        raw[8 + 3 * 4..10 + 3 * 4].copy_from_slice(&0_u16.to_le_bytes());
        let batch = decoder.decode(raw, info.received).unwrap();
        let expected = batch.samples.last().unwrap().1.energy_wh;
        assert_eq!(batch.invalid, 1);
        store.insert_batches(&[batch]).unwrap();
        let full = read(
            &path,
            1,
            &Query {
                points: Some(1),
                ..Default::default()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(full.statistics.samples, 799);
        assert!(full.points[0].break_before);
        assert!((full.statistics.energy_wh - expected).abs() < 1e-15);
    }
}
