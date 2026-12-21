use crate::daemon_client::find_nealsd;
use crate::style;
use anyhow::Result;
use neals_common::{
    allow_host_loopback, config_dir, ensure_dir, runtime_dir, state_dir, state_hosts_path,
    system_hosts_path, ALLOW_HOST_LOOPBACK_ENV, BEGIN_MARKER, HOST_LOOPBACK_NAME,
    SYSTEM_DAEMON_SOCKET, SYSTEM_HOSTS_MIRROR,
};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

struct Check {
    name: &'static str,
    ok: bool,
    required: bool,
    detail: String,
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: true,
            required: true,
            detail: detail.into(),
        }
    }

    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: false,
            required: true,
            detail: detail.into(),
        }
    }

    fn warn(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: false,
            required: false,
            detail: detail.into(),
        }
    }

    fn info(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: true,
            required: false,
            detail: detail.into(),
        }
    }
}

pub fn run_doctor() -> Result<ExitCode> {
    let checks = vec![
        check_self(),
        check_nealsd(),
        check_on_path("nix", &["--version"], true),
        check_devenv(),
        check_on_path("bwrap", &["--version"], true),
        check_on_path("pasta", &["--version"], true),
        check_on_path("nsenter", &["--version"], true),
        check_system_daemon(),
        check_http(),
        check_dir_writable("config", config_dir()?),
        check_dir_writable("state", state_dir()?),
        check_dir_writable("runtime", runtime_dir()?),
        check_hosts_path_unit(),
        check_hosts_sync(),
        check_host_loopback(),
        check_skill(),
        check_daemon_ping(),
    ];

    let name_w = checks.iter().map(|c| c.name.len()).max().unwrap_or(1);
    let mut failed = 0usize;
    for check in &checks {
        if !check.ok && check.required {
            failed += 1;
        }
        let mark = style::format_mark(check.ok, check.required);
        println!("{mark}  {:name_w$}  {}", check.name, check.detail);
    }

    if failed == 0 {
        style::print_ok("all required checks passed");
        Ok(ExitCode::SUCCESS)
    } else {
        style::print_err(&format!("{failed} required check(s) failed"));
        Ok(ExitCode::FAILURE)
    }
}

fn check_self() -> Check {
    match std::env::current_exe() {
        Ok(path) => Check::ok("neals", path.display().to_string()),
        Err(err) => Check::fail("neals", format!("cannot resolve current exe: {err}")),
    }
}

fn check_nealsd() -> Check {
    let path = find_nealsd();
    if path.is_file() || which_exists(&path) {
        Check::ok("nealsd", path.display().to_string())
    } else {
        Check::fail(
            "nealsd",
            format!("{} not found (next to neals or on PATH)", path.display()),
        )
    }
}

