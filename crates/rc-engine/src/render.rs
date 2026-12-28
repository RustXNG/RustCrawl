//! Optional out-of-process JS renderer hook for SPA fallback.
//! Invokes the configured executable directly (no shell) with the validated URL
//! as the sole argument and reads rendered HTML from stdout with strict caps.

use std::future::Future;
use std::net::IpAddr;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use url::{Host, Url};

use crate::error::{Error, Result};
use crate::net::{FetchConfig, is_allowed_ip, validate_public_url_with_cidrs};

const MAX_RENDERED_HTML: usize = 8 * 1024 * 1024;
const RENDER_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(unix)]
unsafe extern "C" {
    // libc `kill` takes plain integers and reports failures via its return value.
    safe fn kill(pid: i32, sig: i32) -> i32;
}

/// Kills the renderer's whole process group when dropped.
struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.0.and_then(|id| i32::try_from(id).ok())
            // `kill(-1)` or `kill(0)` would signal far more than the renderer.
            && pgid > 1
        {
            const SIGKILL: i32 = 9;
            kill(-pgid, SIGKILL);
        }
    }
}

/// Runs the operator-configured renderer executable against a validated public URL.
pub async fn render_spa_html(renderer_cmd: &str, url: &str) -> Result<String> {
    render_spa_html_with_config(renderer_cmd, url, &FetchConfig::default()).await
}

/// Runs the operator-configured renderer executable using the active fetch policy.
pub async fn render_spa_html_with_config(
    renderer_cmd: &str,
    url: &str,
    cfg: &FetchConfig,
) -> Result<String> {
    render_html(renderer_cmd, url, cfg, RENDER_TIMEOUT).await
}

async fn system_lookup(host: String, port: u16) -> std::io::Result<Vec<IpAddr>> {
    let addrs = tokio::net::lookup_host((host, port)).await?;
    Ok(addrs.map(|a| a.ip()).collect())
}

async fn preflight_dns<F, Fut>(url: &Url, cfg: &FetchConfig, lookup: F) -> Result<()>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = std::io::Result<Vec<IpAddr>>>,
{
    if cfg.allow_private_proxy || cfg.allow_private_for_tests {
        return Ok(());
    }
    // IP literals were already checked with the URL itself.
    let Some(Host::Domain(host)) = url.host() else {
        return Ok(());
    };
    let port = url.port_or_known_default().unwrap_or(80);
    let ips = tokio::time::timeout(Duration::from_secs(5), lookup(host.to_string(), port))
        .await
        .map_err(|_| Error::Timeout(5_000))?
        .map_err(|e| Error::Network(format!("DNS lookup failed for {host}: {e}")))?;
    if ips.is_empty() || !ips.iter().all(|&ip| is_allowed_ip(ip, &cfg.allowed_cidrs)) {
        return Err(Error::BlockedAddress(host.to_string()));
    }
    Ok(())
}

async fn render_html(
    renderer_cmd: &str,
    url: &str,
    cfg: &FetchConfig,
    timeout: Duration,
) -> Result<String> {
    render_resolved(renderer_cmd, url, cfg, timeout, system_lookup).await
}

