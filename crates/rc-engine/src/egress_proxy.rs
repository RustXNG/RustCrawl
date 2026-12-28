//! Loopback HTTP/`CONNECT` egress proxy for browser traffic.
//!
//! Chrome resolves and connects on its own, so a URL checked before navigation
//! can still land on a private address after a rebind. Routing the browser here
//! pins every connection to an address that passed policy at connect time.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use url::Url;

/// Upper bound on a buffered request head; larger heads are refused unread.
const MAX_HEAD_BYTES: usize = 16 * 1024;
/// A client that cannot complete its head in this window is dropped.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Connecting to the pinned address must not hold the task open indefinitely.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on a single relayed connection's lifetime.
const RELAY_TIMEOUT: Duration = Duration::from_secs(300);
/// Maximum concurrent client connections per loopback proxy instance.
const MAX_CONCURRENT_CONNS: usize = 128;

const DENY_RESPONSE: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const BAD_REQUEST: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// An operator-configured egress hop the browser traffic is chained through.
#[derive(Debug, Clone)]
enum Upstream {
    Http(Url),
    Socks5 { url: Url, remote_dns: bool },
}

impl Upstream {
    fn parse(raw: &str) -> Option<Self> {
        let url = Url::parse(raw.trim()).ok()?;
        match url.scheme() {
            "http" => Some(Self::Http(url)),
            "socks5" | "socks5h" => {
                let remote_dns = url.scheme() == "socks5h";
                Some(Self::Socks5 { url, remote_dns })
            }
            _ => None,
        }
    }
}

