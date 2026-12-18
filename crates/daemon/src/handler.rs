use crate::netns::{self, bwrap_command, require_tools, start_proxies, wait_netns_pid};
use crate::paths::{ensure_neals_symlinks, project_runtime_dir};
use crate::state::{stop_process_group, AppState, BoundRoute, BoundTarget, RunningProject};
use neals_common::{
    ensure_dir, env_port_var, open_log, read_neals_services, state_dir, Registry, Request,
    Response, ServiceDecl, ServiceKind, PROTOCOL_VERSION,
};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;

pub async fn handle_request(request: Request, state: &Arc<Mutex<AppState>>) -> Response {
    match request {
        Request::Ping => Response::Pong {
            protocol: PROTOCOL_VERSION,
        },
        Request::Status => {
            let state = state.lock().await;
            Response::Status {
                projects: state.status(),
                exited: state.exited(),
            }
        }
        Request::Up { project } => match up_project(&project, state).await {
            Ok(()) => Response::Ok,
            Err(message) => Response::Error { message },
        },
        Request::Down { project } => {
            let mut state = state.lock().await;
            match state.stop(&project).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
    }
}

async fn up_project(name: &str, state: &Arc<Mutex<AppState>>) -> Result<(), String> {
    {
        let state = state.lock().await;
        if state.is_running(name) {
            return Err(format!("project `{name}` is already running"));
        }
    }

    let project = {
        let registry = Registry::load().map_err(|e| e.to_string())?;
        let project = registry
            .get(name)
            .ok_or_else(|| format!("project `{name}` is not registered"))?
            .clone();
        if !project.path.is_dir() {
            return Err(format!(
                "project `{name}` path is missing: {}",
                project.path.display()
            ));
        }
        project
    };

    require_tools().map_err(|e| e.to_string())?;

    let services = read_neals_services(&project.path).map_err(|e| e.to_string())?;

    let runtime_proj = project_runtime_dir(name).map_err(|e| e.to_string())?;
    ensure_dir(&runtime_proj).map_err(|e| e.to_string())?;
    ensure_neals_symlinks(&project.path, name, &services).map_err(|e| e.to_string())?;

    let bound = {
        let mut state = state.lock().await;
        match bind_services(&mut state, &services) {
            Ok(bound) => bound,
            Err(err) => return Err(err),
        }
    };

    {
        let state = state.lock().await;
        let mut snapshot = state.proxy_snapshot();
        let proxied: Vec<_> = bound.iter().filter(|r| r.proxy).cloned().collect();
        if !proxied.is_empty() {
            snapshot.push((name.to_string(), proxied));
        }
        state.http.apply_routes(&snapshot);
    }

    let log_path = project_log_path(name).map_err(|e| e.to_string())?;
    let log_file = open_log(&log_path).map_err(|e| e.to_string())?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("failed to clone log handle: {e}"))?;

    let (program, args) = up_command();
    let runtime_root = match neals_common::runtime_dir() {
        Ok(p) => p,
        Err(e) => {
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            return Err(format!("runtime dir: {e:#}"));
        }
    };
    let resolv_conf = match netns::write_resolv_conf(&runtime_proj) {
        Ok(p) => p,
        Err(e) => {
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            return Err(format!("resolv.conf: {e:#}"));
        }
    };
    let tcp_services: Vec<String> = bound
        .iter()
        .filter(|r| r.guest_tcp_port().is_some())
        .map(|r| r.service.clone())
        .collect();
    let hosts_file = match crate::hosts::write_guest_hosts(&runtime_proj, name, &tcp_services, None)
    {
        Ok(p) => p,
        Err(e) => {
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            return Err(format!("hosts: {e:#}"));
        }
    };
    let network_ready = netns::network_ready_file(&runtime_proj);
    let _ = std::fs::remove_file(&network_ready);
    let mut cmd = bwrap_command(
        &program,
        &args,
        &project.path,
        &runtime_root,
        &resolv_conf,
        &hosts_file,
        &network_ready,
    );
    let session_runtime = PathBuf::from(format!("/run/user/{}", nix::unistd::getuid()));
    if session_runtime.is_dir() {
        cmd.env("XDG_RUNTIME_DIR", session_runtime);
    }
    cmd.env("NEALS_RUNTIME", &runtime_proj)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    for route in &bound {
        if let Some(guest) = route.guest_tcp_port() {
            cmd.env(env_port_var(&route.service), guest.to_string());
        }
    }

    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            let snapshot = state.proxy_snapshot();
            state.http.apply_routes(&snapshot);
            return Err(format!("failed to spawn `{program}`: {e}"));
        }
    };
    let pid = match child.id() {
        Some(pid) => pid,
        None => {
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            let snapshot = state.proxy_snapshot();
            state.http.apply_routes(&snapshot);
            return Err(format!("spawned `{program}` has no pid"));
        }
    };

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    if let Ok(Some(status)) = child.try_wait() {
        let mut state = state.lock().await;
        release_bound_ports(&mut state, &bound);
        let snapshot = state.proxy_snapshot();
        state.http.apply_routes(&snapshot);
        let tail = last_log_lines(&log_path, 8);
        return Err(format!(
            "project process exited early ({status}){}",
            if tail.is_empty() {
                String::new()
            } else {
                format!("\n{tail}")
            }
        ));
    }
    let netns_pid = match wait_netns_pid(pid).await {
        Ok(p) => p,
        Err(e) => {
            stop_process_group(pid, &mut child).await;
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            let snapshot = state.proxy_snapshot();
            state.http.apply_routes(&snapshot);
            return Err(e.to_string());
        }
    };

    let net = match netns::start_network(netns_pid, &log_path).await {
        Ok(handle) => handle,
        Err(e) => {
            stop_process_group(pid, &mut child).await;
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            let snapshot = state.proxy_snapshot();
            state.http.apply_routes(&snapshot);
            let tail = last_log_lines(&log_path, 4);
            return Err(if tail.is_empty() {
                format!("pasta: {e:#}")
            } else {
                format!("pasta: {e:#}\n{tail}")
            });
        }
    };
    if net.host_loopback.is_some() {
        if let Err(e) =
            crate::hosts::write_guest_hosts(&runtime_proj, name, &tcp_services, net.host_loopback)
        {
            eprintln!(
                "nealsd: {name}: {e:#} (no {})",
                neals_common::HOST_LOOPBACK_NAME
            );
        }
    }
    if let Err(e) = std::fs::write(&network_ready, b"") {
        eprintln!(
            "nealsd: {}: {e} (guest waits 10s for the network)",
            network_ready.display()
        );
    }

    let proxy_helpers = match start_proxies(&bound, netns_pid) {
        Ok(helpers) => helpers,
        Err(e) => {
            net.stop().await;
            stop_process_group(pid, &mut child).await;
            let mut state = state.lock().await;
            release_bound_ports(&mut state, &bound);
            let snapshot = state.proxy_snapshot();
            state.http.apply_routes(&snapshot);
            return Err(format!("{e:#}"));
        }
    };

    let mut state = state.lock().await;
    if state.is_running(name) {
        net.stop().await;
        stop_process_group(pid, &mut child).await;
        release_bound_ports(&mut state, &bound);
        let snapshot = state.proxy_snapshot();
        state.http.apply_routes(&snapshot);
        return Err(format!("project `{name}` is already running"));
    }
    state.exits.remove(name);
    state.projects.insert(
        name.to_string(),
        RunningProject {
            name: name.to_string(),
            child,
            pid,
            netns_pid,
            started_at: Instant::now(),
            bound,
            project_path: project.path,
            net,
            _proxy_helpers: proxy_helpers,
        },
    );
    state.sync_hosts();
    Ok(())
}