fn which_exists(cmd: &Path) -> bool {
    let Some(name) = cmd.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if cmd.components().count() > 1 {
        return false;
    }
    Command::new("sh")
        .args(["-c", &format!("command -v {name} >/dev/null 2>&1")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn check_on_path(name: &'static str, version_args: &[&str], required: bool) -> Check {
    match Command::new(name).args(version_args).output() {
        Ok(output) => {
            let text = {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stdout.trim().is_empty() {
                    stderr
                } else {
                    stdout
                }
            };
            let detail = text.lines().next().unwrap_or("(no version)").trim();
            if output.status.success() || !detail.is_empty() {
                let mut c = Check::ok(name, detail.to_string());
                c.required = required;
                c
            } else {
                let mut c = Check::fail(name, format!("exited {status}", status = output.status));
                c.required = required;
                c
            }
        }
        Err(err) => {
            let mut c = Check::fail(name, format!("not on PATH ({err})"));
            c.required = required;
            c
        }
    }
}

fn check_devenv() -> Check {
    let v = check_on_path("devenv", &["version"], true);
    if v.ok {
        v
    } else {
        check_on_path("devenv", &["--version"], true)
    }
}

fn check_system_daemon() -> Check {
    if Path::new(SYSTEM_DAEMON_SOCKET).exists() {
        Check::info("system", SYSTEM_DAEMON_SOCKET)
    } else {
        Check::warn("system", "ad-hoc mode; see contrib/systemd/")
    }
}

fn check_hosts_path_unit() -> Check {
    if !Command::new("systemctl")
        .args(["is-enabled", "--quiet", "neals-hosts-sync.path"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Check::warn(
            "hosts-sync",
            "neals-hosts-sync.path not enabled (packaged install enables it)",
        );
    }
    let failed = Command::new("systemctl")
        .args(["is-failed", "--quiet", "neals-hosts-sync.path"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if failed {
        return Check::warn(
            "hosts-sync",
            "neals-hosts-sync.path is failed — run: sudo systemctl reset-failed neals-hosts-sync.path && sudo systemctl restart neals-hosts-sync.path",
        );
    }
    if Path::new(SYSTEM_HOSTS_MIRROR).is_file() {
        Check::ok(
            "hosts-sync",
            format!("path unit enabled; mirror {SYSTEM_HOSTS_MIRROR}"),
        )
    } else {
        Check::info(
            "hosts-sync",
            "path unit enabled; mirror appears after `neals up`",
        )
    }
}

fn check_hosts_sync() -> Check {
    let Ok(fragment_path) = state_hosts_path() else {
        return Check::warn("hosts", "cannot resolve state dir");
    };
    let fragment = std::fs::read_to_string(&fragment_path).unwrap_or_default();
    if fragment.trim().is_empty() || !fragment.contains(BEGIN_MARKER) {
        return Check::info("hosts", "no TCP aliases yet");
    }
    let system = system_hosts_path();
    let Ok(system_text) = std::fs::read_to_string(&system) else {
        return Check::warn(
            "hosts",
            format!(
                "cannot read {}; enable neals-hosts-sync.path or `sudo neals hosts apply`",
                system.display()
            ),
        );
    };
    let want = fragment.trim();
    if system_text.contains(want) {
        Check::ok("hosts", format!("{} synced", system.display()))
    } else {
        Check::warn(
            "hosts",
            format!(
                "fragment not in {} yet (path unit applies on change; or `sudo neals hosts apply`)",
                system.display()
            ),
        )
    }
}

fn check_http() -> Check {
    if nealsd_http_on("127.0.0.1", 80) == Some(true) {
        return Check::ok("http", "portless");
    }
    for port in 2015u16..2016 + 1024 {
        if nealsd_http_on("127.0.0.1", port) == Some(true) {
            return Check::warn("http", format!("requires :{port} in URLs"));
        }
    }
    Check::warn("http", "nealsd http proxy not listening")
}

fn nealsd_http_on(host: &str, port: u16) -> Option<bool> {
    let sa = (host, port).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&sa, Duration::from_millis(300)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    stream
        .write_all(
            format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .ok()?;
    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf).unwrap_or(0);
    if n == 0 {
        return Some(false);
    }
    let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
    Some(
        head.lines()
            .any(|l| l.starts_with("server:") && l.contains("nealsd")),
    )
}

fn check_dir_writable(label: &'static str, path: PathBuf) -> Check {
    match ensure_dir(&path).and_then(|_| {
        let probe = path.join(".neals-doctor-write-test");
        std::fs::write(&probe, b"ok")?;
        std::fs::remove_file(&probe)?;
        Ok(())
    }) {
        Ok(()) => Check::ok(label, path.display().to_string()),
        Err(err) => Check::fail(label, format!("{} ({err})", path.display())),
    }
}

fn check_daemon_ping() -> Check {
    match crate::daemon_client::ping() {
        Ok(true) => Check::ok("daemon", "responding"),
        Err(err) => Check::fail("daemon", format!("{err:#}")),
        Ok(false) if Path::new(SYSTEM_DAEMON_SOCKET).exists() => {
            let unit = systemctl_unit_hint();
            Check::warn(
                "daemon",
                format!("not responding — journalctl -u {unit} -n 50"),
            )
        }
        Ok(false) => Check::info("daemon", "not running (auto-starts on `neals up`)"),
    }
}

fn check_skill() -> Check {
    match crate::skill::doctor_status() {
        (true, detail) => Check::info("skill", detail),
        (false, detail) => Check::warn("skill", detail),
    }
}

fn check_host_loopback() -> Check {
    if daemon_allows_host_loopback() {
        Check::info(
            "host-loopback",
            format!("allowed as `{HOST_LOOPBACK_NAME}`"),
        )
    } else {
        Check::info("host-loopback", "disabled (default); see docs/services.md")
    }
}

fn daemon_allows_host_loopback() -> bool {
    if allow_host_loopback() {
        return true;
    }
    let Ok(user) = std::env::var("USER") else {
        return false;
    };
    if user.is_empty() {
        return false;
    }
    let unit = format!("nealsd@{user}.service");
    let Ok(output) = Command::new("systemctl")
        .args(["show", "-p", "Environment", "--value", &unit])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .any(|entry| {
            let Some((key, value)) = entry.split_once('=') else {
                return false;
            };
            key == ALLOW_HOST_LOOPBACK_ENV && env_flag_value(value)
        })
}

fn env_flag_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn systemctl_unit_hint() -> String {
    match std::env::var("USER") {
        Ok(u) if !u.is_empty() => format!("\"nealsd@{u}\""),
        _ => "\"nealsd@$USER\"".into(),
    }
}
