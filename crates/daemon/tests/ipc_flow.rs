use neals_common::{
    decode_response, encode_request, Project, Registry, Request, Response, PROTOCOL_VERSION,
};
use nealsd::{handle_request, AppState};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

static ENV_LOCK: StdMutex<()> = StdMutex::new(());

fn netns_available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(nealsd::netns::userns_works)
}

macro_rules! require_netns {
    () => {
        if !netns_available() {
            eprintln!("skip: unprivileged user namespaces unavailable");
            return;
        }
    };
}

fn unique_temp(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{}-{}", std::process::id(), nanos))
}

struct TestEnv {
    root: PathBuf,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl TestEnv {
    fn setup() -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = unique_temp("nealsd-test");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let config = root.join("config");
        let state = root.join("state");
        let runtime = root.join("runtime");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        std::env::set_var("XDG_CONFIG_HOME", &config);
        std::env::set_var("XDG_STATE_HOME", &state);
        std::env::set_var("XDG_RUNTIME_DIR", &runtime);
        std::env::set_var("NEALS_UP_CMD", "sleep 3600");
        std::env::set_var("NEALS_HTTP_ADDR", "-");
        std::env::set_var("NEALS_HOSTS_FILE", state.join("etc-hosts"));

        let project_dir = root.join("demo-project");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join("devenv.nix"),
            r#"{
              neals.name = "demo";
              neals.route.backend = "backend.sock";
              neals.route.api = "tcp";
            }"#,
        )
        .unwrap();
        let mut registry = Registry::default();
        registry
            .add(Project {
                name: "demo".into(),
                path: project_dir,
            })
            .unwrap();
        registry.save().unwrap();

        Self {
            root,
            _guard: guard,
        }
    }

    fn add_project(&self, name: &str, devenv_nix: &str) {
        let project_dir = self.root.join(format!("{name}-project"));
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(project_dir.join("devenv.nix"), devenv_nix).unwrap();
        let mut registry = Registry::load().unwrap();
        registry
            .add(Project {
                name: name.into(),
                path: project_dir,
            })
            .unwrap();
        registry.save().unwrap();
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn roundtrip(state: &Arc<Mutex<AppState>>, request: Request) -> Response {
    let response = handle_request(request, state).await;
    let line = neals_common::encode_response(&response).unwrap();
    decode_response(&line).unwrap()
}

fn endpoint_from_address(address: &str) -> (String, u16) {
    let addr = address
        .split_whitespace()
        .next()
        .unwrap_or_else(|| panic!("no addr in: {address}"));
    let (ip, port) = addr
        .rsplit_once(':')
        .unwrap_or_else(|| panic!("no port in: {address}"));
    (ip.to_string(), port.parse().expect("port"))
}

#[tokio::test]
async fn ping_up_status_down() {
    require_netns!();
    let _env = TestEnv::setup();
    let state = Arc::new(Mutex::new(AppState::default()));

    assert_eq!(
        roundtrip(&state, Request::Ping).await,
        Response::Pong {
            protocol: PROTOCOL_VERSION
        }
    );

    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );

    match roundtrip(&state, Request::Status).await {
        Response::Status { projects, .. } => {
            assert_eq!(projects.len(), 1);
            assert_eq!(projects[0].name, "demo");
            assert!(projects[0].pid > 0);
            assert_eq!(projects[0].services.len(), 2);
            assert!(projects[0].services.iter().any(|s| {
                s.name == "backend"
                    && s.host == "demo_backend"
                    && s.address.is_empty()
                    && s.url == "http://backend.demo.localhost:2015/"
            }));
            assert!(projects[0].services.iter().any(|s| {
                s.name == "api"
                    && s.host == "demo_api"
                    && s.address.starts_with("127.53.")
                    && s.url == "http://api.demo.localhost:2015/"
            }));
        }
        other => panic!("expected Status, got {other:?}"),
    }

    let link = _env
        .root
        .join("demo-project")
        .join(".neals")
        .join("backend.sock");
    assert!(link.symlink_metadata().is_ok(), "expected .neals symlink");
    assert!(
        !_env
            .root
            .join("demo-project")
            .join(".neals")
            .join("api")
            .exists(),
        "TCP routes must not create .neals symlinks"
    );

    let log = std::env::var("XDG_STATE_HOME").unwrap();
    let log_path = PathBuf::from(log).join("neals").join("demo.log");
    assert!(log_path.is_file(), "expected log at {}", log_path.display());

    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "demo".into()
            }
        )
        .await,
        Response::Error {
            message: "project `demo` is already running".into()
        }
    );

    assert_eq!(
        roundtrip(
            &state,
            Request::Down {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );

    match roundtrip(&state, Request::Status).await {
        Response::Status { projects, .. } => assert!(projects.is_empty()),
        other => panic!("expected empty Status, got {other:?}"),
    }

    assert_eq!(
        roundtrip(
            &state,
            Request::Down {
                project: "demo".into()
            }
        )
        .await,
        Response::Error {
            message: "project `demo` is not running".into()
        }
    );
}

#[tokio::test]
async fn up_missing_project_errors() {
    let _env = TestEnv::setup();
    let state = Arc::new(Mutex::new(AppState::default()));
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "missing".into()
            }
        )
        .await,
        Response::Error {
            message: "project `missing` is not registered".into()
        }
    );
}

