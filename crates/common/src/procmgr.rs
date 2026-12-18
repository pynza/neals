//! Client for the devenv (>= 2) native process manager control socket.
//!
//! `devenv up` with the native manager listens on
//! `<devenv.runtime>/processes/native.sock` and speaks newline-delimited JSON:
//! a request `{"command": "list"}` or `{"command": "attach"}`, answered by
//! `{"status": "process_list", "processes": [...]}` or by a stream of
//! `{"event": "snapshot" | "status" | "log", ...}` lines.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProcessInfo {
    pub name: String,
    /// `not_started`, `waiting`, `starting`, `ready`, `stopping`, `stopped`,
    /// `exited` or `gave_up` (kept as text so new phases do not break parsing).
    pub phase: String,
    #[serde(default)]
    pub restart_count: u32,
    #[serde(default)]
    pub ports: Vec<ProcessPort>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProcessPort {
    pub port: u16,
}

/// Event from an `attach` stream (log lines are ignored: neals tails the files).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagerEvent {
    Snapshot(Vec<ProcessInfo>),
    Status(ProcessInfo),
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum RawEvent {
    Snapshot {
        processes: Vec<ProcessInfo>,
    },
    Status {
        info: ProcessInfo,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RawResponse {
    ProcessList {
        processes: Vec<ProcessInfo>,
    },
    Error {
        #[serde(default)]
        message: String,
    },
    #[serde(other)]
    Other,
}

pub fn socket_path(devenv_runtime: &Path) -> PathBuf {
    devenv_runtime.join("processes").join("native.sock")
}

pub fn parse_event(line: &str) -> Option<ManagerEvent> {
    match serde_json::from_str::<RawEvent>(line.trim()).ok()? {
        RawEvent::Snapshot { processes } => Some(ManagerEvent::Snapshot(processes)),
        RawEvent::Status { info } => Some(ManagerEvent::Status(info)),
        RawEvent::Other => None,
    }
}

fn connect(socket: &Path, command: &str) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("failed to connect to {}", socket.display()))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream
        .write_all(format!("{{\"command\":\"{command}\"}}\n").as_bytes())
        .context("failed to send request to devenv process manager")?;
    Ok(stream)
}

pub fn list(socket: &Path) -> Result<Vec<ProcessInfo>> {
    let stream = connect(socket, "list")?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .context("failed to read devenv process manager response")?;
    parse_list(&line)
}

fn parse_list(line: &str) -> Result<Vec<ProcessInfo>> {
    match serde_json::from_str::<RawResponse>(line.trim())
        .with_context(|| format!("unexpected devenv process manager response: {line}"))?
    {
        RawResponse::ProcessList { mut processes } => {
            processes.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(processes)
        }
        RawResponse::Error { message } => bail!("devenv process manager: {message}"),
        RawResponse::Other => bail!("unexpected devenv process manager response: {line}"),
    }
}

pub fn attach(socket: &Path) -> Result<BufReader<UnixStream>> {
    Ok(BufReader::new(connect(socket, "attach")?))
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

    #[test]
    fn parses_snapshot_status_and_skips_logs() {
        let snap = r#"{"event":"snapshot","processes":[{"name":"web","phase":"ready","restart_count":0,"ports":[]}]}"#;
        assert_eq!(
            parse_event(snap),
            Some(ManagerEvent::Snapshot(vec![info("web", "ready", 0)]))
        );
        let status = r#"{"event":"status","info":{"name":"boom","phase":"gave_up","restart_count":2,"ports":[]}}"#;
        assert_eq!(
            parse_event(status),
            Some(ManagerEvent::Status(info("boom", "gave_up", 2)))
        );
        let log = r#"{"event":"log","name":"web","stream":"stdout","line":"hi"}"#;
        assert_eq!(parse_event(log), None);
        assert_eq!(parse_event("not json"), None);
    }

    #[test]
    fn parses_list_sorted_and_errors() {
        let ok = r#"{"status":"process_list","processes":[{"name":"web","phase":"ready","restart_count":0},{"name":"api","phase":"starting","restart_count":1}]}"#;
        assert_eq!(
            parse_list(ok).unwrap(),
            vec![info("api", "starting", 1), info("web", "ready", 0)]
        );
        let err = r#"{"status":"error","message":"boom"}"#;
        assert!(parse_list(err).unwrap_err().to_string().contains("boom"));
        assert!(parse_list("garbage").is_err());
    }

    #[test]
    fn list_and_attach_over_a_real_socket() {
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir().join(format!("neals-procmgr-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("processes")).unwrap();
        let sock = socket_path(&dir);
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for reply in [
                "{\"status\":\"process_list\",\"processes\":[{\"name\":\"web\",\"phase\":\"ready\",\"restart_count\":0}]}\n",
                "{\"event\":\"snapshot\",\"processes\":[]}\n{\"event\":\"status\",\"info\":{\"name\":\"web\",\"phase\":\"starting\",\"restart_count\":1}}\n",
            ] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut req = String::new();
                BufReader::new(conn.try_clone().unwrap())
                    .read_line(&mut req)
                    .unwrap();
                assert!(req.contains("\"command\""));
                conn.write_all(reply.as_bytes()).unwrap();
            }
        });
        assert_eq!(list(&sock).unwrap(), vec![info("web", "ready", 0)]);
        let events: Vec<_> = attach(&sock)
            .unwrap()
            .lines()
            .map_while(|l| l.ok())
            .filter_map(|l| parse_event(&l))
            .collect();
        assert_eq!(
            events,
            vec![
                ManagerEvent::Snapshot(vec![]),
                ManagerEvent::Status(info("web", "starting", 1)),
            ]
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
