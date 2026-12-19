//! GPUI dashboard for local capture: metrics, trend chart and save/discard flows.
use std::{
    ops::Range,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use gpui::prelude::*;
use gpui::{
    canvas, div, px, rgb, rgba, App, Bounds, ClickEvent, Context, CursorStyle, ElementInputHandler,
    EntityInputHandler, FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, Pixels,
    Point, Render, UTF16Selection, Window,
};

use super::chart;
use crate::{
    operation::{begin_operation, Operation, OperationKind},
    recording::{self, Config},
    runtime::{Runtime, Shared, State},
    viewmodel::{state_label, validate_session_name, Finish, Progress, StateTone, Totals, UiState},
    workspace::CaptureWorkspace,
    Args,
};

const BG: u32 = 0x0f1115;
const PANEL: u32 = 0x161a21;
const PANEL_ALT: u32 = 0x1c1f26;
const BORDER: u32 = 0x2b303b;
const TEXT: u32 = 0xf2f4f8;
const DIM: u32 = 0x8b94a7;
const ACCENT: u32 = 0x2563eb;
const INPUT_BG: u32 = 0x0b0d11;
const FAULT: u32 = 0xef4444;

#[derive(Clone, Copy, PartialEq)]
enum InputTarget {
    SessionName,
    ConfigBuffer,
    ConfigRate,
}

/// Result handed back to the launcher after the window closes.
pub struct Summary {
    pub totals: Totals,
    pub saved: bool,
    pub warning: Option<String>,
    pub target: String,
    pub error: Option<String>,
}

pub struct Dashboard {
    runtime: Option<Runtime>,
    workspace: Option<CaptureWorkspace>,
    shared: Arc<Mutex<Shared>>,
    target: String,
    cache: String,
    args: Args,
    config: Config,
    totals: Totals,
    settings: UiState,
    progress: Arc<Mutex<Progress>>,
    operation: Option<Operation>,
    notice: Option<String>,
    rate: f64,
    rate_at: Instant,
    rate_count: u64,
    focus: FocusHandle,
    focused_once: bool,
    input: Option<InputTarget>,
    marked: Option<String>,
    prompt_open: bool,
    prompt_name: String,
    prompt_error: Option<String>,
    editor_open: bool,
    config_buffer: String,
    config_rate: String,
    config_field: usize,
    config_error: Option<String>,
    help_open: bool,
    summary: Arc<Mutex<Option<Summary>>>,
}

impl Dashboard {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runtime: Runtime,
        workspace: CaptureWorkspace,
        target: String,
        cache: String,
        args: Args,
        config: Config,
        summary: Arc<Mutex<Option<Summary>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let shared = runtime.shared.clone();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
        Self {
            runtime: Some(runtime),
            workspace: Some(workspace),
            shared,
            target,
            cache,
            args,
            config,
            totals: Totals::default(),
            settings: UiState::default(),
            progress: Arc::new(Mutex::new(Progress::default())),
            operation: None,
            notice: None,
            rate: 0.0,
            rate_at: Instant::now(),
            rate_count: 0,
            focus: cx.focus_handle(),
            focused_once: false,
            input: None,
            marked: None,
            prompt_open: false,
            prompt_name: String::new(),
            prompt_error: None,
            editor_open: false,
            config_buffer: String::new(),
            config_rate: String::new(),
            config_field: 0,
            config_error: None,
            help_open: false,
            summary,
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self
            .operation
            .as_ref()
            .is_some_and(|job| job.handle.as_ref().unwrap().is_finished())
        {
            let mut job = self.operation.take().unwrap();
            let kind = job.kind.clone();
            match job.handle.take().unwrap().join() {
                Ok((runtime, workspace, result)) => {
                    self.runtime = Some(runtime);
                    self.workspace = Some(workspace);
                    match result {
                        Ok(completion) if completion.exit => {
                            let shared = self.shared.lock().unwrap().clone();
                            self.totals.add(&shared);
                            *self.summary.lock().unwrap() = Some(Summary {
                                totals: self.totals.clone(),
                                saved: completion.saved,
                                warning: completion.warning,
                                target: self.target.clone(),
                                error: self.totals.error.clone(),
                            });
                            cx.quit();
                            return;
                        }
                        Ok(_) => self.apply(kind, cx),
                        Err(error) => {
                            self.notice =
                                Some(format!("操作失败：{error:#}。可重试保存或选择不保存。"));
                            match kind {
                                OperationKind::Reconfigure(next) => {
                                    self.open_editor(next);
                                    self.config_error = self.notice.clone();
                                }
                                OperationKind::Rotate { name, .. } => {
                                    self.open_prompt(Some(name));
                                }
                                _ => self.settings.dialog = Some(0),
                            }
                        }
                    }
                }
                Err(_) => {
                    self.notice = Some("后台操作线程崩溃".into());
                }
            }
        }
        let shared = self.shared.lock().unwrap().clone();
        if self.rate_at.elapsed() >= Duration::from_secs(1) {
            self.rate = shared.received.saturating_sub(self.rate_count) as f64
                / self.rate_at.elapsed().as_secs_f64();
            self.rate_count = shared.received;
            self.rate_at = Instant::now();
        }
        cx.notify();
    }

    fn apply(&mut self, kind: OperationKind, cx: &mut Context<Self>) {
        match &kind {
            OperationKind::Reconfigure(next) => {
                let shared = self.shared.lock().unwrap().clone();
                self.totals.add(&shared);
                self.config = *next;
                self.restart();
            }
            OperationKind::Stop => {
                let name = self
                    .workspace
                    .as_ref()
                    .and_then(|workspace| workspace.suggested_name().ok())
                    .unwrap_or_else(|| "未命名会话".into());
                self.open_prompt(Some(name));
            }
            OperationKind::Rotate { .. } => match CaptureWorkspace::new(&self.target) {
                Ok(next) => {
                    self.cache = next.database.display().to_string();
                    self.workspace = Some(next);
                    self.restart();
                }
                Err(error) => self.notice = Some(format!("创建暂存目录失败：{error:#}")),
            },
            OperationKind::CheckEmpty => self.settings.dialog = Some(0),
            OperationKind::Finish(_) => {}
        }
        cx.notify();
    }

    fn restart(&mut self) {
        self.rate_at = Instant::now();
        self.rate_count = 0;
        self.rate = 0.0;
        let runtime = Runtime::start_staging(self.args.source(), self.cache.clone(), self.config);
        self.shared = runtime.shared.clone();
        self.runtime = Some(runtime);
    }

    fn current_totals(&self) -> Totals {
        let mut current = self.totals.clone();
        current.add(&self.shared.lock().unwrap());
        current
    }

    fn begin(&mut self, kind: OperationKind, cx: &mut Context<Self>) {
        self.settings.dialog = None;
        self.editor_open = false;
        self.prompt_open = false;
        self.input = None;
        self.marked = None;
        let (Some(runtime), Some(workspace)) = (self.runtime.take(), self.workspace.take()) else {
            self.notice = Some("采集运行时不可用".into());
            cx.notify();
            return;
        };
        self.progress.lock().unwrap().message = "准备处理…".into();
        self.operation = Some(begin_operation(
            runtime,
            workspace,
            kind,
            self.progress.clone(),
        ));
        cx.notify();
    }

    fn request_exit(&mut self, cx: &mut Context<Self>) {
        if self.current_totals().accepted == 0 {
            self.begin(OperationKind::CheckEmpty, cx);
        } else {
            self.settings.dialog = Some(0);
            cx.notify();
        }
    }

    fn open_prompt(&mut self, name: Option<String>) {
        self.editor_open = false;
        self.prompt_open = true;
        self.prompt_name = name.unwrap_or_default();
        self.prompt_error = None;
        self.input = Some(InputTarget::SessionName);
        self.marked = None;
    }

    fn open_editor(&mut self, config: Config) {
        self.prompt_open = false;
        self.editor_open = true;
        self.config_buffer = config.buffer_size_bytes.to_string();
        self.config_rate = config.sample_rate_hz.to_string();
        self.config_field = 0;
        self.config_error = None;
        self.input = Some(InputTarget::ConfigBuffer);
        self.marked = None;
    }

    fn active_field(&self) -> Option<&str> {
        match self.input? {
            InputTarget::SessionName => Some(&self.prompt_name),
            InputTarget::ConfigBuffer => Some(&self.config_buffer),
            InputTarget::ConfigRate => Some(&self.config_rate),
        }
    }

    fn active_field_mut(&mut self) -> Option<&mut String> {
        match self.input? {
            InputTarget::SessionName => Some(&mut self.prompt_name),
            InputTarget::ConfigBuffer => Some(&mut self.config_buffer),
            InputTarget::ConfigRate => Some(&mut self.config_rate),
        }
    }

    fn accepts(&self, text: &str) -> bool {
        match self.input {
            Some(InputTarget::ConfigBuffer) | Some(InputTarget::ConfigRate) => {
                text.chars().all(|c| c.is_ascii_alphanumeric())
            }
            Some(InputTarget::SessionName) => !text.chars().any(char::is_control),
            None => false,
        }
    }

    fn backspace(&mut self, cx: &mut Context<Self>) {
        self.marked = None;
        if let Some(field) = self.active_field_mut() {
            field.pop();
        }
        cx.notify();
    }

    fn next_field(&mut self, cx: &mut Context<Self>) {
        if self.editor_open {
            self.config_field = 1 - self.config_field;
            self.input = Some(if self.config_field == 0 {
                InputTarget::ConfigBuffer
            } else {
                InputTarget::ConfigRate
            });
            self.marked = None;
            cx.notify();
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.input {
            Some(InputTarget::SessionName) => {
                let name = self.prompt_name.trim().to_string();
                if !validate_session_name(&name) {
                    self.prompt_error = Some("名称需为 1–128 字节且不含控制字符".into());
                    cx.notify();
                    return;
                }
                self.begin(OperationKind::Rotate { save: true, name }, cx);
            }
            Some(InputTarget::ConfigBuffer) | Some(InputTarget::ConfigRate) => {
                self.apply_config(window, cx);
            }
            None => {}
        }
    }

    fn apply_config(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let parsed = (|| -> Result<Config> {
            let buffer_size_bytes =
                recording::parse_size(&self.config_buffer).map_err(anyhow::Error::msg)?;
            Config {
                buffer_size_bytes,
                sample_rate_hz: self.config_rate.parse()?,
            }
            .validate()
        })();
        match parsed {
            Ok(next) => {
                let state = self.shared.lock().unwrap().state;
                self.editor_open = false;
                self.input = None;
                self.marked = None;
                self.config_error = None;
                if next == self.config && state == State::Capturing {
                    cx.notify();
                } else {
                    self.begin(OperationKind::Reconfigure(next), cx);
                }
            }
            Err(error) => {
                self.config_error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    fn cancel(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        match self.input {
            Some(InputTarget::SessionName) => {
                let name = self.prompt_name.clone();
                self.begin(OperationKind::Rotate { save: false, name }, cx);
            }
            Some(InputTarget::ConfigBuffer) | Some(InputTarget::ConfigRate) => {
                self.editor_open = false;
                self.input = None;
                self.marked = None;
                self.config_error = None;
                cx.notify();
            }
            None => {}
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            return;
        }
        let key = event.keystroke.key.clone();
        let modifiers = event.keystroke.modifiers;
        let control = modifiers.control;
        let shift = modifiers.shift;
        let help_key = key == "f1" || (key == "/" && shift);

        if self.input.is_some() {
            match key.as_str() {
                "backspace" => self.backspace(cx),
                "enter" => self.submit(window, cx),
                "escape" => self.cancel(window, cx),
                "tab" | "backtab" | "up" | "down" => self.next_field(cx),
                _ => {}
            }
            return;
        }

        if self.settings.dialog.is_some() {
            let choice = self.settings.dialog.unwrap_or(0);
            match key.as_str() {
                "y" => self.begin(OperationKind::Finish(Finish::Save), cx),
                "n" => self.begin(OperationKind::Finish(Finish::Discard), cx),
                "up" | "left" | "backtab" => {
                    self.settings.dialog = Some(cycle_choice(choice, false));
                    cx.notify();
                }
                "tab" if shift => {
                    self.settings.dialog = Some(cycle_choice(choice, false));
                    cx.notify();
                }
                "down" | "right" | "tab" => {
                    self.settings.dialog = Some(cycle_choice(choice, true));
                    cx.notify();
                }
                "enter" => match choice {
                    0 => self.begin(OperationKind::Finish(Finish::Save), cx),
                    1 => self.begin(OperationKind::Finish(Finish::Discard), cx),
                    _ => {
                        self.settings.dialog = None;
                        cx.notify();
                    }
                },
                "escape" | "q" => {
                    self.settings.dialog = None;
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        if self.help_open {
            if help_key || key == "escape" || key == "q" {
                self.help_open = false;
                cx.notify();
            }
            return;
        }
        if help_key {
            self.help_open = true;
            cx.notify();
            return;
        }
        if control && key == "c" {
            self.request_exit(cx);
            return;
        }
        match key.as_str() {
            "f11" => window.toggle_fullscreen(),
            "escape" => {
                if self.notice.take().is_some() {
                    cx.notify();
                }
            }
            "q" => self.request_exit(cx),
            "1" => {
                self.settings.metric = 0;
                cx.notify();
            }
            "2" => {
                self.settings.metric = 1;
                cx.notify();
            }
            "3" => {
                self.settings.metric = 2;
                cx.notify();
            }
            "[" => {
                self.settings.window = self.settings.window.saturating_sub(1);
                cx.notify();
            }
            "]" => {
                self.settings.window = (self.settings.window + 1).min(2);
                cx.notify();
            }
            "r" => {
                if let Some(runtime) = &self.runtime {
                    runtime.reset_metrics();
                }
                cx.notify();
            }
            "s" => self.begin(OperationKind::Stop, cx),
            "c" => {
                let config = self.config;
                self.open_editor(config);
                window.focus(&self.focus);
                cx.notify();
            }
            "h" => {
                self.notice = Some("历史浏览请使用 TUI 版本 iot-power-tui".into());
                cx.notify();
            }
            _ => {}
        }
    }
    fn field_row(
        &self,
        label: &'static str,
        value: &str,
        target: InputTarget,
        id: &'static str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let active = self.input == Some(target);
        let shown = if active {
            match &self.marked {
                Some(marked) => format!("{value}{marked}▏"),
                None => format!("{value}▏"),
            }
        } else {
            value.to_string()
        };
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_2()
            .child(div().w(px(96.)).text_color(rgb(DIM)).child(label))
            .child(
                div()
                    .flex_1()
                    .h(px(32.))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded_md()
                    .bg(rgb(INPUT_BG))
                    .border_1()
                    .border_color(rgb(if active { ACCENT } else { BORDER }))
                    .cursor(CursorStyle::IBeam)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.input = Some(target);
                            this.marked = None;
                            window.focus(&this.focus);
                            cx.notify();
                        }),
                    )
                    .child(shown),
            )
    }
}

impl Focusable for Dashboard {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn tone_color(tone: StateTone) -> u32 {
    match tone {
        StateTone::Warning => 0xf5c542,
        StateTone::Active => 0x4ade80,
        StateTone::Idle => 0x9ca3af,
        StateTone::Fault => FAULT,
    }
}

fn card(label: &'static str, value: String, unit: &'static str) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .gap_1()
        .p_3()
        .rounded_md()
        .bg(rgb(PANEL_ALT))
        .border_1()
        .border_color(rgb(BORDER))
        .child(div().text_sm().text_color(rgb(DIM)).child(label))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap_1()
                .child(div().text_2xl().text_color(rgb(TEXT)).child(value))
                .child(div().text_sm().text_color(rgb(DIM)).child(unit)),
        )
}

fn overlay(content: impl IntoElement) -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x000000aa))
        .child(
            div()
                .w(px(560.))
                .p_5()
                .rounded_md()
                .bg(rgb(PANEL_ALT))
                .border_1()
                .border_color(rgb(0x3a4150))
                .child(content),
        )
}

fn button(
    id: &'static str,
    label: &'static str,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px_3()
        .py_2()
        .rounded_md()
        .bg(rgb(0x2b303b))
        .cursor(CursorStyle::PointingHand)
        .on_click(listener)
        .child(label)
}

fn choice_row(choice: usize) -> impl IntoElement {
    let labels = ["保存并退出", "不保存退出", "取消"];
    let mut row = div().flex().flex_col().gap_1();
    for (index, label) in labels.iter().enumerate() {
        let active = index == choice;
        row = row.child(
            div()
                .px_2()
                .py_1()
                .rounded_md()
                .when(active, |this| this.bg(rgb(ACCENT)))
                .child(format!("{} {label}", if active { ">" } else { " " })),
        );
    }
    row
}

fn chip(
    id: &'static str,
    label: &'static str,
    active: bool,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_md()
        .text_sm()
        .bg(if active { rgb(ACCENT) } else { rgb(PANEL_ALT) })
        .text_color(if active { rgb(TEXT) } else { rgb(DIM) })
        .border_1()
        .border_color(rgb(if active { ACCENT } else { BORDER }))
        .cursor(CursorStyle::PointingHand)
        .hover(|style| style.bg(rgb(0x2b303b)))
        .on_click(listener)
        .child(label)
}

fn help_panel() -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_xl().child("按键与按钮"))
        .child(div().text_sm().text_color(rgb(DIM)).child(
            "指标：电压 / 电流 / 功率（1 / 2 / 3）\n时间窗：10 / 30 / 60 秒（[ / ]）\n配置：缓存与记录速率（c）\n停止 / 新会话：暂存当前会话并重新开始（s）\n重置显示：清空图表与统计，不重置会话计数（r）\n全屏：切换窗口全屏（F11）\n退出：保存 / 丢弃对话框（q 或 Ctrl+C）\n对话框：↑ ↓ ← → / Tab 选择，Enter 确认，y 保存，n 丢弃，Esc 取消\n帮助：F1 或 ? 打开 / 关闭，Esc 关闭提示",
        ))
}

