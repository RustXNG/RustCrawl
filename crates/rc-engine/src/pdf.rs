//! Bounded PDF text extraction using `pdftotext` (Poppler) without shell invocation.

use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::doc::{Document, Meta, chunk_markdown, sha256_hex};
use crate::error::{Error, Result};

const MAX_PDF_TEXT_BYTES: usize = 4 * 1024 * 1024;
const PDF_TIMEOUT: Duration = Duration::from_secs(15);

/// Checks if a response payload looks like a PDF by content type or magic header.
pub fn is_pdf(content_type: &str, bytes: &[u8]) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    media == "application/pdf" || bytes.starts_with(b"%PDF-")
}

/// Extracts text from PDF bytes via `pdftotext -layout - -` with strict timeout and byte cap.
pub async fn extract_pdf_document(
    url: &str,
    bytes: &[u8],
    max_bytes: usize,
    include_chunks: bool,
) -> Result<Document> {
    let t0 = Instant::now();
    let cap = max_bytes.clamp(256, MAX_PDF_TEXT_BYTES);
    let mut child = Command::new("pdftotext")
        .args(["-layout", "-enc", "UTF-8", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Error::ParseLimit(format!("pdftotext unavailable: {e}")))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::ParseLimit("failed to open pdftotext stdin".into()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::ParseLimit("failed to open pdftotext stdout".into()))?;

    let input = bytes.to_vec();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
    });

    let read_res = tokio::time::timeout(PDF_TIMEOUT, async {
        let mut out = Vec::new();
        let mut limited = (&mut stdout).take((cap + 1) as u64);
        limited.read_to_end(&mut out).await.map(|_| out)
    })
    .await
    .map_err(|_| Error::Timeout(PDF_TIMEOUT.as_millis() as u64))?
    .map_err(|e| Error::ParseLimit(format!("pdftotext read failed: {e}")))?;

    let _ = writer.await;
    let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .map_err(|_| Error::Timeout(PDF_TIMEOUT.as_millis() as u64))?
        .map_err(|e| Error::ParseLimit(format!("pdftotext wait failed: {e}")))?;
    if !status.success() && read_res.is_empty() {
        return Err(Error::ParseLimit(format!(
            "pdftotext exited with status {status}"
        )));
    }

    let truncated = read_res.len() > cap;
    let mut slice = if truncated {
        &read_res[..cap]
    } else {
        &read_res[..]
    };
    while !slice.is_empty() && std::str::from_utf8(slice).is_err() {
        slice = &slice[..slice.len() - 1];
    }
    let content = String::from_utf8_lossy(slice)
        .replace('\x0c', "\n\n---\n\n")
        .trim()
        .to_string();
    let fp = rc_native::xxh64(content.as_bytes(), 0);
    let sh = rc_native::simhash64(content.as_bytes());
    let chunks = if include_chunks {
        chunk_markdown(&content, 512, 64)
    } else {
        Vec::new()
    };

    Ok(Document {
        url: url.to_string(),
        content,
        raw: None,
        meta: Meta {
            content_type: Some("application/pdf".into()),
            ..Default::default()
        },
        links: Vec::new(),
        follow_links: Vec::new(),
        json_ld: Vec::new(),
        chunks,
        xxh64: format!("{fp:016x}"),
        simhash64: format!("{sh:016x}"),
        sha256: sha256_hex(bytes),
        spa_hint: false,
        truncated,
        parse_us: t0.elapsed().as_micros() as u64,
        meta_refresh: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pdf_by_header_or_magic() {
        assert!(is_pdf("application/pdf; charset=binary", b""));
        assert!(is_pdf("application/octet-stream", b"%PDF-1.7\n"));
        assert!(!is_pdf("image/png", b"\x89PNG"));
    }
}
