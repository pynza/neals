use crate::state::{BoundRoute, BoundTarget};
use anyhow::{bail, Context, Result};
use nix::libc;
use nix::sched::{setns, CloneFlags};
use std::fs::File;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::net::{Shutdown, SocketAddr};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::time::sleep;

/// Guest-side resolver address; pasta forwards DNS sent here to the host's resolver.
pub const GUEST_DNS_ADDR: &str = "169.254.1.1";
/// Guest-side address of the host loopback with `NEALS_ALLOW_HOST_LOOPBACK=1`
/// (pasta with `--map-host-loopback`; older pasta maps the default gateway instead).
pub const GUEST_HOST_LOOPBACK_ADDR: &str = "169.254.1.2";
const NETWORK_READY_TIMEOUT: Duration = Duration::from_secs(3);
/// Created by nealsd in the project runtime dir once pasta is up; the guest waits for it.
const NETWORK_READY_FILE: &str = ".network-ready";
/// How long the guest waits for the network before running the command anyway.
const GUEST_NETWORK_WAIT_STEPS: u32 = 200; // x 0.05s = 10s

pub fn network_ready_file(runtime_proj: &Path) -> PathBuf {
    runtime_proj.join(NETWORK_READY_FILE)
}
pub const PROXY_MODE_ARG: &str = "--netns-proxy";

pub fn require_tools() -> Result<()> {
    for (bin, package) in [("bwrap", "bubblewrap"), ("pasta", "passt")] {
        if which(bin).is_none() {
            bail!("nealsd requires `{bin}` on PATH (install the `{package}` package)");
        }
    }
    if !userns_works() {
        bail!(
            "nealsd cannot create a user namespace (bwrap failed); \
             check kernel.userns and that the unit is not blocking it"
        );
    }
    Ok(())
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join(bin);
            p.is_file().then_some(p)
        })
    })
}