/// A proxy listening on an ephemeral loopback port; dropping it stops accepting.
pub struct EgressProxy {
    addr: SocketAddr,
    shutdown: Option<watch::Sender<bool>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl EgressProxy {
    /// Binds `127.0.0.1:0` and serves until dropped.
    ///
    /// With `public_only` every resolved candidate address must be globally
    /// routable, so a mixed DNS answer cannot smuggle a private hop.
    pub async fn start(public_only: bool, upstream: Option<&str>) -> std::io::Result<Self> {
        let upstream = match upstream.map(str::trim).filter(|raw| !raw.is_empty()) {
            Some(raw) => Some(Upstream::parse(raw).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "upstream proxy must be http, socks5, or socks5h",
                )
            })?),
            None => None,
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let (shutdown, mut stop) = watch::channel(false);
        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let conn_stop = stop.clone();
                        let upstream = upstream.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            serve(stream, public_only, upstream, conn_stop).await;
                        });
                    }
                }
            }
        });
        Ok(Self {
            addr,
            shutdown: Some(shutdown),
            task: Some(task),
        })
    }

    /// Starts a proxy from `RUSTCRAWL_CDP_UPSTREAM_PROXY` when the operator set one.
    pub async fn start_for_browser(public_only: bool) -> std::io::Result<Self> {
        let upstream = std::env::var("RUSTCRAWL_CDP_UPSTREAM_PROXY").ok();
        Self::start(public_only, upstream.as_deref()).await
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Returns the `--proxy-server` / `proxyServer` value for this proxy.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        if let Some(stop) = self.shutdown.take() {
            let _ = stop.send(true);
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn serve(
    mut client: TcpStream,
    public_only: bool,
    upstream: Option<Upstream>,
    stop: watch::Receiver<bool>,
) {
    let Some(head) = read_head(&mut client).await else {
        return;
    };
    let Some((method, target)) = request_line(&head) else {
        let _ = client.write_all(BAD_REQUEST).await;
        return;
    };
    if method.eq_ignore_ascii_case("CONNECT") {
        tunnel(client, head, target, public_only, upstream, stop).await;
    } else {
        forward(client, head, &method, &target, public_only, upstream, stop).await;
    }
}

async fn relay(client: &mut TcpStream, server: &mut TcpStream, mut stop: watch::Receiver<bool>) {
    tokio::select! {
        _ = stop.changed() => {}
        _ = tokio::time::timeout(RELAY_TIMEOUT, copy_bidirectional(client, server)) => {}
    }
}

/// Relays an opaque TLS stream to a pinned `host:port`.
async fn tunnel(
    mut client: TcpStream,
    head: Vec<u8>,
    target: String,
    public_only: bool,
    upstream: Option<Upstream>,
    stop: watch::Receiver<bool>,
) {
    let Some((host, port)) = split_host_port(&target, 443) else {
        let _ = client.write_all(BAD_REQUEST).await;
        return;
    };
    let Some(pinned) = pinned_addr(&host, port, public_only).await else {
        let _ = client.write_all(DENY_RESPONSE).await;
        return;
    };
    let Some(mut server) = dial(&host, port, pinned, public_only, upstream).await else {
        let _ = client.write_all(DENY_RESPONSE).await;
        return;
    };
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    // Bytes read past the head belong to the tunnelled stream.
    let leftover = head
        .get(head_end(&head).unwrap_or(head.len())..)
        .unwrap_or(&[]);
    if !leftover.is_empty() && server.write_all(leftover).await.is_err() {
        return;
    }
    relay(&mut client, &mut server, stop).await;
}

/// Forwards one plain-HTTP request after stripping hop-by-hop headers.
async fn forward(
    mut client: TcpStream,
    head: Vec<u8>,
    method: &str,
    target: &str,
    public_only: bool,
    upstream: Option<Upstream>,
    stop: watch::Receiver<bool>,
) {
    let Ok(url) = Url::parse(target) else {
        let _ = client.write_all(BAD_REQUEST).await;
        return;
    };
    if url.scheme() != "http" {
        let _ = client.write_all(DENY_RESPONSE).await;
        return;
    }
    let Some(host) = url.host_str().map(str::to_string) else {
        let _ = client.write_all(BAD_REQUEST).await;
        return;
    };
    let port = url.port_or_known_default().unwrap_or(80);
    let body_start = head_end(&head).unwrap_or(head.len());
    let Some(headers) = head_headers(&head, body_start) else {
        let _ = client.write_all(BAD_REQUEST).await;
        return;
    };
    let mut extra_hop = Vec::new();
    let mut content_lengths = 0usize;
    for (name, value) in &headers {
        // Reject Transfer-Encoding and duplicate Content-Length to avoid framing desync.
        if name.eq_ignore_ascii_case("transfer-encoding") {
            let _ = client.write_all(BAD_REQUEST).await;
            return;
        }
        if name.eq_ignore_ascii_case("content-length") {
            content_lengths += 1;
            if content_lengths > 1 {
                let _ = client.write_all(BAD_REQUEST).await;
                return;
            }
        }
        if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',') {
                let t = token.trim();
                if !t.is_empty() {
                    extra_hop.push(t.to_ascii_lowercase());
                }
            }
        }
    }

    let Some(pinned) = pinned_addr(&host, port, public_only).await else {
        let _ = client.write_all(DENY_RESPONSE).await;
        return;
    };
    let Some(mut server) = dial(&host, port, pinned, public_only, upstream).await else {
        let _ = client.write_all(DENY_RESPONSE).await;
        return;
    };

    // Upstream HTTP proxies are already tunnelled via CONNECT in `dial`, so always send origin-form.
    let mut out = Vec::with_capacity(head.len().max(256));
    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(url.path().as_bytes());
    if let Some(query) = url.query() {
        out.push(b'?');
        out.extend_from_slice(query.as_bytes());
    }
    out.extend_from_slice(b" HTTP/1.1\r\n");
    if port == 80 {
        out.extend_from_slice(format!("Host: {host}\r\n").as_bytes());
    } else {
        out.extend_from_slice(format!("Host: {host}:{port}\r\n").as_bytes());
    }
    for (name, value) in &headers {
        let lower = name.to_ascii_lowercase();
        if lower == "host"
            || is_hop_by_hop(&lower)
            || lower == "proxy-authorization"
            || extra_hop.iter().any(|h| h == &lower)
        {
            continue;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");

    if server.write_all(&out).await.is_err() {
        return;
    }
    let leftover = head.get(body_start..).unwrap_or(&[]);
    if !leftover.is_empty() && server.write_all(leftover).await.is_err() {
        return;
    }
    relay(&mut client, &mut server, stop).await;
}

/// Resolves `host:port`, refusing the whole answer unless every address passes.
async fn pinned_addr(host: &str, port: u16, public_only: bool) -> Option<SocketAddr> {
    let mut addrs: Vec<SocketAddr> =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .ok()?
            .ok()?
            .collect();
    if addrs.is_empty() {
        return None;
    }
    if public_only && !addrs.iter().all(|addr| crate::net::is_public_ip(addr.ip())) {
        return None;
    }
    Some(addrs.remove(0))
}

/// Opens a connection to `pinned`, chaining through `upstream` when configured.
async fn dial(
    host: &str,
    port: u16,
    pinned: SocketAddr,
    public_only: bool,
    upstream: Option<Upstream>,
) -> Option<TcpStream> {
    let server = match upstream {
        None => connect_addr(pinned).await?,
        Some(Upstream::Http(proxy)) => {
            let mut stream = connect_proxy(&proxy).await?;
            // Pin CONNECT to the validated IP when `public_only` so the upstream cannot re-resolve.
            let authority = if public_only {
                format_authority_ip(pinned)
            } else {
                format!("{host}:{port}")
            };
            let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
            stream.write_all(request.as_bytes()).await.ok()?;
            let reply = read_head(&mut stream).await?;
            let established = std::str::from_utf8(&reply)
                .ok()
                .and_then(|text| text.lines().next())
                .is_some_and(|line| {
                    line.starts_with("HTTP/1.1 200 ") || line.starts_with("HTTP/1.0 200 ")
                });
            if !established {
                return None;
            }
            stream
        }
        Some(Upstream::Socks5 { url, remote_dns }) => {
            // Never delegate DNS to the upstream proxy when enforcing `public_only`.
            let use_remote_dns = remote_dns && !public_only;
            tokio::time::timeout(
                CONNECT_TIMEOUT * 2,
                socks5_connect(&url, host, port, pinned, use_remote_dns),
            )
            .await
            .ok()??
        }
    };
    let _ = server.set_nodelay(true);
    Some(server)
}

fn format_authority_ip(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V4(v4) => format!("{v4}:{}", addr.port()),
        IpAddr::V6(v6) => format!("[{v6}]:{}", addr.port()),
    }
}

async fn connect_addr(addr: SocketAddr) -> Option<TcpStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .ok()?
        .ok()
}

