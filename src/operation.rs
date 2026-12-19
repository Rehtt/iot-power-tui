//! Long-running capture operations shared by the terminal and GPUI frontends.
use crate::{recording, runtime::Runtime, storage, viewmodel::Finish, workspace::CaptureWorkspace};
use anyhow::Result;
use std::{
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

#[derive(Clone)]
pub enum OperationKind {
    Stop,
    Reconfigure(recording::Config),
    CheckEmpty,
    Finish(Finish),
    Rotate { save: bool, name: String },
}

pub struct Completion {
    pub exit: bool,
    pub saved: bool,
    pub warning: Option<String>,
}

pub struct Operation {
    pub handle: Option<JoinHandle<(Runtime, CaptureWorkspace, Result<Completion>)>>,
    pub kind: OperationKind,
}
impl Drop for Operation {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn begin_operation(
    mut runtime: Runtime,
    mut workspace: CaptureWorkspace,
    kind: OperationKind,
    progress: Arc<Mutex<crate::viewmodel::Progress>>,
) -> Operation {
    let thread_kind = kind.clone();
    let handle = std::thread::spawn(move || {
        *progress.lock().unwrap() = crate::viewmodel::Progress {
            message: "停止采集并暂存剩余数据".into(),
            ..Default::default()
        };
        runtime.stop();
        let result = (|| -> Result<Completion> {
            match thread_kind {
                OperationKind::Rotate { save, name } => {
                    if save {
                        runtime.ensure_saved()?;
                        let conn = crate::network::read_database(&workspace.database)?;
                        let id: i64 = conn.query_row(
                            "SELECT id FROM sessions ORDER BY id DESC LIMIT 1",
                            [],
                            |r| r.get(0),
                        )?;
                        storage::update_staging_session_name(&workspace.database, id, &name)?;
                        progress.lock().unwrap().message = "保存旧会话到目标数据库".into();
                        workspace.save(|done, total| {
                            let mut p = progress.lock().unwrap();
                            p.done = done;
                            p.total = total;
                        })?;
                    } else {
                        progress.lock().unwrap().message = "丢弃旧会话数据".into();
                        workspace.discard()?;
                    }
                    Ok(Completion {
                        exit: false,
                        saved: save,
                        warning: None,
                    })
                }
                OperationKind::Reconfigure(_) => {
                    runtime.ensure_saved()?;
                    Ok(Completion {
                        exit: false,
                        saved: false,
                        warning: None,
                    })
                }
                OperationKind::Stop => Ok(Completion {
                    exit: false,
                    saved: false,
                    warning: None,
                }),
                OperationKind::CheckEmpty => {
                    let empty = runtime.shared.lock().unwrap().accepted == 0;
                    if empty {
                        workspace.discard()?;
                    }
                    Ok(Completion {
                        exit: empty,
                        saved: false,
                        warning: None,
                    })
                }
                OperationKind::Finish(Finish::Save) => {
                    runtime.ensure_saved()?;
                    progress.lock().unwrap().message = "保存到目标数据库".into();
                    let warning = workspace.save(|done, total| {
                        let mut p = progress.lock().unwrap();
                        p.done = done;
                        p.total = total;
                    })?;
                    Ok(Completion {
                        exit: true,
                        saved: true,
                        warning,
                    })
                }
                OperationKind::Finish(Finish::Discard) => {
                    progress.lock().unwrap().message = "清理本次临时数据".into();
                    workspace.discard()?;
                    Ok(Completion {
                        exit: true,
                        saved: false,
                        warning: None,
                    })
                }
            }
        })();
        (runtime, workspace, result)
    });
    Operation {
        handle: Some(handle),
        kind,
    }
}