pub fn write_resolv_conf(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("resolv.conf");
    std::fs::write(&path, format!("nameserver {GUEST_DNS_ADDR}\n"))
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

pub fn bwrap_command(
    program: &str,
    args: &[String],
    project_dir: &Path,
    runtime_neals: &Path,
    resolv_conf: &Path,
    hosts_file: &Path,
    network_ready: &Path,
) -> Command {
    let uid = nix::unistd::getuid();
    let gid = nix::unistd::getgid();
    // The netns exists as soon as bwrap starts, but pasta attaches to it only afterwards:
    // hold the command until nealsd signals the network is up, so early DNS/HTTP calls work.
    let mut shell = format!(
        "ip link set lo up 2>/dev/null || true; \
         i=0; while [ ! -e {ready} ] && [ $i -lt {GUEST_NETWORK_WAIT_STEPS} ]; do sleep 0.05; i=$((i+1)); done; \
         exec ",
        ready = neals_common::shell_quote(&network_ready.to_string_lossy()),
    );
    shell.push_str(&neals_common::shell_quote(program));
    for a in args {
        shell.push(' ');
        shell.push_str(&neals_common::shell_quote(a));
    }

    let mut cmd = Command::new("bwrap");
    cmd.args(["--die-with-parent", "--unshare-user", "--uid"])
        .arg(uid.to_string())
        .arg("--gid")
        .arg(gid.to_string())
        .args([
            "--unshare-net",
            "--cap-add",
            "CAP_NET_ADMIN",
            "--dev-bind",
            "/",
            "/",
        ]);
    mount_writable_run(&mut cmd, runtime_neals);
    mount_session_runtime(&mut cmd, uid);
    mount_resolv_conf(&mut cmd, resolv_conf);
    mount_hosts_file(&mut cmd, hosts_file);
    cmd.arg("--chdir")
        .arg(project_dir)
        .args(["--", "/bin/sh", "-c"])
        .arg(shell);
    unsafe {
        cmd.pre_exec(clear_caps_for_userns);
    }
    cmd
}

fn mount_writable_run(cmd: &mut Command, runtime_neals: &Path) {
    cmd.arg("--tmpfs").arg("/run");
    let Ok(rel) = runtime_neals.strip_prefix("/run") else {
        return;
    };
    let mut acc = PathBuf::from("/run");
    for c in rel.components() {
        acc.push(c);
        if acc.as_path() != runtime_neals {
            cmd.arg("--dir").arg(&acc);
        }
    }
    cmd.arg("--bind").arg(runtime_neals).arg(runtime_neals);
}

fn mount_session_runtime(cmd: &mut Command, uid: nix::unistd::Uid) {
    let session = PathBuf::from(format!("/run/user/{uid}"));
    if !session.is_dir() {
        return;
    }
    cmd.arg("--dir").arg("/run/user");
    cmd.arg("--bind").arg(&session).arg(&session);
}

fn mount_resolv_conf(cmd: &mut Command, resolv_conf: &Path) {
    mount_etc_file(cmd, resolv_conf, "/etc/resolv.conf");
}

fn mount_hosts_file(cmd: &mut Command, hosts_file: &Path) {
    mount_etc_file(cmd, hosts_file, "/etc/hosts");
}

fn mount_etc_file(cmd: &mut Command, source: &Path, dest_hint: &str) {
    let Ok(dest) = std::fs::canonicalize(dest_hint) else {
        return;
    };
    if let Ok(rel) = dest.strip_prefix("/run") {
        let mut acc = PathBuf::from("/run");
        for c in rel.components() {
            acc.push(c);
            if acc.as_path() != dest {
                cmd.arg("--dir").arg(&acc);
            }
        }
    }
    cmd.arg("--ro-bind").arg(source).arg(&dest);
}

fn clear_caps_for_userns() -> std::io::Result<()> {
    unsafe {
        let _ = libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
            0,
            0,
            0,
        );
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let mut hdr = CapHeader {
        version: 0x2008_0522,
        pid: 0,
    };
    let data = [CapData {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    let rc = unsafe { libc::syscall(libc::SYS_capset, std::ptr::addr_of_mut!(hdr), data.as_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The project's outbound network: a `pasta` process attached to the project netns.
pub struct NetHandle {
    child: Child,
    pub host_loopback: Option<Ipv4Addr>,
}

impl NetHandle {
    pub async fn stop(&self) {
        if let Some(pid) = self.child.id() {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .await;
        }
    }
}

/// `pasta` arguments for the netns of `netns_pid`. Port forwarding is off in every direction:
/// host -> guest traffic goes through nealsd's own `127.53.x.y` forwarders.
pub fn pasta_args(
    netns_pid: u32,
    allow_host_loopback: bool,
    has_map_host_loopback: bool,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "--foreground",
        "--quiet",
        "--config-net",
        "--tcp-ports",
        "none",
        "--udp-ports",
        "none",
        "--tcp-ns",
        "none",
        "--udp-ns",
        "none",
        "--dns-forward",
        GUEST_DNS_ADDR,
    ]
    .map(String::from)
    .to_vec();
    match (allow_host_loopback, has_map_host_loopback) {
        (true, true) => args.extend([
            "--map-host-loopback".into(),
            GUEST_HOST_LOOPBACK_ADDR.into(),
        ]),
        // Older pasta: the default gateway address maps to the host loopback.
        (true, false) => {}
        (false, _) => args.push("--no-map-gw".into()),
    }
    args.push(netns_pid.to_string());
    args
}

/// `--map-host-loopback` arrived in pasta 2024-08; Ubuntu 24.04 ships an older one.
async fn pasta_has_map_host_loopback() -> bool {
    static CACHE: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
    *CACHE
        .get_or_init(|| async {
            Command::new("pasta")
                .arg("--help")
                .stdin(Stdio::null())
                .output()
                .await
                .map(|o| {
                    let text = [o.stdout, o.stderr].concat();
                    String::from_utf8_lossy(&text).contains("--map-host-loopback")
                })
                .unwrap_or(false)
        })
        .await
}

/// Starts pasta for the project netns and waits until it has configured a default route.
/// pasta's own messages go to `log`.
pub async fn start_network(netns_pid: u32, log: &Path) -> Result<NetHandle> {
    let allow = neals_common::allow_host_loopback();
    let has_map = pasta_has_map_host_loopback().await;
    if allow && !has_map {
        eprintln!(
            "nealsd: pasta has no --map-host-loopback (older than 2024-08); \
             guests reach the host loopback via their default gateway address"
        );
    }
    let log_out = neals_common::open_log(log)?;
    let log_err = log_out.try_clone()?;
    let mut child = Command::new("pasta")
        .args(pasta_args(netns_pid, allow, has_map))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        .kill_on_drop(true)
        .spawn()
        .context("spawn pasta")?;

    let deadline = tokio::time::Instant::now() + NETWORK_READY_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            bail!("pasta exited early ({status})");
        }
        if netns_has_default_route(netns_pid) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            // No default route on the host (offline): the namespace stays usable locally.
            eprintln!("nealsd: no default route in netns of pid {netns_pid} after pasta setup");
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let host_loopback = match (allow, has_map) {
        (false, _) => None,
        (true, true) => GUEST_HOST_LOOPBACK_ADDR.parse().ok(),
        (true, false) => netns_default_gateway(netns_pid),
    };
    Ok(NetHandle {
        child,
        host_loopback,
    })
}

fn netns_default_gateway(netns_pid: u32) -> Option<Ipv4Addr> {
    default_gateway(&std::fs::read_to_string(format!("/proc/{netns_pid}/net/route")).ok()?)
}

/// `/proc/<pid>/net/route` stores the gateway as little-endian hex.
fn default_gateway(route: &str) -> Option<Ipv4Addr> {
    route.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 || f[0] == "lo" || f[1] != "00000000" {
            return None;
        }
        let raw = u32::from_str_radix(f[2], 16).ok().filter(|&g| g != 0)?;
        Some(Ipv4Addr::from(raw.to_le_bytes()))
    })
}

fn netns_has_default_route(netns_pid: u32) -> bool {
    let v4 = std::fs::read_to_string(format!("/proc/{netns_pid}/net/route")).unwrap_or_default();
    let v6 =
        std::fs::read_to_string(format!("/proc/{netns_pid}/net/ipv6_route")).unwrap_or_default();
    has_default_route(&v4, &v6)
}

/// Parses `/proc/<pid>/net/route` and `/proc/<pid>/net/ipv6_route` for a non-loopback default.
fn has_default_route(v4: &str, v6: &str) -> bool {
    let v4_default = v4.lines().skip(1).any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        f.len() > 1 && f[0] != "lo" && f[1] == "00000000"
    });
    let v6_default = v6.lines().any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        f.len() == 10 && f[0].bytes().all(|b| b == b'0') && f[1] == "00" && f[9] != "lo"
    });
    v4_default || v6_default
}