async fn connect_proxy(proxy: &Url) -> Option<TcpStream> {
    let host = proxy.host_str()?.to_string();
    let port = proxy.port_or_known_default()?;
    let addr = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .ok()?
    .ok()?
    .next()?;
    connect_addr(addr).await
}

/// Performs a no-auth (or username/password) SOCKS5 `CONNECT` handshake.
async fn socks5_connect(
    proxy: &Url,
    host: &str,
    port: u16,
    pinned: SocketAddr,
    remote_dns: bool,
) -> Option<TcpStream> {
    let mut stream = connect_proxy(proxy).await?;
    let auth = (!proxy.username().is_empty()).then(|| {
        (
            proxy.username().to_string(),
            proxy.password().unwrap_or("").to_string(),
        )
    });

    let methods: &[u8] = if auth.is_some() {
        &[0x00, 0x02]
    } else {
        &[0x00]
    };
    let mut greeting = vec![0x05, methods.len() as u8];
    greeting.extend_from_slice(methods);
    stream.write_all(&greeting).await.ok()?;
    let mut chosen = [0u8; 2];
    stream.read_exact(&mut chosen).await.ok()?;
    if chosen[0] != 0x05 || chosen[1] == 0xff {
        return None;
    }
    if chosen[1] == 0x02 {
        let (user, pass) = auth?;
        if user.len() > 255 || pass.len() > 255 {
            return None;
        }
        let mut request = vec![0x01, user.len() as u8];
        request.extend_from_slice(user.as_bytes());
        request.push(pass.len() as u8);
        request.extend_from_slice(pass.as_bytes());
        stream.write_all(&request).await.ok()?;
        let mut status = [0u8; 2];
        stream.read_exact(&mut status).await.ok()?;
        if status[1] != 0x00 {
            return None;
        }
    }

    let mut request = vec![0x05, 0x01, 0x00];
    if remote_dns {
        let name = host.as_bytes();
        if name.len() > 255 {
            return None;
        }
        request.push(0x03);
        request.push(name.len() as u8);
        request.extend_from_slice(name);
    } else {
        match pinned.ip() {
            IpAddr::V4(v4) => {
                request.push(0x01);
                request.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                request.push(0x04);
                request.extend_from_slice(&v6.octets());
            }
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await.ok()?;

    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await.ok()?;
    if reply[0] != 0x05 || reply[1] != 0x00 {
        return None;
    }
    let bound_len = match reply[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.ok()?;
            len[0] as usize
        }
        _ => return None,
    };
    let mut bound = vec![0u8; bound_len + 2];
    stream.read_exact(&mut bound).await.ok()?;
    Some(stream)
}

/// Reads up to [`MAX_HEAD_BYTES`] until the blank line that ends a request head.
async fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = tokio::time::timeout(HEAD_TIMEOUT, stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if read == 0 || head.len() + read > MAX_HEAD_BYTES {
            return None;
        }
        head.extend_from_slice(&chunk[..read]);
        if head_end(&head).is_some() {
            return Some(head);
        }
    }
}

