//! Bounded PDF text extraction using `pdftotext` (Poppler) without shell invocation.

use std::process::{ExitStatus, Stdio};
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

/// Returns the largest length `<= cap` that does not split a UTF-8 character.
fn utf8_cut(buf: &[u8], cap: usize) -> usize {
    if buf.len() <= cap {
        return buf.len();
    }
    let mut end = cap;
    while end > 0 && buf[end] & 0xC0 == 0x80 {
        end -= 1;
    }
    end
}

/// Pipes `input` through `command`, reading at most `cap + 1` bytes of stdout.
async fn run_extractor(
    mut command: Command,
    input: &[u8],
    cap: usize,
    timeout: Duration,
) -> Result<(Vec<u8>, ExitStatus)> {
    let mut child = command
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

    let outcome = tokio::time::timeout(timeout, async {
        // A child may exit without draining stdin; its status reports failures.
        let write = async move {
            let _ = stdin.write_all(input).await;
            let _ = stdin.shutdown().await;
        };
        let read = async {
            let mut out = Vec::new();
            let res = (&mut stdout)
                .take((cap + 1) as u64)
                .read_to_end(&mut out)
                .await;
            // Past the cap, stop the child so neither pipe can stall.
            if res.is_err() || out.len() > cap {
                let _ = child.start_kill();
            }
            res.map(|_| out)
        };
        let ((), out) = tokio::join!(write, read);
        let out = out.map_err(|e| Error::ParseLimit(format!("pdftotext read failed: {e}")))?;
        let status = child
            .wait()
            .await
            .map_err(|e| Error::ParseLimit(format!("pdftotext wait failed: {e}")))?;
        Ok((out, status))
    })
    .await
    .unwrap_or(Err(Error::Timeout(timeout.as_millis() as u64)));

    if outcome.is_err() {
        let _ = tokio::time::timeout(Duration::from_secs(2), child.kill()).await;
    }
    outcome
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
    match crate::pdf_native::extract_pdf_native(bytes) {
        Ok(out) => {
            let mut content = out.markdown;
            let mut truncated = false;
            if content.len() > cap {
                content.truncate(utf8_cut(content.as_bytes(), cap));
                truncated = true;
            }
            let fp = rc_native::xxh64(content.as_bytes(), 0);
            let sh = rc_native::simhash64(content.as_bytes());
            let chunks = if include_chunks {
                chunk_markdown(&content, 512, 64)
            } else {
                Vec::new()
            };
            return Ok(Document {
                url: url.to_string(),
                content,
                raw: None,
                meta: Meta {
                    title: (!out.title.is_empty()).then_some(out.title),
                    author: (!out.author.is_empty()).then_some(out.author),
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
            });
        }
        Err(crate::pdf_native::PdfError::UnsupportedEncoding(_)) => {}
        Err(e) => return Err(Error::ParseLimit(e.to_string())),
    }

    let mut command = Command::new("pdftotext");
    command.args(["-layout", "-enc", "UTF-8", "-", "-"]);
    let (read_res, status) = run_extractor(command, bytes, cap, PDF_TIMEOUT).await?;
    if !status.success() && read_res.is_empty() {
        return Err(Error::ParseLimit(format!(
            "pdftotext exited with status {status}"
        )));
    }

    let (content, truncated) = format_pdf_text(&read_res, cap);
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

fn format_pdf_text(raw: &[u8], cap: usize) -> (String, bool) {
    let formatted =
        String::from_utf8_lossy(&raw[..utf8_cut(raw, cap)]).replace('\x0c', "\n\n---\n\n");
    let text = formatted.trim();
    let end = utf8_cut(text.as_bytes(), cap);
    (text[..end].to_owned(), raw.len() > cap || end < text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatted_text_respects_final_byte_limit() {
        let pages = "Page 00\n\x0c".repeat(24);
        assert_eq!(pages.len(), 216);
        let (content, truncated) = format_pdf_text(pages.as_bytes(), 256);
        assert!(truncated);
        assert_eq!(content.len(), 256);
        for cap in 8..11 {
            assert_eq!(
                format_pdf_text("a\x0c日".as_bytes(), cap),
                ("a\n\n---\n\n".into(), true)
            );
        }
        assert_eq!(
            format_pdf_text("a\x0c日".as_bytes(), 11),
            ("a\n\n---\n\n日".into(), false)
        );
    }

    #[test]
    fn detects_pdf_by_header_or_magic() {
        assert!(is_pdf("application/pdf; charset=binary", b""));
        assert!(is_pdf("application/octet-stream", b"%PDF-1.7\n"));
        assert!(!is_pdf("image/png", b"\x89PNG"));
    }

    #[test]
    fn utf8_cut_never_splits_a_character() {
        let text = "aあ𠮷".as_bytes();
        for (cap, want) in [(0, 0), (1, 1), (3, 1), (4, 4), (7, 4), (8, 8), (99, 8)] {
            assert_eq!(utf8_cut(text, cap), want, "cap {cap}");
        }
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_stdin_is_bounded_by_the_timeout() {
        // Far larger than a pipe buffer, so the write blocks on a non-reading child.
        let input = vec![0u8; 4 * 1024 * 1024];
        let started = Instant::now();
        for script in ["exec sleep 30", "exec >&-; exec sleep 30"] {
            let err = run_extractor(sh(script), &input, 1024, Duration::from_millis(300))
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Timeout(300)), "{err}");
        }
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capped_output_stops_the_child_without_timing_out() {
        let input = vec![0u8; 4 * 1024 * 1024];
        let (out, _) = run_extractor(sh("exec yes"), &input, 1024, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(out.len(), 1025);
    }
}