pub fn find_nealsd_exe() -> Result<PathBuf> {
    if let Ok(env_path) = std::env::var("NEALSD_BIN") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(found) = nealsd_near(&exe) {
            return Ok(found);
        }
    }
    which("nealsd").context("failed to locate the nealsd binary")
}

fn nealsd_near(exe: &Path) -> Option<PathBuf> {
    if exe.file_name().and_then(|n| n.to_str()) == Some("nealsd") {
        return Some(exe.to_path_buf());
    }
    exe.ancestors()
        .take(8)
        .map(|dir| dir.join("nealsd"))
        .find(|candidate| candidate.is_file())
}

pub fn start_proxies(bound: &[BoundRoute], netns_pid: u32) -> Result<Vec<Child>> {
    let exe = find_nealsd_exe()?;
    let mut helpers = Vec::new();
    for route in bound {
        let BoundTarget::Tcp {
            host_ip,
            host_port,
            guest_port,
        } = route.target
        else {
            continue;
        };
        let listener = std::net::TcpListener::bind(SocketAddr::from((host_ip, host_port)))
            .with_context(|| format!("bind {host_ip}:{host_port}"))?;
        let child = Command::new(&exe)
            .args([
                PROXY_MODE_ARG,
                &netns_pid.to_string(),
                &guest_port.to_string(),
            ])
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawn netns proxy for {host_ip}:{host_port}"))?;
        helpers.push(child);
    }
    Ok(helpers)
}

