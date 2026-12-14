//! Built-in HTTP reverse proxy: routes `{service}.{project}.localhost` by Host header to the
//! service's host endpoint (`127.53.x.y:port`) or its UNIX socket under the runtime dir.

use crate::state::{BoundRoute, BoundTarget};
use anyhow::{bail, Context, Result};
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::{TokioIo, TokioTimer};
use neals_common::runtime_dir;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration};

/// `NEALS_HTTP_ADDR`: `ip:port` to listen on, or `-` to disable the proxy.
pub const HTTP_ADDR_ENV: &str = "NEALS_HTTP_ADDR";
const SERVER: &str = "nealsd";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

type Body = BoxBody<Bytes, hyper::Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upstream {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl fmt::Display for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Upstream::Tcp(addr) => write!(f, "{addr}"),
            Upstream::Unix(path) => write!(f, "unix:{}", path.display()),
        }
    }
}

/// Host (lowercase, no port) -> upstream. Sorted so the index page is stable.
type RouteTable = BTreeMap<String, Upstream>;

#[derive(Clone)]
struct Shared {
    routes: Arc<RwLock<RouteTable>>,
    port: u16,
}

#[derive(Default)]
pub struct HttpProxy {
    addr: Option<SocketAddr>,
    routes: Arc<RwLock<RouteTable>>,
    task: Option<JoinHandle<()>>,
}

impl HttpProxy {
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Binds per `NEALS_HTTP_ADDR` (default: `127.0.0.1:80`, else `:2015`, else `:2016+`).
    pub async fn start() -> Result<Self> {
        let listener = match std::env::var(HTTP_ADDR_ENV) {
            Ok(raw) if is_disabled(&raw) => return Ok(Self::disabled()),
            Ok(raw) if !raw.trim().is_empty() => {
                let addr: SocketAddr = raw
                    .trim()
                    .parse()
                    .with_context(|| format!("{HTTP_ADDR_ENV}={raw:?} is not ip:port"))?;
                TcpListener::bind(addr)
                    .await
                    .with_context(|| format!("failed to bind http proxy on {addr}"))?
            }
            _ => bind_auto().await?,
        };
        Self::serve_on(listener)
    }

    pub fn serve_on(listener: TcpListener) -> Result<Self> {
        let addr = listener.local_addr()?;
        let routes = Arc::<RwLock<RouteTable>>::default();
        let shared = Shared {
            routes: Arc::clone(&routes),
            port: addr.port(),
        };
        let task = tokio::spawn(accept_loop(listener, shared));
        Ok(Self {
            addr: Some(addr),
            routes,
            task: Some(task),
        })
    }

    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    /// Atomically replaces the whole route table.
    pub fn apply_routes(&self, projects: &[(String, Vec<BoundRoute>)]) {
        let runtime = match runtime_dir() {
            Ok(dir) => dir,
            Err(err) => {
                eprintln!("nealsd: http routes not applied: {err:#}");
                return;
            }
        };
        let table = build_route_table(&runtime, projects);
        *self.routes.write().unwrap_or_else(|e| e.into_inner()) = table;
    }

    pub fn shutdown(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.addr = None;
    }
}

impl Drop for HttpProxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn is_disabled(raw: &str) -> bool {
    matches!(raw.trim(), "-" | "off")
}

async fn bind_auto() -> Result<TcpListener> {
    let candidates = [80u16, 2015].into_iter().chain(2016..2016 + 1024);
    for port in candidates {
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            return Ok(listener);
        }
    }
    bail!("no free 127.0.0.1 port for the http proxy (tried :80, :2015, then :2016+)")
}

pub fn build_route_table(runtime: &Path, projects: &[(String, Vec<BoundRoute>)]) -> RouteTable {
    let mut table = RouteTable::new();
    for (project, routes) in projects {
        for route in routes.iter().filter(|r| r.proxy) {
            let upstream = match &route.target {
                BoundTarget::Unix { socket_file } => {
                    Upstream::Unix(runtime.join(project).join(socket_file))
                }
                BoundTarget::Tcp {
                    host_ip, host_port, ..
                } => Upstream::Tcp(SocketAddr::new(IpAddr::V4(*host_ip), *host_port)),
            };
            table.insert(route.public_host(project).to_ascii_lowercase(), upstream);
        }
    }
    table
}

