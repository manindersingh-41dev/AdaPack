use adapack::ProgressEvent;
use std::io::{self, IsTerminal, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Progress,
    Verbose,
    Quiet,
}

struct State {
    files: usize,
    completed: usize,
    bytes: u64,
    processed: u64,
    last_draw: Option<Instant>,
    line_width: usize,
}

pub struct Display {
    mode: Mode,
    terminal: bool,
    state: Mutex<State>,
}

impl Display {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            terminal: io::stderr().is_terminal(),
            state: Mutex::new(State {
                files: 0,
                completed: 0,
                bytes: 0,
                processed: 0,
                last_draw: None,
                line_width: 0,
            }),
        }
    }

    fn enabled(&self) -> bool {
        self.mode != Mode::Quiet && (self.terminal || self.mode != Mode::Auto)
    }

    fn clear_line(&self, state: &mut State, out: &mut impl Write) {
        if self.terminal && state.line_width != 0 {
            let _ = write!(out, "\r{:width$}\r", "", width = state.line_width);
            state.line_width = 0;
        }
    }

    fn draw(&self, state: &mut State, out: &mut impl Write, finished: bool) {
        let percent = if finished {
            100.0
        } else if state.bytes > 0 {
            (100.0 * state.processed as f64 / state.bytes as f64).min(100.0)
        } else if state.files > 0 {
            100.0 * state.completed as f64 / state.files as f64
        } else {
            0.0
        };
        let line = format!(
            "{percent:3.0}% | {}/{} files | {:.1}/{:.1} MiB",
            state.completed,
            state.files,
            state.processed as f64 / (1024.0 * 1024.0),
            state.bytes as f64 / (1024.0 * 1024.0)
        );
        if self.terminal {
            self.clear_line(state, out);
            let _ = write!(out, "\r{line}");
            state.line_width = line.len();
            if finished {
                let _ = writeln!(out);
                state.line_width = 0;
            }
        } else {
            let _ = writeln!(out, "{line}");
        }
        let _ = out.flush();
        state.last_draw = Some(Instant::now());
    }

    fn refresh(&self, state: &mut State, out: &mut impl Write) {
        let interval = if self.terminal {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(1)
        };
        if state
            .last_draw
            .is_none_or(|last| last.elapsed() >= interval)
        {
            self.draw(state, out, false);
        }
    }

    pub fn event(&self, event: ProgressEvent<'_>) {
        if !self.enabled() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = io::stderr().lock();
        match event {
            ProgressEvent::Scanning => {
                if self.mode == Mode::Verbose || !self.terminal {
                    let _ = writeln!(out, "Scanning...");
                } else {
                    let _ = write!(out, "\rScanning...");
                    state.line_width = "Scanning...".len();
                }
                let _ = out.flush();
            }
            ProgressEvent::Started { files, bytes } => {
                state.files = files;
                state.bytes = bytes;
                if self.mode == Mode::Verbose {
                    self.clear_line(&mut state, &mut out);
                    let _ = writeln!(out, "Found {files} files ({bytes} bytes)");
                }
                self.draw(&mut state, &mut out, false);
            }
            ProgressEvent::BytesProcessed(bytes) => {
                state.processed = state.processed.saturating_add(bytes);
                self.refresh(&mut state, &mut out);
            }
            ProgressEvent::FileCompleted { path, bytes } => {
                state.completed += 1;
                if self.mode == Mode::Verbose {
                    self.clear_line(&mut state, &mut out);
                    let _ = writeln!(
                        out,
                        "[{}/{}] {path:?} ({bytes} bytes)",
                        state.completed, state.files
                    );
                    let _ = out.flush();
                }
                self.refresh(&mut state, &mut out);
            }
        }
    }

    pub fn finish(&self, success: bool) {
        if !self.enabled() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = io::stderr().lock();
        if success {
            self.draw(&mut state, &mut out, true);
        } else {
            self.clear_line(&mut state, &mut out);
            let _ = out.flush();
        }
    }
}