pub fn run_proxy_helper(netns_pid: u32, guest_port: u16) -> Result<()> {
    let userns = File::open(format!("/proc/{netns_pid}/ns/user"))
        .with_context(|| format!("open userns of pid {netns_pid}"))?;
    let netns = File::open(format!("/proc/{netns_pid}/ns/net"))
        .with_context(|| format!("open netns of pid {netns_pid}"))?;
    setns(userns.as_fd(), CloneFlags::CLONE_NEWUSER).context("setns CLONE_NEWUSER")?;
    setns(netns.as_fd(), CloneFlags::CLONE_NEWNET).context("setns CLONE_NEWNET")?;

    let listener = unsafe { std::net::TcpListener::from_raw_fd(0) };
    let guest = SocketAddr::from(([127, 0, 0, 1], guest_port));
    loop {
        match listener.accept() {
            Ok((client, _)) => {
                std::thread::spawn(move || {
                    if let Err(err) = splice(client, guest) {
                        eprintln!("nealsd: netns proxy → {guest}: {err:#}");
                    }
                });
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                ) => {}
            Err(err) => return Err(err).context("accept on the inherited host listener"),
        }
    }
}

fn splice(client: std::net::TcpStream, guest: SocketAddr) -> Result<()> {
    let server =
        std::net::TcpStream::connect(guest).with_context(|| format!("connect {guest} in netns"))?;
    let mut client_read = client.try_clone().context("clone client socket")?;
    let mut server_write = server.try_clone().context("clone guest socket")?;
    let upstream = std::thread::spawn(move || {
        let _ = std::io::copy(&mut client_read, &mut server_write);
        let _ = server_write.shutdown(Shutdown::Write);
    });
    let (mut server_read, mut client_write) = (server, client);
    let _ = std::io::copy(&mut server_read, &mut client_write);
    let _ = client_write.shutdown(Shutdown::Write);
    let _ = upstream.join();
    Ok(())
}

pub fn netns_pid_for_bwrap(bwrap_pid: u32) -> Option<u32> {
    let path = format!("/proc/{bwrap_pid}/task/{bwrap_pid}/children");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Some(child) = raw.split_whitespace().next() {
            if let Ok(pid) = child.parse::<u32>() {
                return Some(pid);
            }
        }
    }
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{bwrap_pid}/task")) {
        for task in tasks.flatten() {
            let children = task.path().join("children");
            if let Ok(raw) = std::fs::read_to_string(children) {
                if let Some(child) = raw.split_whitespace().next() {
                    if let Ok(pid) = child.parse::<u32>() {
                        return Some(pid);
                    }
                }
            }
        }
    }
    None
}

pub async fn wait_netns_pid(bwrap_pid: u32) -> Result<u32> {
    for _ in 0..50 {
        if let Some(pid) = netns_pid_for_bwrap(bwrap_pid) {
            return Ok(pid);
        }
        sleep(Duration::from_millis(20)).await;
    }
    bail!("timed out waiting for process inside bwrap netns (pid {bwrap_pid})")
}

