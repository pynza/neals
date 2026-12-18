//! Explicit process lifecycle lines (ready / restarting / failed) from the devenv
//! native process manager, shown between log lines while following a project.

use neals_common::procmgr::{self, ManagerEvent, ProcessInfo};
use owo_colors::OwoColorize;
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const RECONNECT_EVERY: Duration = Duration::from_millis(500);

/// Background `attach` to the process manager socket. Reconnects while the
/// socket is missing (devenv still evaluating) or after the manager restarts.
pub struct StatusWatcher {
    rx: Receiver<ManagerEvent>,
}

impl StatusWatcher {
    pub fn spawn(socket: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || loop {
            if let Ok(reader) = procmgr::attach(&socket) {
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if let Some(event) = procmgr::parse_event(&line) {
                        if tx.send(event).is_err() {
                            return;
                        }
                    }
                }
            }
            thread::sleep(RECONNECT_EVERY);
        });
        Self { rx }
    }

    pub fn drain(&self) -> Vec<ManagerEvent> {
        self.rx.try_iter().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Err,
    Dim,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusLine {
    pub tone: Tone,
    pub text: String,
}

impl StatusLine {
    fn new(tone: Tone, text: String) -> Self {
        Self { tone, text }
    }

    pub fn render(&self, color: bool) -> String {
        if !color {
            return self.text.clone();
        }
        match self.tone {
            Tone::Ok => self.text.green().to_string(),
            Tone::Warn => self.text.yellow().to_string(),
            Tone::Err => self.text.red().bold().to_string(),
            Tone::Dim => self.text.dimmed().to_string(),
        }
    }
}

struct Seen {
    phase: String,
    restarts: u32,
    since: Instant,
}

/// Turns snapshots and status events into one line per meaningful change,
/// plus a single summary once every process has settled.
pub struct PhaseTracker {
    project: String,
    procs: BTreeMap<String, Seen>,
    started: Instant,
    report_durations: bool,
    summary_done: bool,
}

fn settled(phase: &str) -> bool {
    matches!(phase, "ready" | "exited" | "gave_up" | "stopped")
}

fn plural(n: u32, word: &str) -> String {
    match (n, word) {
        (1, _) => format!("{n} {word}"),
        (_, "process") => format!("{n} processes"),
        _ => format!("{n} {word}s"),
    }
}

impl PhaseTracker {
    pub fn new(project: &str, report_durations: bool) -> Self {
        Self {
            project: project.to_string(),
            procs: BTreeMap::new(),
            started: Instant::now(),
            report_durations,
            summary_done: false,
        }
    }

    pub fn on_event(&mut self, event: ManagerEvent) -> Vec<StatusLine> {
        let mut out = Vec::new();
        match event {
            ManagerEvent::Snapshot(list) => {
                for info in &list {
                    // First sight of a ready process: the summary covers it.
                    let quiet = info.phase == "ready" && !self.procs.contains_key(&info.name);
                    let line = self.update(info);
                    if !quiet {
                        out.extend(line);
                    }
                }
            }
            ManagerEvent::Status(info) => out.extend(self.update(&info)),
        }
        out.extend(self.summary());
        out
    }

    fn update(&mut self, info: &ProcessInfo) -> Option<StatusLine> {
        let now = Instant::now();
        let prev = self.procs.get(&info.name);
        if prev.is_some_and(|p| p.phase == info.phase && p.restarts == info.restart_count) {
            return None;
        }
        let prev_restarts = prev.map(|p| p.restarts);
        let prev_since = prev.map(|p| p.since);
        let was_pending = prev
            .is_some_and(|p| matches!(p.phase.as_str(), "starting" | "waiting" | "not_started"));
        self.procs.insert(
            info.name.clone(),
            Seen {
                phase: info.phase.clone(),
                restarts: info.restart_count,
                since: now,
            },
        );

        let name = &info.name;
        let project = &self.project;
        let line = match info.phase.as_str() {
            "starting" => match prev_restarts {
                Some(before) if info.restart_count > before => StatusLine::new(
                    Tone::Warn,
                    format!(
                        "↻ {name} crashed, restarting (restart {})",
                        info.restart_count
                    ),
                ),
                _ => return None,
            },
            "waiting" => StatusLine::new(Tone::Dim, format!("… {name} waiting for dependencies")),
            "ready" => {
                let took = match prev_since {
                    Some(since) if self.report_durations && was_pending => {
                        format!(" ({:.1}s)", now.duration_since(since).as_secs_f32())
                    }
                    _ => String::new(),
                };
                StatusLine::new(Tone::Ok, format!("✔ {name} ready{took}"))
            }
            "exited" => StatusLine::new(Tone::Dim, format!("■ {name} exited")),
            "stopped" => StatusLine::new(Tone::Dim, format!("■ {name} stopped")),
            "gave_up" => {
                let after = if info.restart_count > 0 {
                    format!(" after {}", plural(info.restart_count, "restart"))
                } else {
                    String::new()
                };
                StatusLine::new(
                    Tone::Err,
                    format!("✖ {name} failed{after}; see `neals logs {project} {name}`"),
                )
            }
            "stopping" | "not_started" => return None,
            other => StatusLine::new(Tone::Dim, format!("• {name} {other}")),
        };
        Some(line)
    }

    fn summary(&mut self) -> Option<StatusLine> {
        if self.summary_done
            || self.procs.is_empty()
            || !self.procs.values().all(|p| settled(&p.phase))
        {
            return None;
        }
        self.summary_done = true;
        let total = self.procs.len() as u32;
        let failed: Vec<&str> = self
            .procs
            .iter()
            .filter(|(_, p)| p.phase == "gave_up")
            .map(|(n, _)| n.as_str())
            .collect();
        let project = &self.project;
        if failed.is_empty() {
            let took = if self.report_durations {
                format!(" in {:.1}s", self.started.elapsed().as_secs_f32())
            } else {
                String::new()
            };
            Some(StatusLine::new(
                Tone::Ok,
                format!("✔ {project}: {} up{took}", plural(total, "process")),
            ))
        } else {
            Some(StatusLine::new(
                Tone::Err,
                format!(
                    "✖ {project}: {} of {} failed: {}",
                    failed.len(),
                    plural(total, "process"),
                    failed.join(", ")
                ),
            ))
        }
    }
}

pub fn phase_label(p: &ProcessInfo) -> (Tone, String) {
    let restarts = if p.restart_count > 0 {
        format!(" ({})", plural(p.restart_count, "restart"))
    } else {
        String::new()
    };
    let (tone, mark, label) = match p.phase.as_str() {
        "ready" => (Tone::Ok, "✔", "ready".to_string()),
        "gave_up" => (Tone::Err, "✖", "failed".to_string()),
        "starting" | "waiting" | "not_started" => (Tone::Warn, "↻", p.phase.replace('_', " ")),
        other => (Tone::Dim, "■", other.replace('_', " ")),
    };
    (tone, format!("{mark} {label}{restarts}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, phase: &str, restarts: u32) -> ProcessInfo {
        ProcessInfo {
            name: name.into(),
            phase: phase.into(),
            restart_count: restarts,
            ports: vec![],
        }
    }

    fn texts(lines: Vec<StatusLine>) -> Vec<String> {
        lines.into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn startup_reports_ready_crash_and_summary_once() {
        let mut t = PhaseTracker::new("demo", false);
        let snap = ManagerEvent::Snapshot(vec![
            info("web", "starting", 0),
            info("worker", "starting", 0),
        ]);
        assert!(t.on_event(snap).is_empty());
        assert_eq!(
            texts(t.on_event(ManagerEvent::Status(info("web", "ready", 0)))),
            vec!["✔ web ready"]
        );
        assert_eq!(
            texts(t.on_event(ManagerEvent::Status(info("worker", "starting", 1)))),
            vec!["↻ worker crashed, restarting (restart 1)"]
        );
        assert_eq!(
            texts(t.on_event(ManagerEvent::Status(info("worker", "gave_up", 1)))),
            vec![
                "✖ worker failed after 1 restart; see `neals logs demo worker`",
                "✖ demo: 1 of 2 processes failed: worker",
            ]
        );
        // Summary is printed once; later changes still produce their own line.
        assert_eq!(
            texts(t.on_event(ManagerEvent::Status(info("web", "stopped", 0)))),
            vec!["■ web stopped"]
        );
    }

    #[test]
    fn all_up_summary_and_duplicate_events_are_silent() {
        let mut t = PhaseTracker::new("demo", false);
        let snap = ManagerEvent::Snapshot(vec![info("web", "ready", 0), info("once", "exited", 0)]);
        assert_eq!(
            texts(t.on_event(snap.clone())),
            vec!["■ once exited", "✔ demo: 2 processes up"]
        );
        // A reconnect replays the same snapshot: nothing new to say.
        assert!(t.on_event(snap).is_empty());
    }

    #[test]
    fn timed_tracker_reports_durations() {
        let mut t = PhaseTracker::new("demo", true);
        t.on_event(ManagerEvent::Snapshot(vec![info("web", "starting", 0)]));
        let lines = texts(t.on_event(ManagerEvent::Status(info("web", "ready", 0))));
        assert!(lines[0].starts_with("✔ web ready ("), "{lines:?}");
        assert!(
            lines[1].starts_with("✔ demo: 1 process up in "),
            "{lines:?}"
        );
    }

    #[test]
    fn waiting_and_unknown_phases_are_shown() {
        let mut t = PhaseTracker::new("demo", false);
        assert_eq!(
            texts(t.on_event(ManagerEvent::Status(info("dep", "waiting", 0)))),
            vec!["… dep waiting for dependencies"]
        );
        assert_eq!(
            texts(t.on_event(ManagerEvent::Status(info("dep", "paused", 0)))),
            vec!["• dep paused"]
        );
    }

    #[test]
    fn phase_labels() {
        let label = |n, ph, r| phase_label(&info(n, ph, r));
        assert_eq!(
            label("boom", "gave_up", 2),
            (Tone::Err, "✖ failed (2 restarts)".into())
        );
        assert_eq!(
            label("q", "starting", 1),
            (Tone::Warn, "↻ starting (1 restart)".into())
        );
        assert_eq!(
            label("q", "not_started", 0),
            (Tone::Warn, "↻ not started".into())
        );
        assert_eq!(label("web", "ready", 0), (Tone::Ok, "✔ ready".into()));
        assert_eq!(label("once", "exited", 0), (Tone::Dim, "■ exited".into()));
    }
}
