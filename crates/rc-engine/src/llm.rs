//! Optional OpenAI-compatible structured extraction client for `/v1/extract`.

use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{Error, Result};

const MAX_CONTEXT_BYTES: usize = 32 * 1024;
const MAX_LLM_RESP_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
}

impl LlmConfig {
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var("RUSTCRAWL_LLM_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())?;
        let parsed = reqwest::Url::parse(&base_url).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let api_key = std::env::var("RUSTCRAWL_LLM_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let model = std::env::var("RUSTCRAWL_LLM_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "gpt-4o-mini".into());
        Some(Self {
            base_url,
            api_key,
            model,
        })
    }
}

/// Calls an OpenAI-compatible `/chat/completions` endpoint in JSON mode.
pub async fn extract_with_llm(
    _client: &reqwest::Client,
    cfg: &LlmConfig,
    markdown: &str,
    prompt: Option<&str>,
    schema: Option<&Value>,
) -> Result<Value> {
    let mut ctx = markdown;
    if ctx.len() > MAX_CONTEXT_BYTES {
        let mut end = MAX_CONTEXT_BYTES;
        while !ctx.is_char_boundary(end) {
            end -= 1;
        }
        ctx = &ctx[..end];
    }
    let instruction = prompt.unwrap_or("Extract structured fields from the document.");
    let user_msg = if let Some(sch) = schema {
        format!(
            "Instruction: {instruction}\nJSON Schema: {sch}\nReturn ONLY valid JSON matching the schema.\n\nDocument:\n{ctx}"
        )
    } else {
        format!("Instruction: {instruction}\nReturn ONLY valid JSON.\n\nDocument:\n{ctx}")
    };
    let payload = json!({
        "model": cfg.model,
        "temperature": 0,
        "response_format": { "type": "json_object" },
        "messages": [
            { "role": "system", "content": "Extract facts strictly from the provided document. Never invent missing values." },
            { "role": "user", "content": user_msg }
        ]
    });
    let mut endpoint = format!("{}/chat/completions", cfg.base_url);
    let endpoint_url = reqwest::Url::parse(&endpoint)
        .map_err(|_| Error::InvalidInput("invalid LLM endpoint URL".into()))?;
    let origin = endpoint_url.origin();
    // A loopback endpoint (local Ollama/vLLM) may only redirect within its origin.
    let local_endpoint = match endpoint_url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    };
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if local_endpoint {
        builder = builder.resolve("localhost", ([127, 0, 0, 1], 0).into());
    } else {
        crate::net::validate_public_url(&endpoint)?;
        builder = builder.dns_resolver(crate::net::public_dns_resolver());
    }
    let client = builder
        .build()
        .map_err(|_| Error::Network("LLM client setup failed".into()))?;
    let mut send_key = true;
    let mut resp = None;
    for _ in 0..=3 {
        let mut req = client
            .post(&endpoint)
            .timeout(Duration::from_secs(30))
            .json(&payload);
        if send_key && let Some(key) = &cfg.api_key {
            req = req.bearer_auth(key);
        }
        let r = req.send().await.map_err(|e| {
            if e.is_timeout() {
                Error::Timeout(30_000)
            } else {
                Error::Network("LLM extraction request failed".into())
            }
        })?;
        if r.status().is_redirection()
            && let Some(loc) = r.headers().get("location").and_then(|v| v.to_str().ok())
            && let Ok(base) = reqwest::Url::parse(&endpoint)
            && let Ok(next) = base.join(loc)
        {
            if !matches!(next.scheme(), "http" | "https") {
                return Err(Error::RedirectLimit(
                    "LLM redirect to a non-HTTP(S) URL".into(),
                ));
            }
            if local_endpoint {
                // Otherwise a local endpoint could redirect the call at metadata.
                if next.origin() != origin {
                    return Err(Error::RedirectLimit(
                        "LLM redirect left the local endpoint origin".into(),
                    ));
                }
            } else if crate::net::validate_public_url(next.as_str()).is_err() {
                return Err(Error::RedirectLimit(
                    "LLM redirect to a non-public URL".into(),
                ));
            }
            // Once the chain leaves the configured origin, the key stays stripped.
            send_key &= next.origin() == origin;
            endpoint = next.to_string();
            continue;
        }
        resp = Some(r);
        break;
    }
    let mut resp =
        resp.ok_or_else(|| Error::RedirectLimit("LLM exceeded redirect limit".into()))?;
    if !resp.status().is_success() {
        return Err(Error::UpstreamStatus {
            status: resp.status().as_u16(),
            retry_after: None,
        });
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| Error::Network("LLM response stream failed".into()))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_LLM_RESP_BYTES {
            return Err(Error::BodyLimit("LLM response exceeds 1 MiB".into()));
        }
        buf.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&buf)
        .map_err(|_| Error::ParseLimit("invalid LLM JSON envelope".into()))?;
    let content = body
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::ParseLimit("LLM response missing message content".into()))?;
    serde_json::from_str::<Value>(content.trim())
        .map_err(|_| Error::ParseLimit("LLM returned non-JSON content".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::routing::post;

    async fn serve(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    async fn echo_auth(headers: HeaderMap) -> String {
        let content = json!({ "auth": headers.contains_key("authorization") }).to_string();
        json!({ "choices": [{ "message": { "content": content } }] }).to_string()
    }

    async fn run(base_url: String) -> Result<Value> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        let cfg = LlmConfig {
            base_url,
            api_key: Some("secret".into()),
            model: "m".into(),
        };
        extract_with_llm(&client, &cfg, "doc", None, None).await
    }

    fn redirect_to(location: String) -> axum::Router {
        axum::Router::new().route(
            "/chat/completions",
            post(move || async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(header::LOCATION, location)],
                )
            }),
        )
    }

    #[tokio::test]
    async fn bearer_key_stays_on_the_configured_origin() {
        // A loopback endpoint may not be redirected to another origin at all.
        let other = serve(axum::Router::new().route("/chat/completions", post(echo_auth))).await;
        let base = serve(redirect_to(format!("{other}/chat/completions"))).await;
        assert!(matches!(run(base).await, Err(Error::RedirectLimit(_))));

        let base = serve(redirect_to("/moved".into()).route("/moved", post(echo_auth))).await;
        assert_eq!(run(base).await.unwrap(), json!({ "auth": true }));

        let base = serve(redirect_to("file:///etc/passwd".into())).await;
        assert!(matches!(run(base).await, Err(Error::RedirectLimit(_))));
    }

    #[tokio::test]
    async fn local_endpoint_cannot_redirect_at_metadata_or_arbitrary_hosts() {
        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://localhost:1/chat/completions",
        ] {
            let base = serve(redirect_to(target.into())).await;
            assert!(
                matches!(run(base).await, Err(Error::RedirectLimit(_))),
                "{target} must be refused"
            );
        }
    }

    #[tokio::test]
    async fn only_explicit_loopback_can_use_private_addresses() {
        for base in [
            "http://169.254.169.254",
            "http://10.1.2.3",
            "http://[::ffff:127.0.0.1]",
        ] {
            assert!(matches!(
                run(base.into()).await,
                Err(Error::BlockedAddress(_))
            ));
        }
        let base = serve(axum::Router::new().route("/chat/completions", post(echo_auth))).await;
        assert_eq!(
            run(base.replace("127.0.0.1", "localhost")).await.unwrap(),
            json!({"auth": true})
        );
    }

    #[test]
    fn endpoint_host_classification_prefers_public_names() {
        let public = |raw: &str| crate::net::validate_public_url(raw).is_ok();
        assert!(public("https://api.openai.com"));
        assert!(public("https://8.8.8.8/v1"));
        assert!(!public("http://127.0.0.1:11434"));
        assert!(!public("http://localhost:8000"));
        assert!(!public("http://ollama.localhost:11434"));
        assert!(!public("http://169.254.169.254"));
        assert!(!public("http://10.1.2.3"));
        assert!(!public("http://[::1]:11434"));
    }
}