/// Cycles the three-way exit dialog selection without wrapping past the edges awkwardly.
fn cycle_choice(choice: usize, forward: bool) -> usize {
    if forward {
        (choice + 1) % 3
    } else {
        (choice + 2) % 3
    }
}

impl Render for Dashboard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            self.focused_once = true;
            window.focus(&self.focus);
        }
        let shared = self.shared.lock().unwrap().clone();
        let totals = self.current_totals();
        let (label, tone) = state_label(shared.state);
        let badge = tone_color(tone);
        let metrics = shared.metrics.clone();
        let history = shared.history.clone();
        let metric = self.settings.metric;
        let window_select = self.settings.window;
        let seconds = self.settings.seconds();
        let latest = metrics.latest.clone();
        let notice = self.notice.clone().or_else(|| totals.error.clone());
        let progress = self.progress.lock().unwrap().clone();
        let busy = self.operation.is_some();
        let device = shared
            .device
            .clone()
            .unwrap_or_else(|| "等待设备".to_string());
        let rate = self.rate;
        let target = self.target.clone();
        let cache = self.cache.clone();
        let footer = format!(
            "本次 {} 会话  接受 {}  已暂存 {}  丢包 {}  无效 {}  丢样 {}    记录 {} Hz · 时长 {}:{:02} · 缓存 {:.2}/{:.2} MB ×2 · 待写 {} 条 · 累计写入 {:.2} MB",
            totals.sessions,
            totals.accepted,
            totals.staged,
            totals.gaps,
            totals.invalid,
            totals.dropped,
            shared.config.sample_rate_hz,
            (shared.duration_secs as u64) / 60,
            (shared.duration_secs as u64) % 60,
            shared.buffered_bytes as f64 / 1e6,
            shared.config.buffer_size_bytes as f64 / 1e6,
            shared.records.saturating_sub(shared.saved),
            shared.committed_bytes as f64 / 1e6
        );
        let buffer_row = self.field_row(
            "每份缓存",
            &self.config_buffer.clone(),
            InputTarget::ConfigBuffer,
            "field-buffer",
            cx,
        );
        let rate_row = self.field_row(
            "记录速率",
            &self.config_rate.clone(),
            InputTarget::ConfigRate,
            "field-rate",
            cx,
        );
        let name_row = self.field_row(
            "会话名称",
            &self.prompt_name.clone(),
            InputTarget::SessionName,
            "field-name",
            cx,
        );
        let config_error = self.config_error.clone();
        let prompt_error = self.prompt_error.clone();
        let dialog = self.settings.dialog;
        let editor_open = self.editor_open;
        let prompt_open = self.prompt_open;
        let input_open = self.input.is_some();
        let help_open = self.help_open;
        let chart_element = chart::trend_chart(history, metric, seconds);
        let dialog_totals = totals.clone();
        let dialog_target = target.clone();

        div()
            .id("dashboard")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .gap_2()
            .p_3()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgba((badge << 8) | 0x33))
                                    .text_sm()
                                    .text_color(rgb(badge))
                                    .child(label),
                            )
                            .child(div().text_color(rgb(DIM)).child(device))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(DIM))
                                    .child(format!("{rate:.0} samples/s")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(div().text_sm().text_color(rgb(DIM)).child("指标"))
                                    .child(chip("chip-metric-0", "电压", metric == 0, cx.listener(
                                        |this, _, _, cx| {
                                            this.settings.metric = 0;
                                            cx.notify();
                                        },
                                    )))
                                    .child(chip("chip-metric-1", "电流", metric == 1, cx.listener(
                                        |this, _, _, cx| {
                                            this.settings.metric = 1;
                                            cx.notify();
                                        },
                                    )))
                                    .child(chip("chip-metric-2", "功率", metric == 2, cx.listener(
                                        |this, _, _, cx| {
                                            this.settings.metric = 2;
                                            cx.notify();
                                        },
                                    ))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(div().text_sm().text_color(rgb(DIM)).child("窗口"))
                                    .child(chip("chip-win-0", "10 s", window_select == 0, cx.listener(
                                        |this, _, _, cx| {
                                            this.settings.window = 0;
                                            cx.notify();
                                        },
                                    )))
                                    .child(chip("chip-win-1", "30 s", window_select == 1, cx.listener(
                                        |this, _, _, cx| {
                                            this.settings.window = 1;
                                            cx.notify();
                                        },
                                    )))
                                    .child(chip("chip-win-2", "60 s", window_select == 2, cx.listener(
                                        |this, _, _, cx| {
                                            this.settings.window = 2;
                                            cx.notify();
                                        },
                                    ))),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(chip("chip-config", "配置 (c)", false, cx.listener(
                                |this, _, window, cx| {
                                    let config = this.config;
                                    this.open_editor(config);
                                    window.focus(&this.focus);
                                    cx.notify();
                                },
                            )))
                            .child(chip("chip-stop", "停止 / 新会话 (s)", false, cx.listener(
                                |this, _, _, cx| {
                                    if this.operation.is_none() {
                                        this.begin(OperationKind::Stop, cx);
                                    }
                                },
                            )))
                            .child(chip("chip-reset", "重置显示 (r)", false, cx.listener(
                                |this, _, _, cx| {
                                    if let Some(runtime) = &this.runtime {
                                        runtime.reset_metrics();
                                    }
                                    cx.notify();
                                },
                            )))
                            .child(chip("chip-help", "帮助 (F1)", help_open, cx.listener(
                                |this, _, _, cx| {
                                    this.help_open = !this.help_open;
                                    cx.notify();
                                },
                            )))
                            .child(chip("chip-fullscreen", "全屏 (F11)", false, cx.listener(
                                |this, _, window, cx| {
                                    let _ = this;
                                    window.toggle_fullscreen();
                                    cx.notify();
                                },
                            )))
                            .child(chip("chip-exit", "退出 (q)", false, cx.listener(
                                |this, _, _, cx| this.request_exit(cx),
                            ))),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(DIM))
                            .child(if busy {
                                "处理中…"
                            } else {
                                "按钮或按键操作 · F1 查看全部 · Esc 关闭提示"
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(card(
                        "电压",
                        latest
                            .as_ref()
                            .map(|m| format!("{:.5}", m.voltage_v))
                            .unwrap_or_else(|| "—".into()),
                        "V",
                    ))
                    .child(card(
                        "电流",
                        latest
                            .as_ref()
                            .map(|m| format!("{:.8}", m.current_a))
                            .unwrap_or_else(|| "—".into()),
                        "A",
                    ))
                    .child(card(
                        "功率",
                        latest
                            .as_ref()
                            .map(|m| format!("{:.8}", m.power_w))
                            .unwrap_or_else(|| "—".into()),
                        "W",
                    ))
                    .child(card(
                        "会话能量",
                        format!(
                            "{:.6}",
                            latest.as_ref().map(|m| m.energy_wh).unwrap_or(0.0)
                        ),
                        "Wh",
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(BORDER))
                    .bg(rgb(PANEL))
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .text_sm()
                            .text_color(rgb(DIM))
                            .child(format!("{}趋势 · {} s", ["电压", "电流", "功率"][metric], seconds)),
                    )
                    .child(div().flex_1().overflow_hidden().child(chart_element)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(BORDER))
                    .bg(rgb(PANEL))
                    .child(div().text_sm().child(footer))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(if notice.is_some() { FAULT } else { DIM }))
                            .child(match notice {
                                Some(notice) => notice,
                                None => format!("目标：{target}    缓存：{cache}"),
                            }),
                    ),
            )
            .when(dialog.is_some(), |this| {
                let choice = dialog.unwrap_or(0);
                this.child(overlay(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(div().text_xl().child("退出 · 数据保存"))
                        .child(div().text_sm().text_color(rgb(DIM)).child(format!(
                            "是否保存本次启动期间的数据？\n{} 个会话，{} 个已接受样本，{} 条已暂存记录\n目标：{}",
                            dialog_totals.sessions,
                            dialog_totals.accepted,
                            dialog_totals.staged,
                            dialog_target
                        )))
                        .child(choice_row(choice))
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(button("save", "保存并退出 (y)", cx.listener(
                                    |this, _, _window, cx| {
                                        this.begin(OperationKind::Finish(Finish::Save), cx);
                                    },
                                )))
                                .child(button("discard", "不保存退出 (n)", cx.listener(
                                    |this, _, _window, cx| {
                                        this.begin(OperationKind::Finish(Finish::Discard), cx);
                                    },
                                )))
                                .child(button("cancel", "取消 (Esc)", cx.listener(
                                    |this, _, _window, cx| {
                                        this.settings.dialog = None;
                                        cx.notify();
                                    },
                                ))),
                        ),
                ))
            })
            .when(busy, |this| {
                this.child(overlay(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(div().text_xl().child("处理中"))
                        .child(div().text_sm().text_color(rgb(DIM)).child(format!(
                            "{}\n{} / {} 记录\n请等待操作完成…",
                            progress.message, progress.done, progress.total
                        ))),
                ))
            })
            .when(editor_open, |this| {
                this.child(overlay(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(div().text_xl().child("采集设置"))
                        .child(buffer_row)
                        .child(rate_row)
                        .child(div().text_sm().text_color(rgb(DIM)).child(
                            "可输入 10M / 10MiB；速率 1–10000 Hz。Tab 切换字段，Enter 应用，Esc 取消。",
                        ))
                        .when(config_error.is_some(), |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(FAULT))
                                    .child(config_error.clone().unwrap_or_default()),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(button("apply", "应用 (Enter)", cx.listener(
                                    |this, _, window, cx| this.apply_config(window, cx),
                                )))
                                .child(button("close", "取消 (Esc)", cx.listener(
                                    |this, _, window, cx| this.cancel(window, cx),
                                ))),
                        ),
                ))
            })
            .when(prompt_open, |this| {
                this.child(overlay(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(div().text_xl().child("会话切换"))
                        .child(div().text_sm().text_color(rgb(DIM)).child(
                            "保存旧会话并创建新会话？输入名称后按 Enter 保存，Esc 直接丢弃。",
                        ))
                        .child(name_row)
                        .when(prompt_error.is_some(), |this| {
                            this.child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(FAULT))
                                    .child(prompt_error.clone().unwrap_or_default()),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(button("prompt-save", "保存并新建 (Enter)", cx.listener(
                                    |this, _, window, cx| this.submit(window, cx),
                                )))
                                .child(button(
                                    "prompt-discard",
                                    "丢弃旧数据 (Esc)",
                                    cx.listener(|this, _, window, cx| this.cancel(window, cx)),
                                )),
                        ),
                ))
            })
            .when(self.help_open, |this| this.child(overlay(help_panel())))
            .when(input_open, |this| {
                let entity = cx.entity();
                let focus = self.focus.clone();
                this.child(
                    canvas(
                        |bounds, _, _| bounds,
                        move |bounds, _state, window, cx| {
                            window.handle_input(
                                &focus,
                                ElementInputHandler::new(bounds, entity.clone()),
                                cx,
                            );
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
            })
    }
}

impl EntityInputHandler for Dashboard {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let text = self.active_field()?;
        let start = utf16_to_byte(text, range.start);
        let end = utf16_to_byte(text, range.end);
        *adjusted_range = Some(range);
        text.get(start..end).map(|slice| slice.to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.active_field()?.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        if self.accepts(text) {
            if let Some(field) = self.active_field_mut() {
                if field.len() + text.len() <= 512 {
                    field.push_str(text);
                }
            }
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = if new_text.is_empty() {
            None
        } else {
            Some(new_text.to_string())
        };
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(
            self.active_field()
                .map(|field| field.encode_utf16().count())
                .unwrap_or(0),
        )
    }
}

fn utf16_to_byte(text: &str, target: usize) -> usize {
    let mut utf16 = 0;
    for (byte, ch) in text.char_indices() {
        if utf16 >= target {
            return byte;
        }
        utf16 += ch.len_utf16();
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::cycle_choice;

    #[test]
    fn exit_dialog_selection_cycles_in_both_directions() {
        assert_eq!(cycle_choice(0, true), 1);
        assert_eq!(cycle_choice(1, true), 2);
        assert_eq!(cycle_choice(2, true), 0);
        assert_eq!(cycle_choice(0, false), 2);
        assert_eq!(cycle_choice(2, false), 1);
    }
}