/// Returns the offset just past the head's terminating blank line.
fn head_end(head: &[u8]) -> Option<usize> {
    memchr::memmem::find(head, b"\r\n\r\n").map(|at| at + 4)
}

/// Returns the request method and target of an HTTP/1.x request line.
fn request_line(head: &[u8]) -> Option<(String, String)> {
    let end = head.iter().position(|byte| *byte == b'\n')?;
    let raw = head[..end].strip_suffix(b"\r").unwrap_or(&head[..end]);
    if raw.iter().any(|&b| b == b'\r' || b == 0) {
        return None;
    }
    let line = std::str::from_utf8(raw).ok()?;
    let mut parts = line.split(' ');
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    if method.is_empty()
        || target.is_empty()
        || !method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    Some((method, target))
}

fn head_headers(head: &[u8], body_start: usize) -> Option<Vec<(String, String)>> {
    let slice = &head[..body_start.min(head.len())];
    let text = std::str::from_utf8(slice).ok()?;
    let mut headers = Vec::new();
    for raw_line in text.split('\n').skip(1) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            break;
        }
        // Reject bare CR or NUL inside header lines to prevent smuggling.
        if line.bytes().any(|b| b == b'\r' || b == 0) {
            return None;
        }
        let (name, value) = line.split_once(':')?;
        let name = name.trim();
        if name.is_empty() || name.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
            return None;
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    Some(headers)
}

fn is_hop_by_hop(lower: &str) -> bool {
    matches!(
        lower,
        "connection"
            | "proxy-connection"
            | "keep-alive"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "upgrade"
            | "proxy-authenticate"
    )
}

