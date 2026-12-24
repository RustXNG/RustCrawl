//! Optional out-of-process JS renderer hook for SPA fallback.
//! Invokes the configured executable directly (no shell) with the validated URL
//! as the sole argument and reads rendered HTML from stdout with strict caps.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::error::{Error, Result};
use crate::net::validate_public_url;

const MAX_RENDERED_HTML: usize = 8 * 1024 * 1024;
const RENDER_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs the operator-configured renderer executable against a validated public URL.
pub async fn render_spa_html(renderer_cmd: &str, url: &str) -> Result<String> {
    let checked = validate_public_url(url)?;
    let mut parts = renderer_cmd.split_whitespace();
    let Some(program) = parts.next() else {
        return Err(Error::InvalidInput("empty renderer command".into()));
    };
    let extra_args: Vec<&str> = parts.collect();

    let mut child = Command::new(program)
        .args(extra_args)
        .arg(checked.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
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
