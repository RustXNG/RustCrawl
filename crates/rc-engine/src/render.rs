//! Optional out-of-process JS renderer hook for SPA fallback.
//! Invokes the configured executable directly (no shell) with the validated URL
//! as the sole argument and reads rendered HTML from stdout with strict caps.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::error::{Error, Result};
use crate::net::{FetchConfig, validate_public_url_with_cidrs};

const MAX_RENDERED_HTML: usize = 8 * 1024 * 1024;
const RENDER_TIMEOUT: Duration = Duration::from_secs(15);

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
    let checked = validate_public_url_with_cidrs(url, &cfg.allowed_cidrs)?;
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
    if let Some(proxy) = cfg
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cmd.env("HTTP_PROXY", proxy)
            .env("HTTPS_PROXY", proxy)
            .env("ALL_PROXY", proxy);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Network(format!("renderer spawn failed: {e}")))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Network("failed to open renderer stdout".into()))?;

    let bytes = tokio::time::timeout(RENDER_TIMEOUT, async {
        let mut out = Vec::new();
        let mut limited = (&mut stdout).take((MAX_RENDERED_HTML + 1) as u64);
        limited.read_to_end(&mut out).await.map(|_| out)
    })
    .await
    .map_err(|_| Error::Timeout(RENDER_TIMEOUT.as_millis() as u64))?
    .map_err(|e| Error::Network(format!("renderer read failed: {e}")))?;

    let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .map_err(|_| Error::Timeout(RENDER_TIMEOUT.as_millis() as u64))?
        .map_err(|e| Error::Network(format!("renderer wait failed: {e}")))?;

    if !status.success() {
        return Err(Error::Network(format!(
            "renderer exited with status {status}"
        )));
    }
    if bytes.len() > MAX_RENDERED_HTML {
        return Err(Error::BodyLimit("rendered HTML exceeds 8 MiB".into()));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