#[tokio::test]
async fn socket_ping_roundtrip() {
    let _env = TestEnv::setup();
    let sock = _env.root.join("runtime").join("neals").join("test.sock");
    fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let state = Arc::new(Mutex::new(AppState::default()));

    let server = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let request = neals_common::decode_request(&line).unwrap();
            let response = handle_request(request, &state).await;
            let encoded = neals_common::encode_response(&response).unwrap();
            writer.write_all(encoded.as_bytes()).await.unwrap();
        })
    };

    let mut client = UnixStream::connect(&sock).await.unwrap();
    client
        .write_all(encode_request(&Request::Ping).unwrap().as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(client).lines();
    let reply = lines.next_line().await.unwrap().unwrap();
    assert_eq!(
        decode_response(&reply).unwrap(),
        Response::Pong {
            protocol: PROTOCOL_VERSION
        }
    );
    server.await.unwrap();
}

#[tokio::test]
async fn reconcile_clears_what_a_dead_daemon_left_behind() {
    let env = TestEnv::setup();
    let hosts = PathBuf::from(std::env::var_os("NEALS_HOSTS_FILE").unwrap());
    fs::write(
        &hosts,
        "127.0.0.1 localhost\n# BEGIN neals\n127.53.0.1 demo_db\n# END neals\n",
    )
    .unwrap();
    let runtime = env.root.join("runtime/neals/demo");
    let spawned = std::process::Command::new("sh")
        .args(["-c", "sleep 300 >/dev/null 2>&1 & echo $!"])
        .env("NEALS_RUNTIME", &runtime)
        .output()
        .unwrap();
    let orphan = String::from_utf8(spawned.stdout)
        .unwrap()
        .trim()
        .to_string();
    let orphan_proc = PathBuf::from("/proc").join(&orphan);
    assert!(orphan_proc.exists(), "orphan should start alive");

    AppState::default().reconcile().await;

    assert!(!orphan_proc.exists(), "orphan {orphan} survived reconcile");
    assert_eq!(
        fs::read_to_string(&hosts).unwrap().trim(),
        "127.0.0.1 localhost"
    );
}