async fn render_resolved<F, Fut>(
    renderer_cmd: &str,
    url: &str,
    cfg: &FetchConfig,
    timeout: Duration,
    lookup: F,
) -> Result<String>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = std::io::Result<Vec<IpAddr>>>,
{
    let checked = validate_public_url_with_cidrs(url, &cfg.allowed_cidrs)?;
    preflight_dns(&checked, cfg, lookup).await?;
    let mut parts = renderer_cmd.split_whitespace();
    let Some(program) = parts.next() else {
        return Err(Error::InvalidInput("empty renderer command".into()));
    };
    let extra_args: Vec<&str> = parts.collect();

    let mut cmd = Command::new(program);
    cmd.args(extra_args)
        .arg(checked.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let egress = if !cfg.allow_private_for_tests && !cfg.allow_private_proxy {
        Some(
            crate::egress_proxy::EgressProxy::start(true, cfg.proxy.as_deref())
                .await
                .map_err(|err| Error::Network(format!("renderer egress: {err}")))?,
        )
    } else {
        None
    };
    let pinned = egress.as_ref().map(|proxy| proxy.url());
    if let Some(proxy) = pinned
        .as_deref()
        .or(cfg.proxy.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env(key, proxy);
        }
        if egress.is_some() {
            cmd.env_remove("NO_PROXY").env_remove("no_proxy");
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Network(format!("renderer spawn failed: {e}")))?;
    // Declared after `child` so cancellation kills the group before the child drops.
    let group = ProcessGroup(child.id());

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Network("failed to open renderer stdout".into()))?;

    let outcome = tokio::time::timeout(timeout, async {
        let mut out = Vec::new();
        (&mut stdout)
            .take((MAX_RENDERED_HTML + 1) as u64)
            .read_to_end(&mut out)
            .await
            .map_err(|e| Error::Network(format!("renderer read failed: {e}")))?;
        if out.len() > MAX_RENDERED_HTML {
            return Err(Error::BodyLimit("rendered HTML exceeds 8 MiB".into()));
        }
        let status = child
            .wait()
            .await
            .map_err(|e| Error::Network(format!("renderer wait failed: {e}")))?;
        if !status.success() {
            return Err(Error::Network(format!(
                "renderer exited with status {status}"
            )));
        }
        Ok(out)
    })
    .await
    .unwrap_or(Err(Error::Timeout(timeout.as_millis() as u64)));

    // Kill lingering helpers on every path, then reap the direct child.
    drop(group);
    let _ = tokio::time::timeout(Duration::from_secs(2), child.kill()).await;
    Ok(String::from_utf8_lossy(&outcome?).into_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    const URL: &str = "https://93.184.216.34/";

    fn script(name: &str, body: &str) -> (String, PathBuf) {
        let dir = std::env::temp_dir().join(format!("rc-render-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let _ = std::fs::remove_file(&pid_file);
        let path = dir.join("renderer.sh");
        let body = body.replace("$PIDFILE", pid_file.to_str().unwrap());
        std::fs::write(&path, body).unwrap();
        (format!("sh {}", path.display()), pid_file)
    }

    async fn assert_dies(pid_file: &Path) {
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..200 {
            if kill(pid, 0) != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("sub-process {pid} survived");
    }

    #[tokio::test]
    async fn renderer_receives_only_pinned_proxy_settings() {
        let (cmd, _) = script(
            "proxy",
            r#"
            test -z "$NO_PROXY$no_proxy" || exit 1
            for proxy in "$HTTP_PROXY" "$HTTPS_PROXY" "$ALL_PROXY" "$http_proxy" "$https_proxy" "$all_proxy"; do
                test "$proxy" = "$HTTP_PROXY" || exit 1
            done
            printf '%s' "$HTTP_PROXY"
        "#,
        );
        let cfg = FetchConfig {
            proxy: Some("http://upstream.test:8080".into()),
            ..Default::default()
        };
        let result = render_spa_html_with_config(&cmd, URL, &cfg).await.unwrap();
        assert!(result.starts_with("http://127.0.0.1:"));
    }

    #[tokio::test]
    async fn private_dns_answers_block_the_renderer() {
        let (cmd, marker) = script("rebind", "echo ran > $PIDFILE\nprintf ok\n");
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        let private: IpAddr = "10.0.0.1".parse().unwrap();
        let render = async |cfg: FetchConfig, ips: Vec<IpAddr>| {
            render_resolved(
                &cmd,
                "https://rebind.example/",
                &cfg,
                RENDER_TIMEOUT,
                |_, _| async move { Ok(ips) },
            )
            .await
        };
        for ips in [vec![private], vec![public, private], vec![]] {
            let err = render(FetchConfig::default(), ips).await.unwrap_err();
            assert!(matches!(err, Error::BlockedAddress(_)), "{err}");
        }
        assert!(!marker.exists());

        let allowed = FetchConfig {
            allowed_cidrs: vec!["10.0.0.0/8".parse().unwrap()],
            ..Default::default()
        };
        assert_eq!(render(allowed, vec![private]).await.unwrap(), "ok");
        let delegated = FetchConfig {
            allow_private_proxy: true,
            ..Default::default()
        };
        assert_eq!(render(delegated, vec![private]).await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        // The second script exits at once, leaving only the sub-child holding stdout.
        for (name, body) in [
            ("hang", "sleep 30 &\necho $! > $PIDFILE\nwait\n"),
            ("orphan", "sleep 30 &\necho $! > $PIDFILE\n"),
        ] {
            let (cmd, pid_file) = script(name, body);
            let started = Instant::now();
            let err = render_html(&cmd, URL, &FetchConfig::default(), Duration::from_secs(1))
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Timeout(1000)), "{err}");
            assert!(started.elapsed() < Duration::from_secs(5));
            assert_dies(&pid_file).await;
        }
    }

    #[tokio::test]
    async fn success_and_cancellation_leave_no_sub_process() {
        let (cmd, pid_file) = script(
            "success",
            "sleep 30 >/dev/null &\necho $! > $PIDFILE\nprintf '<p>ok</p>'\n",
        );
        let html = render_spa_html(&cmd, URL).await.unwrap();
        assert_eq!(html, "<p>ok</p>");
        assert_dies(&pid_file).await;

        let (cmd, pid_file) = script("cancel", "sleep 30 &\necho $! > $PIDFILE\nwait\n");
        let task = tokio::spawn(async move { render_spa_html(&cmd, URL).await });
        while std::fs::read_to_string(&pid_file).map_or(true, |s| !s.ends_with('\n')) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        assert_dies(&pid_file).await;
    }
}