async fn accept_loop(listener: TcpListener, shared: Shared) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!("nealsd: http accept: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| {
                let shared = shared.clone();
                async move { Ok::<_, Infallible>(handle(req, peer, &shared).await) }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades()
                .await;
        });
    }
}

async fn handle(req: Request<Incoming>, peer: SocketAddr, shared: &Shared) -> Response<Body> {
    let host = request_host(&req);
    let upstream = host.as_deref().and_then(|h| {
        shared
            .routes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(h)
            .cloned()
    });
    let (Some(host), Some(upstream)) = (host.clone(), upstream) else {
        return index_page(host.as_deref(), shared);
    };
    match forward(req, peer, &upstream).await {
        Ok(resp) => resp,
        Err(err) => text_response(
            StatusCode::BAD_GATEWAY,
            format!(
                "502 Bad Gateway\n\n{host} -> {upstream}: {err:#}\n\n\
                 Is the service running and listening on its NEALS_*_PORT / socket?\n"
            ),
        ),
    }
}

/// Lowercase host without port or trailing dot, from `Host` or an absolute-form URI.
fn request_host<B>(req: &Request<B>) -> Option<String> {
    let raw = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_string()))?;
    normalize_host(&raw)
}

fn normalize_host(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let host = if raw.starts_with('[') {
        // IPv6 literal: keep the brackets, drop an optional port.
        &raw[..=raw.find(']')?]
    } else {
        match raw.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
            _ => raw,
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

async fn forward(
    mut req: Request<Incoming>,
    peer: SocketAddr,
    upstream: &Upstream,
) -> Result<Response<Body>> {
    let client_version = req.version();
    let upgrade = wants_upgrade(req.headers());
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
    prepare_request(&mut req, peer, upgrade);

    let mut resp = match upstream {
        Upstream::Tcp(addr) => {
            let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
                .await
                .context("connect timed out")?
                .context("connect")?;
            let _ = stream.set_nodelay(true);
            send(stream, req).await?
        }
        Upstream::Unix(path) => {
            let stream = timeout(CONNECT_TIMEOUT, UnixStream::connect(path))
                .await
                .context("connect timed out")?
                .context("connect")?;
            send(stream, req).await?
        }
    };

    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client_upgrade) = client_upgrade else {
            bail!("upstream switched protocols without an upgrade request");
        };
        let upstream_upgrade = hyper::upgrade::on(&mut resp);
        tokio::spawn(async move {
            match tokio::try_join!(client_upgrade, upstream_upgrade) {
                Ok((client, upstream)) => {
                    let mut client = TokioIo::new(client);
                    let mut upstream = TokioIo::new(upstream);
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
                Err(err) => eprintln!("nealsd: http upgrade: {err}"),
            }
        });
        let (parts, _) = resp.into_parts();
        return Ok(Response::from_parts(parts, empty_body()));
    }

    strip_hop_headers(resp.headers_mut(), false);
    // Answer in the client's HTTP version, not the upstream's (e.g. Python's HTTP/1.0 server).
    *resp.version_mut() = if client_version == Version::HTTP_10 {
        Version::HTTP_10
    } else {
        Version::HTTP_11
    };
    Ok(resp.map(BodyExt::boxed))
}

async fn send<S>(stream: S, req: Request<Incoming>) -> Result<Response<Incoming>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .context("handshake")?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    sender.send_request(req).await.context("request")
}

fn wants_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
        && connection_tokens(headers).any(|t| t.eq_ignore_ascii_case("upgrade"))
}

fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// Drops hop-by-hop headers (RFC 9110 §7.6.1). With `keep_upgrade`, keeps `Connection: upgrade`
/// and `Upgrade` so the upstream sees the handshake.
fn strip_hop_headers(headers: &mut HeaderMap, keep_upgrade: bool) {
    let named: Vec<String> = connection_tokens(headers).collect();
    for name in named {
        if keep_upgrade && name.eq_ignore_ascii_case("upgrade") {
            continue;
        }
        if let Ok(name) = HeaderName::from_bytes(name.as_bytes()) {
            headers.remove(name);
        }
    }
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "proxy-authorization",
    ] {
        headers.remove(name);
    }
    if keep_upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
}

fn prepare_request(req: &mut Request<Incoming>, peer: SocketAddr, upgrade: bool) {
    let upgrade_value = req.headers().get(header::UPGRADE).cloned();
    let original_host = req.headers().get(header::HOST).cloned();

    // Upstreams get origin-form (`/path?query`) even if the client sent absolute-form.
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    if let Ok(uri) = path.parse::<Uri>() {
        *req.uri_mut() = uri;
    }

    let headers = req.headers_mut();
    strip_hop_headers(headers, upgrade);
    if upgrade {
        if let Some(value) = upgrade_value {
            headers.insert(header::UPGRADE, value);
        }
    }

    let peer_ip = peer.ip().to_string();
    let forwarded_for = match headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        Some(prior) if !prior.trim().is_empty() => format!("{prior}, {peer_ip}"),
        _ => peer_ip,
    };
    if let Ok(value) = HeaderValue::from_str(&forwarded_for) {
        headers.insert("x-forwarded-for", value);
    }
    headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
    if let Some(host) = original_host {
        headers.insert("x-forwarded-host", host);
    }
}

fn index_page(host: Option<&str>, shared: &Shared) -> Response<Body> {
    let routes = shared.routes.read().unwrap_or_else(|e| e.into_inner());
    let suffix = if shared.port == 80 {
        String::new()
    } else {
        format!(":{}", shared.port)
    };
    let mut body = String::new();
    let status = match host {
        Some(h) if h.ends_with(".localhost") => {
            body.push_str(&format!("404 Not Found\n\nNo running service at {h}.\n\n"));
            StatusCode::NOT_FOUND
        }
        _ => StatusCode::OK,
    };
    if routes.is_empty() {
        body.push_str("nealsd: no HTTP routes (no project with proxied services is up)\n");
    } else {
        body.push_str("nealsd routes:\n");
        for (host, upstream) in routes.iter() {
            body.push_str(&format!("  http://{host}{suffix}/  ->  {upstream}\n"));
        }
    }
    text_response(status, body)
}

fn text_response(status: StatusCode, body: String) -> Response<Body> {
    let mut resp = Response::new(
        Full::new(Bytes::from(body))
            .map_err(|never| match never {})
            .boxed(),
    );
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::SERVER, HeaderValue::from_static(SERVER));
    resp
}