#[tokio::test]
async fn crashed_up_process_is_reaped_and_ports_released() {
    require_netns!();
    let _env = TestEnv::setup();
    let script = unique_temp("crash-cmd").join("crash.sh");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, "#!/bin/sh\nsleep 0.2\nexit 7\n").unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::env::set_var("NEALS_UP_CMD", script.to_str().unwrap());
    let state = Arc::new(Mutex::new(AppState::default()));

    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );

    for _ in 0..50 {
        {
            let mut st = state.lock().await;
            st.reap_exited().await;
            if st.projects.is_empty() {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    match roundtrip(&state, Request::Status).await {
        Response::Status { projects, exited } => {
            assert!(projects.is_empty());
            assert_eq!(exited.len(), 1, "crash must be remembered: {exited:?}");
            assert_eq!(exited[0].name, "demo");
            assert_eq!(exited[0].status, "exit status: 7");
        }
        other => panic!("expected empty Status after reap, got {other:?}"),
    }

    std::env::set_var("NEALS_UP_CMD", "sleep 3600");
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );
    match roundtrip(&state, Request::Status).await {
        Response::Status { exited, .. } => {
            assert!(exited.is_empty(), "a new up clears the crash record")
        }
        other => panic!("expected Status, got {other:?}"),
    }
    assert_eq!(
        roundtrip(
            &state,
            Request::Down {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );
}

#[tokio::test]
async fn multi_project_tcp_routes_have_distinct_hosts_and_ports() {
    require_netns!();
    let env = TestEnv::setup();
    env.add_project(
        "other",
        r#"{
          neals.name = "other";
          neals.route.be = "tcp";
        }"#,
    );
    fs::write(
        env.root.join("demo-project").join("devenv.nix"),
        r#"{
          neals.name = "demo";
          neals.route.be = "tcp";
        }"#,
    )
    .unwrap();

    let state = Arc::new(Mutex::new(AppState::default()));

    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "other".into()
            }
        )
        .await,
        Response::Ok
    );

    match roundtrip(&state, Request::Status).await {
        Response::Status { projects, .. } => {
            assert_eq!(projects.len(), 2);
            let demo = projects.iter().find(|p| p.name == "demo").unwrap();
            let other = projects.iter().find(|p| p.name == "other").unwrap();

            let demo_svc = demo
                .services
                .iter()
                .find(|s| s.name == "be" && s.address.starts_with("127.53."))
                .expect("demo be service");
            let other_svc = other
                .services
                .iter()
                .find(|s| s.name == "be" && s.address.starts_with("127.53."))
                .expect("other be service");

            let demo_ep = endpoint_from_address(&demo_svc.address);
            let other_ep = endpoint_from_address(&other_svc.address);
            assert_ne!(demo_ep, other_ep, "projects must not share host endpoints");
        }
        other => panic!("expected Status, got {other:?}"),
    }

    let _ = roundtrip(
        &state,
        Request::Down {
            project: "demo".into(),
        },
    )
    .await;
    let _ = roundtrip(
        &state,
        Request::Down {
            project: "other".into(),
        },
    )
    .await;
}

#[tokio::test]
async fn preferred_ports_private_and_proxy_status() {
    require_netns!();
    let env = TestEnv::setup();
    fs::write(
        env.root.join("demo-project").join("devenv.nix"),
        r#"{
          neals.name = "demo";
          neals.services.redis.port = 45901;
          neals.services.api = { port = 45911; proxy = true; };
        }"#,
    )
    .unwrap();

    let state = Arc::new(Mutex::new(AppState::default()));
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );

    match roundtrip(&state, Request::Status).await {
        Response::Status { projects, .. } => {
            let demo = &projects[0];
            assert!(
                demo.services.iter().any(|s| {
                    s.name == "redis"
                        && s.host == "demo_redis"
                        && s.address.starts_with("127.53.")
                        && s.address.ends_with(":45901")
                        && s.url.is_empty()
                }),
                "private redis missing: {:?}",
                demo.services
            );
            assert!(
                demo.services.iter().any(|s| {
                    s.name == "api"
                        && s.host == "demo_api"
                        && s.address.starts_with("127.53.")
                        && s.address.contains(":45911")
                        && s.url == "http://api.demo.localhost:2015/"
                }),
                "proxied api missing: {:?}",
                demo.services
            );
        }
        other => panic!("expected Status, got {other:?}"),
    }

    let hosts = std::env::var("NEALS_HOSTS_FILE").unwrap();
    let hosts_text = fs::read_to_string(&hosts).expect("system hosts fragment");
    assert!(
        hosts_text.contains("demo_redis") && hosts_text.contains("demo_api"),
        "host DNS should list long names: {hosts_text}"
    );
    let guest_hosts = std::env::var("XDG_RUNTIME_DIR").unwrap() + "/neals/demo/hosts";
    let guest_text = fs::read_to_string(&guest_hosts).expect("guest hosts");
    assert!(
        guest_text.contains("127.0.0.1 redis demo_redis\n"),
        "guest hosts should alias short+long: {guest_text}"
    );

    let _ = roundtrip(
        &state,
        Request::Down {
            project: "demo".into(),
        },
    )
    .await;
}