pub fn userns_works() -> bool {
    let uid = nix::unistd::getuid();
    let gid = nix::unistd::getgid();
    let mut cmd = std::process::Command::new("bwrap");
    cmd.args([
        "--unshare-user",
        "--uid",
        &uid.to_string(),
        "--gid",
        &gid.to_string(),
        "--unshare-net",
        "--dev-bind",
        "/",
        "/",
        "--",
        "true",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(clear_caps_for_userns);
    }
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_gateway_parses_little_endian_hex() {
        let route = "Iface\tDestination\tGateway \tFlags\n\
                     lo\t00000000\t0101A8C0\t0003\n\
                     wlp0s20f3\t0001A8C0\t00000000\t0001\n\
                     wlp0s20f3\t00000000\t0101A8C0\t0003\n";
        assert_eq!(default_gateway(route), Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(default_gateway("Iface\tDestination\tGateway\n"), None);
    }

    #[test]
    fn pasta_args_disable_forwarding_and_pick_loopback_mode() {
        let off = pasta_args(42, false, true);
        for pair in [
            ["--tcp-ports", "none"],
            ["--udp-ports", "none"],
            ["--tcp-ns", "none"],
            ["--udp-ns", "none"],
            ["--dns-forward", GUEST_DNS_ADDR],
        ] {
            assert!(
                off.windows(2).any(|w| w == pair),
                "{pair:?} missing: {off:?}"
            );
        }
        assert!(off.contains(&"--no-map-gw".to_string()));
        assert_eq!(off.last().unwrap(), "42");

        let on = pasta_args(42, true, true);
        assert!(on
            .windows(2)
            .any(|w| w == ["--map-host-loopback", GUEST_HOST_LOOPBACK_ADDR]));
        assert!(!on.contains(&"--no-map-gw".to_string()));

        let on_old = pasta_args(42, true, false);
        assert!(!on_old
            .iter()
            .any(|a| a == "--no-map-gw" || a == "--map-host-loopback"));
    }

    #[test]
    fn default_route_detection() {
        let v4_hdr =
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n";
        let v4_default =
            format!("{v4_hdr}wlp0s20f3\t00000000\tFE01A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n");
        let v4_subnet =
            format!("{v4_hdr}wlp0s20f3\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n");
        let zeros = "00000000000000000000000000000000";
        let v6_default = format!("{zeros} 00 {zeros} 00 fe800000000000000000000000000001 00000258 00000001 00000000 00000003 wlp0s20f3\n");
        let v6_lo_only =
            format!("{zeros} 00 {zeros} 00 {zeros} ffffffff 00000001 00000000 00200200 lo\n");
        assert!(has_default_route(&v4_default, ""));
        assert!(!has_default_route(&v4_subnet, ""));
        assert!(has_default_route(v4_hdr, &v6_default));
        assert!(!has_default_route(v4_hdr, &v6_lo_only));
        assert!(!has_default_route("", ""));
    }

    #[test]
    fn nealsd_near_finds_binary_from_cargo_test_layouts() {
        let root = std::env::temp_dir().join(format!("nealsd-near-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("debug/nealsd");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, b"").unwrap();

        let deps = root.join("debug/deps/ipc_flow-deadbeef");
        assert_eq!(nealsd_near(&deps).as_deref(), Some(bin.as_path()));

        let nested = root.join("debug/build/nealsd/cafef00d/out/ipc_flow-cafef00d");
        assert_eq!(nealsd_near(&nested).as_deref(), Some(bin.as_path()));

        assert_eq!(nealsd_near(&bin).as_deref(), Some(bin.as_path()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolv_conf_is_bound_after_the_run_tmpfs() {
        if std::fs::canonicalize("/etc/resolv.conf").is_err() {
            return;
        }
        let resolv = Path::new("/run/neals/demo/resolv.conf");
        let hosts = Path::new("/run/neals/demo/hosts");
        let cmd = bwrap_command(
            "true",
            &[],
            Path::new("/tmp"),
            Path::new("/run/neals"),
            resolv,
            hosts,
            Path::new("/run/neals/demo/.network-ready"),
        );
        let argv: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        let tmpfs = argv
            .windows(2)
            .position(|w| w == ["--tmpfs", "/run"])
            .expect("bwrap should mount a writable tmpfs on /run");
        let bind = argv
            .windows(2)
            .position(|w| w[0] == "--ro-bind" && w[1] == resolv.to_string_lossy())
            .expect("bwrap should bind the generated resolv.conf");
        assert!(bind > tmpfs, "resolv.conf bound before the tmpfs: {argv:?}");
        let hosts_bind = argv
            .windows(2)
            .position(|w| w[0] == "--ro-bind" && w[1] == hosts.to_string_lossy())
            .expect("bwrap should bind the generated hosts file");
        assert!(hosts_bind > tmpfs, "hosts bound before the tmpfs: {argv:?}");
        let shell = argv.last().unwrap();
        assert!(
            shell.contains("/run/neals/demo/.network-ready") && shell.ends_with("exec true"),
            "guest should wait for the network before exec: {shell}"
        );

        let uid = nix::unistd::getuid();
        let session = format!("/run/user/{uid}");
        if Path::new(&session).is_dir() {
            let session_bind = argv
                .windows(2)
                .position(|w| w[0] == "--bind" && w[1] == session)
                .expect("bwrap should bind the session /run/user/<uid>");
            assert!(
                session_bind > tmpfs,
                "session runtime bound before the tmpfs: {argv:?}"
            );
        }
    }
}