/// Splits `host:port`, tolerating bracketed IPv6 literals.
fn split_host_port(target: &str, default_port: u16) -> Option<(String, u16)> {
    let target = target.trim();
    if let Some(rest) = target.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = if after.is_empty() {
            default_port
        } else {
            after.strip_prefix(':')?.parse::<u16>().ok()?
        };
        if host.is_empty() || port == 0 {
            return None;
        }
        return Some((host.to_string(), port));
    }
    if target.matches(':').count() > 1 {
        return None;
    }
    let (host, port) = match target.rsplit_once(':') {
        Some((host, port)) => (host, port.trim().parse::<u16>().ok()?),
        None => (target, default_port),
    };
    if host.is_empty() || port == 0 || host.contains('[') || host.contains(']') {
        return None;
    }
    Some((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_until_blank(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("read timeout")
                .expect("read");
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            if head_end(&buf).is_some() {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn connect_request(proxy: &EgressProxy, target: &str) -> String {
        let mut client = TcpStream::connect(proxy.addr())
            .await
            .expect("proxy accept");
        let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        client
            .write_all(request.as_bytes())
            .await
            .expect("write head");

        read_until_blank(&mut client).await
    }

    /// Serves `payload` once, then echoes everything it receives.
    async fn spawn_echo(payload: &'static [u8]) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            if stream.write_all(payload).await.is_err() {
                return;
            }
            let mut buf = [0u8; 64];
            if let Ok(read) = stream.read(&mut buf).await
                && read > 0
            {
                let _ = stream.write_all(&buf[..read]).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn rejects_loopback_link_local_and_localhost_when_public() {
        let proxy = EgressProxy::start(true, None).await.expect("start proxy");
        for target in ["127.0.0.1:80", "169.254.169.254:80", "localhost:80"] {
            let reply = connect_request(&proxy, target).await;
            assert!(
                reply.starts_with("HTTP/1.1 403 Forbidden"),
                "{target} must be refused, got {reply:?}"
            );
        }
    }

    #[tokio::test]
    async fn tunnels_to_loopback_when_private_egress_is_allowed() {
        let port = spawn_echo(b"hello-from-target").await;
        let proxy = EgressProxy::start(false, None).await.expect("start proxy");
        let mut client = TcpStream::connect(proxy.addr())
            .await
            .expect("proxy accept");
        let request = format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        client.write_all(request.as_bytes()).await.expect("write");
        let reply = read_until_blank(&mut client).await;
        assert!(
            reply.starts_with("HTTP/1.1 200 Connection Established"),
            "unexpected handshake {reply:?}"
        );
        // The target speaks first here, so its greeting proves the byte relay.
        let mut greeting = [0u8; 17];
        client
            .read_exact(&mut greeting)
            .await
            .expect("relayed greeting");
        assert_eq!(&greeting, b"hello-from-target");
        client.write_all(b"ping").await.expect("relay write");
        let mut echo = [0u8; 4];
        client.read_exact(&mut echo).await.expect("relayed echo");
        assert_eq!(&echo, b"ping");
    }

    #[tokio::test]
    async fn forwards_plain_http_and_strips_hop_headers() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let head = read_until_blank(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .expect("respond");
            head
        });
        let proxy = EgressProxy::start(false, None).await.expect("start proxy");
        let mut client = TcpStream::connect(proxy.addr())
            .await
            .expect("proxy accept");
        let request = format!(
            "GET http://127.0.0.1:{port}/path?q=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Authorization: secret\r\nConnection: keep-alive\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.expect("write");
        let mut response = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut chunk))
                .await
                .expect("timeout")
                .expect("read");
            if read == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
            if response.windows(2).any(|pair| pair == b"ok") {
                break;
            }
        }
        assert!(
            String::from_utf8_lossy(&response).contains("200 OK"),
            "unexpected response {:?}",
            String::from_utf8_lossy(&response)
        );
        let forwarded = seen.await.expect("server task");
        assert!(
            forwarded.starts_with("GET /path?q=1 HTTP/1.1"),
            "{forwarded:?}"
        );
        assert!(
            !forwarded
                .to_ascii_lowercase()
                .contains("proxy-authorization"),
            "proxy credentials must not reach the origin: {forwarded:?}"
        );
        assert!(
            forwarded.contains("Host: 127.0.0.1"),
            "origin-form requests need an explicit Host header: {forwarded:?}"
        );
    }

    #[test]
    fn upstream_schemes_are_parsed_or_rejected() {
        assert!(matches!(
            Upstream::parse("http://proxy.test:3128"),
            Some(Upstream::Http(_))
        ));
        assert!(matches!(
            Upstream::parse("socks5://127.0.0.1:1080"),
            Some(Upstream::Socks5 {
                remote_dns: false,
                ..
            })
        ));
        assert!(matches!(
            Upstream::parse("socks5h://127.0.0.1:1080"),
            Some(Upstream::Socks5 {
                remote_dns: true,
                ..
            })
        ));
        assert!(Upstream::parse("ftp://proxy.test").is_none());
    }

    #[test]
    fn host_port_splitting_handles_ipv6_and_defaults() {
        assert_eq!(
            split_host_port("example.test:8443", 443),
            Some(("example.test".to_string(), 8443))
        );
        assert_eq!(
            split_host_port("[::1]:80", 443),
            Some(("::1".to_string(), 80))
        );
        assert_eq!(
            split_host_port("example.test", 443),
            Some(("example.test".to_string(), 443))
        );
        assert!(split_host_port("example.test:0", 443).is_none());
        assert!(split_host_port("::1", 443).is_none());
    }

    #[tokio::test]
    async fn rejects_transfer_encoding_and_bare_cr_smuggling() {
        let proxy = EgressProxy::start(false, None).await.expect("start proxy");
        for req in [
            "POST http://127.0.0.1:80/ HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n",
            "GET http://127.0.0.1:80/ HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Evil: a\rInjected: b\r\n\r\n",
        ] {
            let mut client = TcpStream::connect(proxy.addr()).await.expect("connect");
            client.write_all(req.as_bytes()).await.expect("write");
            let reply = read_until_blank(&mut client).await;
            assert!(
                reply.starts_with("HTTP/1.1 400 Bad Request"),
                "expected 400, got {reply:?}"
            );
        }
    }
}