fn bind_services(
    state: &mut AppState,
    services: &[ServiceDecl],
) -> Result<Vec<BoundRoute>, String> {
    let mut bound = Vec::with_capacity(services.len());
    for decl in services {
        match bind_one(state, decl) {
            Ok(route) => bound.push(route),
            Err(err) => {
                release_bound_ports(state, &bound);
                return Err(err);
            }
        }
    }
    Ok(bound)
}

fn bind_one(state: &mut AppState, decl: &ServiceDecl) -> Result<BoundRoute, String> {
    match &decl.kind {
        ServiceKind::Unix { socket_file } => Ok(BoundRoute {
            service: decl.service.clone(),
            target: BoundTarget::Unix {
                socket_file: socket_file.clone(),
            },
            proxy: true,
        }),
        ServiceKind::Tcp {
            preferred_port,
            proxy,
        } => {
            let endpoint = state
                .leases
                .allocate(*preferred_port)
                .map_err(|e| format!("TCP endpoint alloc for `{}`: {e}", decl.service))?;

            let guest_port = preferred_port.unwrap_or(endpoint.port);

            Ok(BoundRoute {
                service: decl.service.clone(),
                target: BoundTarget::Tcp {
                    host_ip: endpoint.ip,
                    host_port: endpoint.port,
                    guest_port,
                },
                proxy: *proxy,
            })
        }
    }
}

fn release_bound_ports(state: &mut AppState, bound: &[BoundRoute]) {
    for route in bound {
        if let Some(ip) = route.host_ip() {
            state.leases.release(ip);
        }
    }
}

fn project_log_path(name: &str) -> anyhow::Result<PathBuf> {
    let dir = state_dir()?;
    ensure_dir(&dir)?;
    Ok(dir.join(format!("{name}.log")))
}

fn last_log_lines(path: &Path, n: usize) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().rev().take(n).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn up_command() -> (String, Vec<String>) {
    match std::env::var("NEALS_UP_CMD") {
        Ok(raw) if !raw.trim().is_empty() => {
            let mut parts = raw.split_whitespace().map(str::to_string);
            let program = parts.next().unwrap_or_else(|| "devenv".into());
            (program, parts.collect())
        }
        _ => (
            "devenv".into(),
            vec!["up".into(), "--mode".into(), "all".into()],
        ),
    }
}
