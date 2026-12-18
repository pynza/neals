use crate::daemon_client::with_daemon;
use crate::logs::{
    format_process_line, wait_for_log_file, LogFollower, ProcessLogMux, LOG_TAIL_LINES,
};
use crate::procstatus::{PhaseTracker, StatusWatcher};
use crate::style;
use anyhow::{bail, Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use neals_common::{call_daemon, Registry, Request, Response};
use owo_colors::OwoColorize;
use std::collections::{HashSet, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(200);
const DISCOVER_EVERY: u8 = 5; // ~1s at 200ms tick
const DEVENV_STREAM: &str = "devenv";
const CROSS_DEDUP_CAP: usize = 128;
const EXIT_RECORD_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveOutcome {
    Detached,
    Stopped,
    /// Stopped elsewhere (e.g. `neals down` in another terminal).
    Exited,
    /// The project command exited on its own (crash, devenv failure).
    Failed,
    Shell,
}

struct RawGuard;

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

pub fn run_live_view(
    project: &str,
    from_start: bool,
    merged_from: Option<u64>,
) -> Result<LiveOutcome> {
    if !io::stdout().is_terminal() {
        return follow_plain(project, from_start, merged_from);
    }

    let project_path = resolve_project_path(project)?;
    style::print_dim("following logs — Ctrl+Q detach, Ctrl+B shell, Ctrl+C/X stop");
    enable_raw_mode().context("failed to enable raw mode")?;
    let _guard = RawGuard;

    let outcome = classify_exit(
        project,
        follow_loop(project, &project_path, from_start, merged_from)?,
    );
    drop(_guard);

    match outcome {
        LiveOutcome::Detached => {
            style::print_dim(&format!(
                "detached from `{project}` (still running; `neals logs {project} -f` to reattach)"
            ));
        }
        LiveOutcome::Stopped => {
            style::print_ok(&format!("stopped `{project}`"));
        }
        LiveOutcome::Exited => {
            style::print_dim(&format!("`{project}` is no longer running"));
        }
        LiveOutcome::Failed => {}
        LiveOutcome::Shell => {
            style::print_dim(&format!("entering `{project}` shell"));
        }
    }
    Ok(outcome)
}

fn follow_plain(project: &str, from_start: bool, merged_from: Option<u64>) -> Result<LiveOutcome> {
    let project_path = resolve_project_path(project)?;
    let outcome = follow_loop(project, &project_path, from_start, merged_from)?;
    Ok(classify_exit(project, outcome))
}

fn classify_exit(project: &str, outcome: LiveOutcome) -> LiveOutcome {
    if outcome != LiveOutcome::Exited {
        return outcome;
    }
    match wait_exit_record(project) {
        Some(status) => {
            style::print_err(&format!(
                "`{project}` stopped on its own ({status}); see the lines above or `neals logs {project}`"
            ));
            LiveOutcome::Failed
        }
        None => LiveOutcome::Exited,
    }
}

fn wait_exit_record(project: &str) -> Option<String> {
    let deadline = Instant::now() + EXIT_RECORD_WAIT;
    loop {
        match call_daemon(&Request::Status) {
            Ok(Response::Status { projects, exited }) => {
                if let Some(exit) = exited.into_iter().find(|e| e.name == project) {
                    return Some(exit.status);
                }
                // Gone and not recorded: stopped on purpose.
                if !projects.iter().any(|p| p.name == project) {
                    return None;
                }
            }
            _ => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(TICK);
    }
}

fn resolve_project_path(project: &str) -> Result<std::path::PathBuf> {
    let registry = Registry::load()?;
    match registry.get(project) {
        Some(p) => Ok(p.path.clone()),
        None => bail!("project `{project}` is not registered"),
    }
}

pub(crate) fn netns_alive(pid: u32) -> bool {
    pid > 1 && Path::new(&format!("/proc/{pid}")).is_dir()
}

pub(crate) fn project_gone(project: &str, netns_pid: &mut Option<u32>) -> bool {
    if let Some(pid) = *netns_pid {
        if !netns_alive(pid) {
            return true;
        }
    }
    match call_daemon(&Request::Status) {
        Ok(Response::Status { projects, .. }) => {
            match projects.iter().find(|p| p.name == project) {
                Some(p) => {
                    if p.netns_pid > 1 {
                        *netns_pid = Some(p.netns_pid);
                    }
                    false
                }
                None => true,
            }
        }
        _ => false,
    }
}

fn follow_loop(
    project: &str,
    project_path: &Path,
    from_start: bool,
    merged_from: Option<u64>,
) -> Result<LiveOutcome> {
    let raw = io::stdout().is_terminal();
    let mut mux: Option<ProcessLogMux> = None;
    let mut discover_ticks: u8 = 0;
    let mut dedup = CrossDeduper::new(CROSS_DEDUP_CAP);
    let mut netns_pid: Option<u32> = None;
    let mut watcher: Option<StatusWatcher> = None;
    let mut tracker = PhaseTracker::new(project, from_start);
    let color = style::use_color();

    let path = wait_for_log_file(project)?;
    let mut merged = Some(attach_devenv_merged(&path, from_start, merged_from, raw)?);
    let mut devenv_width = DEVENV_STREAM.len();
    let _ = project_gone(project, &mut netns_pid);

    loop {
        if raw {
            if event::poll(TICK)? {
                if let Event::Key(key) = event::read()? {
                    if key.kind == KeyEventKind::Press {
                        match (key.code, key.modifiers) {
                            (KeyCode::Char('q'), KeyModifiers::CONTROL) => {
                                return Ok(LiveOutcome::Detached);
                            }
                            (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
                                return Ok(LiveOutcome::Shell);
                            }
                            (KeyCode::Char('c'), KeyModifiers::CONTROL)
                            | (KeyCode::Char('x'), KeyModifiers::CONTROL) => {
                                let _ = with_daemon(Request::Down {
                                    project: project.to_string(),
                                });
                                return Ok(LiveOutcome::Stopped);
                            }
                            _ => {}
                        }
                    }
                }
            }
        } else {
            std::thread::sleep(TICK);
        }

        // On exit, still drain this tick's output: the last lines usually say why.
        let mut gone = netns_pid.is_some_and(|pid| !netns_alive(pid));

        discover_ticks = discover_ticks.wrapping_add(1);
        if discover_ticks.is_multiple_of(DISCOVER_EVERY) {
            if !gone && project_gone(project, &mut netns_pid) {
                gone = true;
            }
            if mux.is_none() {
                if let Ok(rt) = neals_common::devenv::devenv_runtime(project_path) {
                    watcher = Some(StatusWatcher::spawn(neals_common::procmgr::socket_path(
                        &rt,
                    )));
                    mux = Some(ProcessLogMux::new(rt));
                }
            }
            if let Some(mux) = mux.as_mut() {
                let initial = mux.refresh(None)?;
                devenv_width = devenv_width.max(mux.width());
                for (name, line) in initial {
                    if dedup.take_process(&line) {
                        emit_line(raw, &format_process_line(&name, mux.width(), &line))?;
                    }
                }
            }
        }

        if let Some(mux) = mux.as_mut() {
            let width = mux.width().max(devenv_width);
            for (name, line) in mux.poll_lines()? {
                if dedup.take_process(&line) {
                    emit_line(raw, &format_process_line(&name, width, &line))?;
                }
            }
        }
        if let Some(follower) = merged.as_mut() {
            let width = mux
                .as_ref()
                .map(|m| m.width().max(devenv_width))
                .unwrap_or(devenv_width);
            for line in follower.poll_lines()? {
                if dedup.take_merged(&line) {
                    let line = highlight_devenv_failure(&line, color);
                    emit_line(raw, &format_process_line(DEVENV_STREAM, width, &line))?;
                }
            }
        }
        if let Some(watcher) = watcher.as_ref() {
            for event in watcher.drain() {
                for status in tracker.on_event(event) {
                    emit_line(raw, &status.render(color))?;
                }
            }
        }
        if gone {
            return Ok(LiveOutcome::Exited);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DevenvSeverity {
    Failure,
    Restart,
}

/// Classify devenv's own startup messages (it has no status API until every
/// process is up). Text matching only drives colour, so a wording change in
/// devenv costs the highlight, never a log line.
fn devenv_severity(line: &str) -> Option<DevenvSeverity> {
    let plain = strip_ansi(line);
    let text = plain.trim_start();
    let lower = text.to_ascii_lowercase();
    if text.starts_with('✖')
        || text.starts_with('×')
        || lower.starts_with("error:")
        || lower.contains("restart rate limit exceeded")
        || lower.contains("process tasks failed")
    {
        Some(DevenvSeverity::Failure)
    } else if lower.starts_with("process exited (failure)") {
        Some(DevenvSeverity::Restart)
    } else {
        None
    }
}

fn highlight_devenv_failure(line: &str, color: bool) -> String {
    match (color, devenv_severity(line)) {
        (true, Some(DevenvSeverity::Failure)) => strip_ansi(line).red().bold().to_string(),
        (true, Some(DevenvSeverity::Restart)) => strip_ansi(line).yellow().to_string(),
        _ => line.to_string(),
    }
}

fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

struct CrossDeduper {
    from_process: RecentLines,
    from_merged: RecentLines,
}

impl CrossDeduper {
    fn new(cap: usize) -> Self {
        Self {
            from_process: RecentLines::new(cap),
            from_merged: RecentLines::new(cap),
        }
    }

    // devenv >= 2.4 indents process output echoed in its own log: compare
    // without leading whitespace.
    fn take_process(&mut self, line: &str) -> bool {
        let line = line.trim_start();
        if self.from_merged.remove(line) {
            return false;
        }
        self.from_process.insert(line);
        true
    }

    fn take_merged(&mut self, line: &str) -> bool {
        let line = line.trim_start();
        if self.from_process.remove(line) {
            return false;
        }
        self.from_merged.insert(line);
        true
    }
}

struct RecentLines {
    order: VecDeque<String>,
    set: HashSet<String>,
    cap: usize,
}

impl RecentLines {
    fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            cap,
        }
    }

    fn insert(&mut self, line: &str) {
        if !self.set.insert(line.to_string()) {
            return;
        }
        self.order.push_back(line.to_string());
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
    }

    fn remove(&mut self, line: &str) -> bool {
        if !self.set.remove(line) {
            return false;
        }
        if let Some(pos) = self.order.iter().position(|s| s == line) {
            self.order.remove(pos);
        }
        true
    }
}

fn attach_devenv_merged(
    path: &Path,
    from_start: bool,
    merged_from: Option<u64>,
    raw: bool,
) -> Result<LogFollower> {
    if let Some(offset) = merged_from {
        let mut follower = LogFollower::open_from_offset(path, offset)?;
        for line in follower.poll_lines()? {
            emit_line(
                raw,
                &format_process_line(DEVENV_STREAM, DEVENV_STREAM.len(), &line),
            )?;
        }
        return Ok(follower);
    }

    if from_start {
        return LogFollower::open_at_end(path);
    }

    let (follower, lines) = LogFollower::open_with_tail(path, LOG_TAIL_LINES)?;
    for line in lines {
        emit_line(
            raw,
            &format_process_line(DEVENV_STREAM, DEVENV_STREAM.len(), &line),
        )?;
    }
    Ok(follower)
}

fn emit_line(raw: bool, line: &str) -> Result<()> {
    let mut out = io::stdout();
    if raw {
        write!(out, "{line}\r\n")?;
    } else {
        writeln!(out, "{line}")?;
    }
    out.flush().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netns_alive_rejects_missing_and_low_pids() {
        assert!(!netns_alive(0));
        assert!(!netns_alive(1));
        assert!(!netns_alive(4_294_967_293));
        assert!(netns_alive(std::process::id()));
    }

    #[test]
    fn devenv_failure_lines_are_classified() {
        use DevenvSeverity::*;
        assert_eq!(
            devenv_severity("✖ Running processes in 10.0s (failed)"),
            Some(Failure)
        );
        assert_eq!(
            devenv_severity("  \u{1b}[31m×\u{1b}[0m Process tasks failed"),
            Some(Failure)
        );
        assert_eq!(
            devenv_severity("be: process exit: restart rate limit exceeded"),
            Some(Failure)
        );
        assert_eq!(devenv_severity("  Process exited (failure)"), Some(Restart));
        assert_eq!(
            devenv_severity("Process exited (Failure), restarting"),
            Some(Restart)
        );
        assert_eq!(devenv_severity("✓ Running devenv:enterShell in 17ms"), None);
        assert_eq!(devenv_severity("fatal: cannot connect"), None);
        assert_eq!(strip_ansi("\u{1b}[31;1merror:\u{1b}[0m x"), "error: x");
    }

    #[test]
    fn cross_dedup_ignores_devenv_indent() {
        let mut d = CrossDeduper::new(8);
        assert!(d.take_process("fatal: db"));
        assert!(!d.take_merged("  fatal: db"));
        assert!(d.take_merged("  other"));
        assert!(!d.take_process("other"));
    }

    #[test]
    fn cross_dedup_suppresses_echo_either_order() {
        let mut d = CrossDeduper::new(8);
        assert!(d.take_process("hello"));
        assert!(!d.take_merged("hello"));

        let mut d = CrossDeduper::new(8);
        assert!(d.take_merged("hello"));
        assert!(!d.take_process("hello"));
    }

    #[test]
    fn cross_dedup_keeps_unique_lines_and_legit_repeats() {
        let mut d = CrossDeduper::new(8);
        assert!(d.take_merged("nix build"));
        assert!(d.take_process("app ready"));
        assert!(!d.take_merged("app ready"));
        assert!(d.take_process("app ready"));
        assert!(d.take_merged("supervisor only"));
    }
}
