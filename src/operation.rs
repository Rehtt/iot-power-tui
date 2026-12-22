//! Local capture lifecycle shared by TUI and GPUI.
use crate::{
    recording::Config,
    runtime::{Runtime, Shared},
    storage,
    viewmodel::{Finish, Progress, Totals},
    workspace::CaptureWorkspace,
    Args,
};
use anyhow::{Context, Result};
use std::{
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub enum OperationKind {
    Stop,
    Reconfigure(Config),
    CheckEmpty,
    Finish(Finish),
    Rotate { save: bool, name: String },
}

pub enum Event {
    Prompt(String),
    ConfirmExit,
    Exit,
    Failed(OperationKind, String),
}

struct Running {
    runtime: Runtime,
    workspace: CaptureWorkspace,
    warning: Option<String>,
}
struct Operation {
    kind: OperationKind,
    handle: Option<JoinHandle<(Running, Result<bool>)>>,
}
impl Drop for Operation {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Running {
    // A true result closes the application, including a verified empty exit.
    fn apply(&mut self, kind: &OperationKind, progress: &Mutex<Progress>) -> Result<bool> {
        self.runtime.stop();
        let save = match kind {
            OperationKind::Stop => return Ok(false),
            OperationKind::Reconfigure(_) => {
                self.runtime.ensure_saved()?;
                self.workspace
                    .next_segment(self.runtime.shared.lock().unwrap().session_id.is_some());
                return Ok(false);
            }
            OperationKind::CheckEmpty => {
                let state = self.runtime.shared.lock().unwrap();
                if state.accepted != 0 || state.invalid != 0 {
                    return Ok(false);
                }
                false
            }
            OperationKind::Rotate { save, .. } => *save,
            OperationKind::Finish(action) => *action == Finish::Save,
        };
        if save {
            self.runtime.ensure_saved()?;
            if self.runtime.shared.lock().unwrap().session_id.is_none()
                && !self.workspace.database.try_exists()?
            {
                self.workspace.skip_unopened_segment();
            }
            if let OperationKind::Rotate { name, .. } = kind {
                storage::update_session_name(&self.workspace.database, 1, name.trim())?;
            }
            progress.lock().unwrap().message = "保存暂存会话".into();
            self.warning = self.workspace.save(|done, total| {
                let mut p = progress.lock().unwrap();
                p.done = done;
                p.total = total;
            })?;
        } else {
            self.runtime.release_storage();
            self.workspace.discard()?;
        }
        Ok(matches!(
            kind,
            OperationKind::CheckEmpty | OperationKind::Finish(_)
        ))
    }
}

pub struct Capture {
    args: Args,
    running: Option<Running>,
    operation: Option<Operation>,
    pub shared: Arc<Mutex<Shared>>,
    pub progress: Arc<Mutex<Progress>>,
    pub config: Config,
    pub target: String,
    pub cache: String,
    pub rate: f64,
    rate_at: Instant,
    rate_count: u64,
    pending: Totals,
    pub total: Totals,
    pub saved: u64,
    pub warning: Option<String>,
}

impl Capture {
    pub fn new(args: &Args) -> Result<Self> {
        let workspace = CaptureWorkspace::new(&args.data_dir)?;
        let target = workspace.target.display().to_string();
        let cache = workspace.database.display().to_string();
        let config = args.config();
        let runtime = Runtime::start_config(args.source(), cache.clone(), config);
        Ok(Self {
            args: args.clone(),
            shared: runtime.shared.clone(),
            running: Some(Running {
                runtime,
                workspace,
                warning: None,
            }),
            operation: None,
            config,
            target,
            cache,
            rate: 0.,
            rate_at: Instant::now(),
            rate_count: 0,
            progress: Default::default(),
            pending: Totals::default(),
            total: Totals::default(),
            saved: 0,
            warning: None,
        })
    }
    pub fn busy(&self) -> bool {
        self.operation.is_some()
    }
    pub fn reset_metrics(&self) {
        if let Some(run) = &self.running {
            run.runtime.reset_metrics()
        }
    }
    pub fn current(&self, state: &Shared) -> Totals {
        let mut totals = self.pending.clone();
        totals.add(state);
        totals
    }
    pub fn empty(&self) -> bool {
        let s = self.shared.lock().unwrap();
        self.pending.accepted == 0 && self.pending.invalid == 0 && s.accepted == 0 && s.invalid == 0
    }
    pub fn begin(&mut self, kind: OperationKind) {
        let Some(mut run) = self.running.take() else {
            return;
        };
        if matches!(kind, OperationKind::CheckEmpty)
            && (self.pending.accepted != 0 || self.pending.invalid != 0)
        {
            self.running = Some(run);
            return;
        }
        let progress = self.progress.clone();
        *progress.lock().unwrap() = Progress {
            message: "停止采集并暂存剩余数据".into(),
            ..Default::default()
        };
        let worker_kind = kind.clone();
        let handle = std::thread::spawn(move || {
            let result = run.apply(&worker_kind, &progress);
            (run, result)
        });
        self.operation = Some(Operation {
            kind,
            handle: Some(handle),
        });
    }

    pub fn poll(&mut self) -> Result<Option<Event>> {
        let elapsed = self.rate_at.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let received = self.shared.lock().unwrap().received;
            self.rate = received.saturating_sub(self.rate_count) as f64 / elapsed.as_secs_f64();
            self.rate_count = received;
            self.rate_at = Instant::now();
        }
        if !self
            .operation
            .as_ref()
            .is_some_and(|job| job.handle.as_ref().unwrap().is_finished())
        {
            return Ok(None);
        }
        let mut job = self.operation.take().unwrap();
        let (mut run, result) = job
            .handle
            .take()
            .unwrap()
            .join()
            .map_err(|_| anyhow::anyhow!("后台线程异常，暂存位置 {}", self.cache))?;
        let exit = match result {
            Err(e) => {
                self.running = Some(run);
                return Ok(Some(Event::Failed(
                    job.kind.clone(),
                    format!("操作失败：{e:#}。可重试。"),
                )));
            }
            Ok(exit) => exit,
        };
        if run.warning.is_some() {
            self.warning = run.warning.take();
        }
        let event = match &job.kind {
            OperationKind::Stop => Some(Event::Prompt(
                run.workspace
                    .suggested_name()
                    .unwrap_or_else(|_| "未命名会话".into()),
            )),
            OperationKind::CheckEmpty if !exit => Some(Event::ConfirmExit),
            kind => {
                let s = self.shared.lock().unwrap();
                self.pending.add(&s);
                self.total.add(&s);
                drop(s);
                if matches!(
                    kind,
                    OperationKind::Finish(Finish::Save) | OperationKind::Rotate { save: true, .. }
                ) {
                    self.saved += self.pending.staged;
                }
                if exit {
                    return Ok(Some(Event::Exit));
                }
                if let OperationKind::Reconfigure(next) = kind {
                    self.config = *next;
                } else {
                    self.pending = Totals::default();
                    run.workspace = CaptureWorkspace::new(&self.target)
                        .context("上一批已处理，创建新暂存目录失败")?;
                }
                self.cache = run.workspace.database.display().to_string();
                run.runtime =
                    Runtime::start_config(self.args.source(), self.cache.clone(), self.config);
                self.shared = run.runtime.shared.clone();
                self.rate_at = Instant::now();
                self.rate_count = 0;
                self.rate = 0.;
                None
            }
        };
        self.running = Some(run);
        Ok(event)
    }
}
