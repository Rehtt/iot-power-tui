//! Frontend-independent view model shared by the terminal and GPUI frontends.
use crate::runtime::{Shared, State};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Finish {
    Save,
    Discard,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    None,
    RequestExit,
    Finish(Finish),
    StopRestart,
    Reset,
    Configure,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SessionChoice {
    Cancel,
    Save,
    Discard,
}

/// Semantic colour of the capture state, mapped to a palette by each frontend.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StateTone {
    Warning,
    Active,
    Idle,
    Fault,
}

pub fn state_label(state: State) -> (&'static str, StateTone) {
    match state {
        State::Connecting => ("连接中", StateTone::Warning),
        State::Calibrating => ("读取校准", StateTone::Warning),
        State::Capturing => ("采集中", StateTone::Active),
        State::Stopped => ("已停止", StateTone::Idle),
        State::Fault => ("故障", StateTone::Fault),
    }
}

/// Session names are shown in the exit summary and stored in SQLite.
pub fn validate_session_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

#[derive(Clone, Default)]
pub struct Totals {
    pub sessions: u64,
    pub received: u64,
    pub accepted: u64,
    pub staged: u64,
    pub gaps: u64,
    pub invalid: u64,
    pub dropped: u64,
    pub error: Option<String>,
}
impl Totals {
    pub fn add(&mut self, s: &Shared) {
        self.sessions += u64::from(s.device.is_some());
        self.received += s.received;
        self.accepted += s.accepted;
        self.staged += s.saved;
        self.gaps += s.gaps;
        self.invalid += s.invalid;
        self.dropped += s.dropped;
        if let Some(e) = &s.error {
            self.error = Some(e.clone());
        }
    }
}

#[derive(Clone, Default)]
pub struct Progress {
    pub message: String,
    pub done: u64,
    pub total: u64,
}

pub struct View<'a> {
    pub state: &'a Shared,
    pub totals: &'a Totals,
    pub settings: &'a UiState,
    pub rate: f64,
    pub target: &'a str,
    pub remote: bool,
    pub cache: &'a str,
    pub progress: Option<&'a Progress>,
    pub notice: Option<&'a str>,
}

pub struct UiState {
    pub metric: usize,
    pub window: usize,
    pub dialog: Option<usize>,
}
impl Default for UiState {
    fn default() -> Self {
        Self {
            metric: 1,
            window: 1,
            dialog: None,
        }
    }
}
impl UiState {
    pub fn seconds(&self) -> u32 {
        [10, 30, 60][self.window]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_session_names() {
        assert!(validate_session_name("CC 会话 01"));
        assert!(validate_session_name(&"a".repeat(128)));
        assert!(!validate_session_name(""));
        assert!(!validate_session_name(&"a".repeat(129)));
        assert!(!validate_session_name("line\nbreak"));
    }

    #[test]
    fn window_selection_maps_to_seconds() {
        let mut state = UiState::default();
        assert_eq!(state.window, 1);
        assert_eq!(state.seconds(), 30);
        state.window = 0;
        assert_eq!(state.seconds(), 10);
        state.window = 2;
        assert_eq!(state.seconds(), 60);
    }

    #[test]
    fn state_tones_distinguish_capture_outcomes() {
        assert_eq!(state_label(State::Capturing).1, StateTone::Active);
        assert_eq!(state_label(State::Fault).1, StateTone::Fault);
        assert_eq!(state_label(State::Stopped).1, StateTone::Idle);
        assert_eq!(state_label(State::Connecting).1, StateTone::Warning);
    }
}
