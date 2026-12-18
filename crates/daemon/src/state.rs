use crate::hosts;
use crate::netns::NetHandle;
use crate::ports::LoopbackLeases;
use crate::proxy::HttpProxy;
use neals_common::{service_host_name, ProjectExit, ProjectRuntime, Registry, ServiceRuntime};
use nix::errno::Errno;
use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio::process::Child;
use tokio::time::{timeout, Duration};

fn http_url(host: &str, proxy_port: u16) -> String {
    if proxy_port == 80 {
        format!("http://{host}/")
    } else {
        format!("http://{host}:{proxy_port}/")
    }
}

fn tcp_address(host_ip: Ipv4Addr, host_port: u16, guest_port: u16) -> String {
    if host_port == guest_port {
        format!("{host_ip}:{host_port}")
    } else {
        format!("{host_ip}:{host_port} (guest :{guest_port})")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundTarget {
    Unix {
        socket_file: String,
    },
    Tcp {
        host_ip: Ipv4Addr,
        host_port: u16,
        guest_port: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundRoute {
    pub service: String,
    pub target: BoundTarget,
    pub proxy: bool,
}

impl BoundRoute {
    pub fn public_host(&self, project: &str) -> String {
        format!("{}.{project}.localhost", self.service)
    }

    pub fn dns_name(&self, project: &str) -> String {
        service_host_name(project, &self.service)
    }

    pub fn to_runtime(&self, project: &str, proxy_port: u16) -> ServiceRuntime {
        let host = self.dns_name(project);
        match &self.target {
            BoundTarget::Unix { .. } => ServiceRuntime {
                name: self.service.clone(),
                host,
                address: String::new(),
                url: http_url(&self.public_host(project), proxy_port),
                guest_port: None,
            },
            BoundTarget::Tcp {
                host_ip,
                host_port,
                guest_port,
            } if self.proxy => ServiceRuntime {
                name: self.service.clone(),
                host,
                address: tcp_address(*host_ip, *host_port, *guest_port),
                url: http_url(&self.public_host(project), proxy_port),
                guest_port: Some(*guest_port),
            },
            BoundTarget::Tcp {
                host_ip,
                host_port,
                guest_port,
            } => ServiceRuntime {
                name: self.service.clone(),
                host,
                address: tcp_address(*host_ip, *host_port, *guest_port),
                url: String::new(),
                guest_port: Some(*guest_port),
            },
        }
    }

    pub fn host_ip(&self) -> Option<Ipv4Addr> {
        match self.target {
            BoundTarget::Tcp { host_ip, .. } => Some(host_ip),
            BoundTarget::Unix { .. } => None,
        }
    }

    pub fn tcp_port(&self) -> Option<u16> {
        match self.target {
            BoundTarget::Tcp { host_port, .. } => Some(host_port),
            BoundTarget::Unix { .. } => None,
        }
    }

    pub fn guest_tcp_port(&self) -> Option<u16> {
        match self.target {
            BoundTarget::Tcp { guest_port, .. } => Some(guest_port),
            BoundTarget::Unix { .. } => None,
        }
    }
}

pub struct RunningProject {
    pub name: String,
    pub child: Child,
    pub pid: u32,
    pub netns_pid: u32,
    pub started_at: Instant,
    pub bound: Vec<BoundRoute>,
    pub project_path: PathBuf,
    pub net: NetHandle,
    pub _proxy_helpers: Vec<Child>,
}

pub struct ExitRecord {
    pub status: String,
    pub at: Instant,
}

#[derive(Default)]
pub struct AppState {
    pub projects: HashMap<String, RunningProject>,
    pub exits: HashMap<String, ExitRecord>,
    pub http: HttpProxy,
    pub leases: LoopbackLeases,
}

impl AppState {
    pub fn status(&self) -> Vec<ProjectRuntime> {
        let proxy_port = self.http.http_addr().map_or(2015, |a| a.port());
        self.projects
            .values()
            .map(|p| ProjectRuntime {
                name: p.name.clone(),
                pid: p.pid,
                netns_pid: p.netns_pid,
                uptime_secs: p.started_at.elapsed().as_secs(),
                services: p
                    .bound
                    .iter()
                    .map(|r| r.to_runtime(&p.name, proxy_port))
                    .collect(),
            })
            .collect()
    }

    pub fn exited(&self) -> Vec<ProjectExit> {
        let mut exits: Vec<ProjectExit> = self
            .exits
            .iter()
            .map(|(name, rec)| ProjectExit {
                name: name.clone(),
                status: rec.status.clone(),
                secs_ago: rec.at.elapsed().as_secs(),
            })
            .collect();
        exits.sort_by(|a, b| a.name.cmp(&b.name));
        exits
    }

    pub fn is_running(&self, name: &str) -> bool {
        self.projects.contains_key(name)
    }

    pub fn bound_snapshot(&self) -> Vec<(String, Vec<BoundRoute>)> {
        self.projects
            .values()
            .map(|p| (p.name.clone(), p.bound.clone()))
            .collect()
    }

    pub fn proxy_snapshot(&self) -> Vec<(String, Vec<BoundRoute>)> {
        self.projects
            .values()
            .filter_map(|p| {
                let proxied: Vec<_> = p.bound.iter().filter(|r| r.proxy).cloned().collect();
                if proxied.is_empty() {
                    None
                } else {
                    Some((p.name.clone(), proxied))
                }
            })
            .collect()
    }

    pub fn sync_hosts(&self) {
        let snapshot = self.bound_snapshot();
        if let Err(err) = hosts::sync_host_aliases(&snapshot) {
            eprintln!("nealsd: hosts sync: {err:#}");
        }
    }

    /// Clears what a previous, uncleanly terminated daemon left behind: project processes that
    /// outlived it and its host DNS aliases. Must run before any project is started.
    pub async fn reconcile(&self) {
        let projects = Registry::load().map(|r| r.projects).unwrap_or_default();
        for project in projects {
            if let Ok(runtime) = crate::paths::project_runtime_dir(&project.name) {
                sweep_project_processes(&runtime).await;
            }
        }
        self.sync_hosts();
    }

    pub async fn finish_cleanup(&mut self, running: &RunningProject) {
        if let Ok(runtime) = crate::paths::project_runtime_dir(&running.name) {
            sweep_project_processes(&runtime).await;
        }
        running.net.stop().await;
        for route in &running.bound {
            if let Some(ip) = route.host_ip() {
                self.leases.release(ip);
            }
        }
        let _ = crate::paths::cleanup_neals_dir(&running.project_path);
        let snapshot = self.proxy_snapshot();
        self.http.apply_routes(&snapshot);
        self.sync_hosts();
    }

    pub async fn stop(&mut self, name: &str) -> Result<(), String> {
        self.exits.remove(name);
        let Some(mut running) = self.projects.remove(name) else {
            return Err(format!("project `{name}` is not running"));
        };
        stop_process_group(running.pid, &mut running.child).await;
        self.finish_cleanup(&running).await;
        Ok(())
    }

    pub async fn reap_exited(&mut self) {
        let mut dead = Vec::new();
        for (name, project) in self.projects.iter_mut() {
            match project.child.try_wait() {
                Ok(Some(status)) => {
                    eprintln!("project `{name}` exited unexpectedly ({status}); cleaning up");
                    dead.push((name.clone(), status.to_string()));
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!("try_wait `{name}`: {err}; cleaning up");
                    dead.push((name.clone(), format!("unknown ({err})")));
                }
            }
        }
        for (name, status) in dead {
            if let Some(running) = self.projects.remove(&name) {
                self.finish_cleanup(&running).await;
            }
            self.exits.insert(
                name,
                ExitRecord {
                    status,
                    at: Instant::now(),
                },
            );
        }
    }

    pub async fn stop_all(&mut self) {
        let names: Vec<String> = self.projects.keys().cloned().collect();
        for name in names {
            let _ = self.stop(&name).await;
        }
        self.http.shutdown();
    }
}

fn signal_group(pid: u32, signal: Signal) {
    let pgid = match i32::try_from(pid) {
        Ok(pgid) if pgid > 1 => pgid,
        _ => {
            eprintln!("refusing to signal process group {pid}");
            return;
        }
    };
    match killpg(Pid::from_raw(pgid), signal) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(err) => eprintln!("killpg({pgid}, {signal:?}): {err}"),
    }
}

fn signal_pid(pid: u32, signal: Signal) {
    if pid <= 1 {
        return;
    }
    match kill(Pid::from_raw(pid as i32), signal) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(err) => eprintln!("kill({pid}, {signal:?}): {err}"),
    }
}

fn signal_pids(pids: &[u32], signal: Signal) {
    for &pid in pids {
        signal_pid(pid, signal);
    }
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn collect_descendants(root: u32) -> Vec<u32> {
    let mut descendants = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([root]);
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) else {
            continue;
        };
        for token in raw.split_whitespace() {
            if let Ok(child) = token.parse::<u32>() {
                if seen.insert(child) {
                    descendants.push(child);
                    queue.push(child);
                }
            }
        }
    }
    descendants
}

async fn wait_pids_gone(pids: &[u32], deadline: Duration) -> Vec<u32> {
    let mut alive: Vec<u32> = pids.to_vec();
    let start = Instant::now();
    while !alive.is_empty() && start.elapsed() < deadline {
        alive.retain(|pid| pid_alive(*pid));
        if !alive.is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    alive
}

fn find_stragglers(runtime: &Path) -> Vec<u32> {
    let marker = format!("NEALS_RUNTIME={}", runtime.display());
    let mut hits = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return hits;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        if env
            .split(|b| *b == 0)
            .any(|chunk| chunk == marker.as_bytes())
        {
            hits.push(pid);
        }
    }
    hits
}

async fn sweep_project_processes(runtime: &Path) {
    let strays = find_stragglers(runtime);
    if strays.is_empty() {
        return;
    }
    eprintln!(
        "sweeping {} stray process(es) still carrying NEALS_RUNTIME={}",
        strays.len(),
        runtime.display()
    );
    signal_pids(&strays, Signal::SIGTERM);
    let alive = wait_pids_gone(&strays, Duration::from_secs(2)).await;
    if !alive.is_empty() {
        signal_pids(&alive, Signal::SIGKILL);
        let _ = wait_pids_gone(&alive, Duration::from_secs(2)).await;
    }
}

pub(crate) async fn stop_process_group(pid: u32, child: &mut Child) {
    let marked = collect_descendants(pid);
    signal_group(pid, Signal::SIGTERM);
    signal_pids(&marked, Signal::SIGTERM);

    if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
        let mut all = marked.clone();
        all.extend(collect_descendants(pid));
        signal_group(pid, Signal::SIGKILL);
        signal_pids(&all, Signal::SIGKILL);
        let _ = child.start_kill();
        let _ = timeout(Duration::from_secs(2), child.wait()).await;
    }

    let survivors = wait_pids_gone(&marked, Duration::from_secs(3)).await;
    if !survivors.is_empty() {
        eprintln!(
            "project tree did not exit after TERM; killing {} straggler(s)",
            survivors.len()
        );
        signal_pids(&survivors, Signal::SIGKILL);
        let _ = wait_pids_gone(&survivors, Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    /// Guards the bug that made `neals down` a no-op: shelling out to `kill -TERM -<pid>` let
    /// procps eat the negative pid as an option, so the project tree kept running.
    #[tokio::test]
    async fn stop_process_group_reaches_grandchildren() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 300 & echo $!; wait")
            .stdout(std::process::Stdio::piped());
        cmd.process_group(0);

        let mut child = cmd.spawn().expect("spawn sh");
        let pid = child.id().expect("sh pid");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let grandchild: u32 = lines
            .next_line()
            .await
            .expect("read pid")
            .expect("pid line")
            .trim()
            .parse()
            .expect("parse pid");
        assert!(alive(grandchild), "grandchild should start alive");

        stop_process_group(pid, &mut child).await;

        for _ in 0..40 {
            if !alive(grandchild) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        signal_group(grandchild, Signal::SIGKILL);
        panic!("grandchild {grandchild} survived stop_process_group");
    }

    /// devenv setsid()s every task process, so leaves live outside bwrap's process group
    /// and used to survive `down` as orphans holding the mysql datadir lock.
    #[tokio::test]
    async fn stop_process_group_reaches_setsid_descendants() {
        let marker = std::env::temp_dir().join(format!("neals-setsid-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let script = format!(
            "setsid sh -c 'echo $$ > {}; exec sleep 300' & wait",
            marker.display()
        );
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd.process_group(0);

        let mut child = cmd.spawn().expect("spawn sh");
        let pid = child.id().expect("sh pid");

        // Wait for the setsid'd sleep to write its own pid (it is a session leader now).
        let mut leaf = None;
        for _ in 0..60 {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                leaf = text.trim().parse::<u32>().ok();
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let leaf = leaf.expect("setsid descendant should report its pid");
        assert!(alive(leaf), "leaf should start alive");
        assert_ne!(
            leaf, pid,
            "leaf must sit in its own session for this test to bite"
        );

        stop_process_group(pid, &mut child).await;
        assert!(
            !alive(leaf),
            "setsid'd leaf {leaf} survived stop_process_group"
        );
    }
}