#[tokio::test]
async fn two_projects_same_preferred_get_distinct_ports() {
    require_netns!();
    let env = TestEnv::setup();
    let nix = r#"{
      neals.name = "NAME";
      neals.services.redis.port = 46101;
    }"#;
    fs::write(
        env.root.join("demo-project").join("devenv.nix"),
        nix.replace("NAME", "demo"),
    )
    .unwrap();
    env.add_project("other", &nix.replace("NAME", "other"));

    let state = Arc::new(Mutex::new(AppState::default()));
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "demo".into()
            }
        )
        .await,
        Response::Ok
    );
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "other".into()
            }
        )
        .await,
        Response::Ok
    );

    match roundtrip(&state, Request::Status).await {
        Response::Status { projects, .. } => {
            let endpoint = |name: &str| -> (String, u16) {
                let p = projects.iter().find(|p| p.name == name).unwrap();
                let svc = p
                    .services
                    .iter()
                    .find(|s| s.name == "redis" && s.host == format!("{name}_redis"))
                    .unwrap();
                endpoint_from_address(&svc.address)
            };
            let a = endpoint("demo");
            let b = endpoint("other");
            assert_ne!(a.0, b.0, "projects must get distinct loopback IPs");
            assert_eq!(a.1, 46101);
            assert_eq!(b.1, 46101);
        }
        other => panic!("expected Status, got {other:?}"),
    }

    let _ = roundtrip(
        &state,
        Request::Down {
            project: "demo".into(),
        },
    )
    .await;
    let _ = roundtrip(
        &state,
        Request::Down {
            project: "other".into(),
        },
    )
    .await;
}

#[tokio::test]
async fn concurrent_up_same_preferred_no_collision() {
    require_netns!();
    let env = TestEnv::setup();
    let nix = r#"{
      neals.name = "NAME";
      neals.services.redis.port = 46301;
    }"#;
    fs::write(
        env.root.join("demo-project").join("devenv.nix"),
        nix.replace("NAME", "demo"),
    )
    .unwrap();
    env.add_project("other", &nix.replace("NAME", "other"));

    let state = Arc::new(Mutex::new(AppState::default()));
    let s1 = Arc::clone(&state);
    let s2 = Arc::clone(&state);
    let (r1, r2) = tokio::join!(
        handle_request(
            Request::Up {
                project: "demo".into()
            },
            &s1
        ),
        handle_request(
            Request::Up {
                project: "other".into()
            },
            &s2
        ),
    );
    assert_eq!(r1, Response::Ok);
    assert_eq!(r2, Response::Ok);

    match roundtrip(&state, Request::Status).await {
        Response::Status { projects, .. } => {
            assert_eq!(projects.len(), 2);
            let endpoints: Vec<(String, u16)> = projects
                .iter()
                .map(|p| {
                    let svc = p
                        .services
                        .iter()
                        .find(|s| s.name == "redis" && s.host == format!("{}_redis", p.name))
                        .unwrap();
                    endpoint_from_address(&svc.address)
                })
                .collect();
            assert_ne!(endpoints[0].0, endpoints[1].0);
            assert_eq!(endpoints[0].1, 46301);
            assert_eq!(endpoints[1].1, 46301);
        }
        other => panic!("expected Status, got {other:?}"),
    }

    let _ = roundtrip(
        &state,
        Request::Down {
            project: "demo".into(),
        },
    )
    .await;
    let _ = roundtrip(
        &state,
        Request::Down {
            project: "other".into(),
        },
    )
    .await;
}