fn empty_body() -> Body {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    fn tcp_route(service: &str, ip: &str, port: u16, proxy: bool) -> BoundRoute {
        BoundRoute {
            service: service.into(),
            target: BoundTarget::Tcp {
                host_ip: ip.parse().unwrap(),
                host_port: port,
                guest_port: port,
            },
            proxy,
        }
    }

    #[test]
    fn route_table_maps_hosts_to_tcp_and_unix_upstreams() {
        let projects = [
            (
                "demo".to_string(),
                vec![
                    tcp_route("api", "127.53.0.1", 8000, true),
                    tcp_route("redis", "127.53.0.2", 6379, false),
                    BoundRoute {
                        service: "backend".into(),
                        target: BoundTarget::Unix {
                            socket_file: "backend.sock".into(),
                        },
                        proxy: true,
                    },
                ],
            ),
            (
                "demo2".to_string(),
                vec![tcp_route("api", "127.53.0.3", 9000, true)],
            ),
        ];
        let table = build_route_table(Path::new("/run/neals"), &projects);
        assert_eq!(
            table.get("api.demo.localhost"),
            Some(&Upstream::Tcp("127.53.0.1:8000".parse().unwrap()))
        );
        assert_eq!(
            table.get("api.demo2.localhost"),
            Some(&Upstream::Tcp("127.53.0.3:9000".parse().unwrap()))
        );
        assert_eq!(
            table.get("backend.demo.localhost"),
            Some(&Upstream::Unix("/run/neals/demo/backend.sock".into()))
        );
        assert!(!table.contains_key("redis.demo.localhost"));
        assert_eq!(table.len(), 3);
    }

    #[test]
    fn host_normalization() {
        assert_eq!(
            normalize_host("Api.Demo.localhost:8080").as_deref(),
            Some("api.demo.localhost")
        );
        assert_eq!(
            normalize_host("api.demo.localhost.").as_deref(),
            Some("api.demo.localhost")
        );
        assert_eq!(normalize_host("127.0.0.1").as_deref(), Some("127.0.0.1"));
        assert_eq!(normalize_host("[::1]:80").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host(""), None);
    }

    #[test]
    fn hop_headers_are_stripped_but_upgrade_survives_when_asked() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade, x-secret"),
        );
        h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        h.insert("x-secret", HeaderValue::from_static("1"));
        h.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        h.insert("x-app", HeaderValue::from_static("kept"));
        let mut plain = h.clone();
        strip_hop_headers(&mut plain, false);
        assert!(plain.get(header::CONNECTION).is_none());
        assert!(plain.get(header::UPGRADE).is_none());
        assert!(plain.get("x-secret").is_none());
        assert!(plain.get("keep-alive").is_none());
        assert_eq!(plain.get("x-app").unwrap(), "kept");

        strip_hop_headers(&mut h, true);
        assert_eq!(h.get(header::CONNECTION).unwrap(), "upgrade");
        assert!(h.get("x-secret").is_none());
    }

    /// Reads one request head; answers with `reply(head)` and keeps the stream for the caller.
    async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> String {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap() == 0 {
                break;
            }
            buf.push(byte[0]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn echo_response(head: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}",
            head.len()
        )
    }

    async fn tcp_echo_upstream() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let head = read_head(&mut s).await;
                    let _ = s.write_all(echo_response(&head).as_bytes()).await;
                });
            }
        });
        addr
    }

    async fn proxy_with(routes: RouteTable) -> (HttpProxy, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = HttpProxy::serve_on(listener).unwrap();
        *proxy.routes.write().unwrap() = routes;
        let addr = proxy.http_addr().unwrap();
        (proxy, addr)
    }

    async fn raw_request(addr: SocketAddr, request: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn proxies_by_host_and_sets_forwarded_headers() {
        let upstream = tcp_echo_upstream().await;
        let (_proxy, addr) =
            proxy_with([("api.demo.localhost".to_string(), Upstream::Tcp(upstream))].into()).await;
        let out = raw_request(
            addr,
            "GET /x?y=1 HTTP/1.1\r\nHost: api.demo.localhost:2015\r\nConnection: close\r\n\r\n",
        )
        .await
        .to_ascii_lowercase();
        assert!(out.starts_with("http/1.1 200"), "{out}");
        assert!(out.contains("get /x?y=1 http/1.1"), "{out}");
        assert!(out.contains("host: api.demo.localhost:2015"), "{out}");
        assert!(out.contains("x-forwarded-for: 127.0.0.1"), "{out}");
        assert!(out.contains("x-forwarded-proto: http"), "{out}");
        assert!(
            out.contains("x-forwarded-host: api.demo.localhost:2015"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn proxies_to_unix_socket() {
        let dir = std::env::temp_dir().join(format!("neals-proxy-unix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("backend.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let head = read_head(&mut s).await;
                let _ = s.write_all(echo_response(&head).as_bytes()).await;
            }
        });
        let (_proxy, addr) =
            proxy_with([("backend.demo.localhost".to_string(), Upstream::Unix(sock))].into()).await;
        let out = raw_request(
            addr,
            "GET / HTTP/1.1\r\nHost: backend.demo.localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_host_gets_index_and_dead_upstream_gets_502() {
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let (_proxy, addr) =
            proxy_with([("api.demo.localhost".to_string(), Upstream::Tcp(dead))].into()).await;

        let out = raw_request(
            addr,
            "GET / HTTP/1.1\r\nHost: nope.demo.localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 404"), "{out}");
        assert!(out.to_ascii_lowercase().contains("server: nealsd"), "{out}");
        assert!(out.contains("http://api.demo.localhost:"), "{out}");

        let out = raw_request(
            addr,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");

        let out = raw_request(
            addr,
            "GET / HTTP/1.1\r\nHost: api.demo.localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(out.starts_with("HTTP/1.1 502"), "{out}");
    }

    #[tokio::test]
    async fn websocket_style_upgrade_is_tunneled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let head = read_head(&mut s).await.to_ascii_lowercase();
            assert!(head.contains("upgrade: echo"), "{head}");
            assert!(head.contains("connection: upgrade"), "{head}");
            s.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: echo\r\n\r\n",
            )
            .await
            .unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(&buf).await.unwrap();
        });
        let (_proxy, addr) =
            proxy_with([("ws.demo.localhost".to_string(), Upstream::Tcp(upstream))].into()).await;

        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(
            b"GET /ws HTTP/1.1\r\nHost: ws.demo.localhost\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n",
        )
        .await
        .unwrap();
        let head = read_head(&mut s).await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        s.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        timeout(Duration::from_secs(5), s.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
    }

    #[tokio::test]
    async fn http10_upstream_is_answered_as_http11_with_keepalive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _ = read_head(&mut s).await;
                    let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\nold-server").await;
                });
            }
        });
        let (_proxy, addr) =
            proxy_with([("old.demo.localhost".to_string(), Upstream::Tcp(upstream))].into()).await;

        // Two requests on one connection: the second only works if the first kept it alive.
        let mut s = TcpStream::connect(addr).await.unwrap();
        for last in [false, true] {
            let close = if last { "Connection: close\r\n" } else { "" };
            s.write_all(
                format!("GET / HTTP/1.1\r\nHost: old.demo.localhost\r\n{close}\r\n").as_bytes(),
            )
            .await
            .unwrap();
            let head = read_head(&mut s).await;
            assert!(head.starts_with("HTTP/1.1 200"), "{head}");
            assert!(
                head.to_ascii_lowercase()
                    .contains("transfer-encoding: chunked"),
                "{head}"
            );
            // Chunked body: "A\r\nold-server\r\n0\r\n\r\n" (hex size, any case).
            let mut body = [0u8; 20];
            timeout(Duration::from_secs(5), s.read_exact(&mut body))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(body.to_ascii_lowercase(), b"a\r\nold-server\r\n0\r\n\r\n");
        }
    }

    #[tokio::test]
    async fn routes_swap_atomically() {
        let upstream = tcp_echo_upstream().await;
        let (proxy, addr) = proxy_with(RouteTable::new()).await;
        let req = "GET / HTTP/1.1\r\nHost: api.demo.localhost\r\nConnection: close\r\n\r\n";
        assert!(raw_request(addr, req).await.starts_with("HTTP/1.1 404"));
        *proxy.routes.write().unwrap() =
            [("api.demo.localhost".to_string(), Upstream::Tcp(upstream))].into();
        assert!(raw_request(addr, req).await.starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn bind_auto_skips_busy_ports() {
        let holders: Vec<std::net::TcpListener> = [80u16, 2015, 2016, 2017]
            .into_iter()
            .filter_map(|p| std::net::TcpListener::bind(("127.0.0.1", p)).ok())
            .collect();
        let held: Vec<u16> = holders
            .iter()
            .filter_map(|l| l.local_addr().ok().map(|a| a.port()))
            .collect();
        let listener = bind_auto().await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(
            !held.contains(&port),
            "picked busy port {port} (held {held:?})"
        );
    }
}