#[tokio::test]
async fn redis_project_fixtures_bind_allocated_ports() {
    require_netns!();
    let env = TestEnv::setup();
    let binder = env.root.join("bind_redis.py");
    fs::write(
        &binder,
        r#"#!/usr/bin/env python3
import os, socket, time
port = int(os.environ["NEALS_REDIS_PORT"])
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", port))
s.listen(1)
open(os.environ["NEALS_BIND_READY"], "w").write(str(port))
time.sleep(3600)
"#,
    )
    .unwrap();

    for name in ["redis-project-1", "redis-project-2"] {
        let dst = env.root.join(format!("{name}-project"));
        fs::create_dir_all(&dst).unwrap();
        fs::write(
            dst.join("devenv.nix"),
            format!(
                r#"{{
  neals.name = "{name}";
  neals.services.redis.port = 6379;
}}
"#
            ),
        )
        .unwrap();
        let mut registry = Registry::load().unwrap();
        let _ = registry.remove(name);
        registry
            .add(Project {
                name: name.into(),
                path: dst,
            })
            .unwrap();
        registry.save().unwrap();
    }

    let ready1 = env.root.join("ready1");
    let ready2 = env.root.join("ready2");
    let wrap1 = env.root.join("up1.sh");
    let wrap2 = env.root.join("up2.sh");
    fs::write(
        &wrap1,
        format!(
            "#!/bin/sh\nexport NEALS_BIND_READY='{}'\nexec python3 '{}'\n",
            ready1.display(),
            binder.display()
        ),
    )
    .unwrap();
    fs::write(
        &wrap2,
        format!(
            "#!/bin/sh\nexport NEALS_BIND_READY='{}'\nexec python3 '{}'\n",
            ready2.display(),
            binder.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&wrap1, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&wrap2, fs::Permissions::from_mode(0o755)).unwrap();

    let state = Arc::new(Mutex::new(AppState::default()));
    std::env::set_var("NEALS_UP_CMD", wrap1.to_str().unwrap());
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "redis-project-1".into()
            }
        )
        .await,
        Response::Ok
    );
    std::env::set_var("NEALS_UP_CMD", wrap2.to_str().unwrap());
    assert_eq!(
        roundtrip(
            &state,
            Request::Up {
                project: "redis-project-2".into()
            }
        )
        .await,
        Response::Ok
    );

    let mut port1 = None;
    let mut port2 = None;
    for _ in 0..100 {
        if ready1.is_file() {
            port1 = Some(
                fs::read_to_string(&ready1)
                    .unwrap()
                    .trim()
                    .parse::<u16>()
                    .unwrap(),
            );
        }
        if ready2.is_file() {
            port2 = Some(
                fs::read_to_string(&ready2)
                    .unwrap()
                    .trim()
                    .parse::<u16>()
                    .unwrap(),
            );
        }
        if port1.is_some() && port2.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let guest_port1 = port1.expect("redis-project-1 bound");
    let guest_port2 = port2.expect("redis-project-2 bound");
    assert_eq!(guest_port1, 6379);
    assert_eq!(guest_port2, 6379);

    let endpoints = match roundtrip(&state, Request::Status).await {
        Response::Status { projects, .. } => {
            let label_ep = |name: &str| -> (String, u16) {
                let p = projects.iter().find(|p| p.name == name).unwrap();
                let svc = p
                    .services
                    .iter()
                    .find(|s| s.name == "redis" && s.host == format!("{name}_redis"))
                    .unwrap();
                endpoint_from_address(&svc.address)
            };
            let e1 = label_ep("redis-project-1");
            let e2 = label_ep("redis-project-2");
            assert_ne!(e1.0, e2.0);
            assert_eq!(e1.1, 6379);
            assert_eq!(e2.1, 6379);
            [e1, e2]
        }
        other => panic!("expected Status, got {other:?}"),
    };

    for (ip, port) in endpoints {
        let stream = tokio::net::TcpStream::connect((ip.as_str(), port))
            .await
            .unwrap_or_else(|e| panic!("connect {ip}:{port}: {e}"));
        drop(stream);
    }

    let _ = roundtrip(
        &state,
        Request::Down {
            project: "redis-project-1".into(),
        },
    )
    .await;
    let _ = roundtrip(
        &state,
        Request::Down {
            project: "redis-project-2".into(),
        },
    )
    .await;
}
