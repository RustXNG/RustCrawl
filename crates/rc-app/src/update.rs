//! Self-update command (`rustcrawl update [--check] [--from DIR]`).
//! Uses CalVer tags (`vYYYY.M.D`), SHA-256 verification, or source rebuilds.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rc_engine::search::rustxng_client;
use serde_json::Value;

const REPO: &str = "RustXNG/RustCrawl";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub async fn run(args: &[String]) {
    let check_only = args.iter().any(|a| a == "--check");
    let from_dir = args
        .iter()
        .find_map(|a| a.strip_prefix("--from=").map(PathBuf::from))
        .or_else(|| {
            args.windows(2)
                .find(|w| w[0] == "--from")
                .map(|w| PathBuf::from(&w[1]))
        });

    if let Some(dir) = from_dir {
        update_from_source(&dir, check_only);
        return;
    }

    match check_github_release(check_only).await {
        Ok(msg) => println!("{msg}"),
        Err(e) => {
            eprintln!("update failed: {e}");
            std::process::exit(1);
        }
    }
}

fn update_from_source(dir: &Path, check_only: bool) {
    if !dir.join("Cargo.toml").exists() {
        eprintln!("not a RustCrawl source directory: {}", dir.display());
        std::process::exit(2);
    }
    let st = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["fetch", "--quiet", "origin"])
        .status();
    if !st.is_ok_and(|s| s.success()) {
        eprintln!("git fetch failed in {}", dir.display());
        std::process::exit(1);
    }
    let (local, target_ref, remote) = match resolve_revs(dir) {
        Ok(revs) => revs,
        Err(e) => {
            eprintln!("cannot check for updates: {e}");
            std::process::exit(1);
        }
    };
    println!("local={local} {target_ref}={remote}");
    if local == remote {
        println!("already up to date");
        return;
    }
    if check_only {
        println!("update available: {local} -> {remote}");
        return;
    }
    let pull = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["pull", "--ff-only"])
        .status();
    if !pull.is_ok_and(|s| s.success()) {
        eprintln!("git pull --ff-only failed");
        std::process::exit(1);
    }
    let build = Command::new("cargo")
        .arg("build")
        .arg("--release")
        .arg("--locked")
        .current_dir(dir)
        .status();
    if !build.is_ok_and(|s| s.success()) {
        eprintln!("cargo build --release --locked failed");
        std::process::exit(1);
    }
    let built = dir.join("target/release/rustcrawl");
    match std::env::current_exe().and_then(|exe| atomic_install(&built, &exe)) {
        Ok(exe) => println!("updated {} ({local} -> {remote})", exe.display()),
        Err(e) => {
            eprintln!("failed to replace binary: {e}");
            std::process::exit(1);
        }
    }
}

/// Returns `(local, target_ref, remote)`, failing rather than comparing blanks.
fn resolve_revs(dir: &Path) -> Result<(String, String, String), String> {
    let local = git_out(dir, &["rev-parse", "--short", "HEAD"])?;
    // `origin/HEAD` is unset in some clones.
    let target_ref = git_out(
        dir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .unwrap_or_else(|_| "origin/main".into());
    let remote = git_out(dir, &["rev-parse", "--short", &target_ref])?;
    Ok((local, target_ref, remote))
}

fn git_out(dir: &Path, args: &[&str]) -> Result<String, String> {
    let cmd = args.join(" ");
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git {cmd}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || text.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {cmd} failed: {}", err.trim()));
    }
    Ok(text)
}

/// Compares dot-separated numeric versions; `None` if either is not numeric.
fn compare_calver(a: &str, b: &str) -> Option<Ordering> {
    let parse = |v: &str| {
        let mut parts = v
            .trim_start_matches('v')
            .split('.')
            .map(|p| p.parse::<u64>().ok())
            .collect::<Option<Vec<_>>>()?;
        while parts.last() == Some(&0) {
            parts.pop();
        }
        Some(parts)
    };
    Some(parse(a)?.cmp(&parse(b)?))
}

async fn check_github_release(check_only: bool) -> Result<String, String> {
    let client = rustxng_client().map_err(|e| e.to_string())?;
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let resp = client
        .get(&url)
        .header("accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("release check failed: {e}"))?;
    if resp.status().as_u16() == 404 {
        return Ok(format!(
            "current version: v{CURRENT_VERSION} (no GitHub Release published yet; use `rustcrawl update --from <repo-dir>`)"
        ));
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub API HTTP {}", resp.status()));
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("invalid release JSON: {e}"))?;
    let tag = json
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let remote = tag.trim_start_matches('v');
    if remote.is_empty() {
        return Err("release missing tag_name".into());
    }
    match compare_calver(remote, CURRENT_VERSION) {
        Some(Ordering::Greater) => {}
        Some(Ordering::Equal) => {
            return Ok(format!("already up to date (v{CURRENT_VERSION})"));
        }
        Some(Ordering::Less) => {
            return Ok(format!(
                "v{CURRENT_VERSION} is newer than the latest release {tag}; nothing to do"
            ));
        }
        None => return Err(format!("cannot compare release tag {tag}")),
    }
    if check_only {
        return Ok(format!("update available: v{CURRENT_VERSION} -> {tag}"));
    }

    let asset_name = expected_asset_name();
    let assets = json
        .get("assets")
        .and_then(Value::as_array)
        .ok_or("release missing assets")?;
    let bin_url = assets
        .iter()
        .find(|a| a.get("name").and_then(Value::as_str) == Some(asset_name))
        .and_then(|a| a.get("browser_download_url"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("no asset named {asset_name} in {tag}"))?;
    let sums_url = assets
        .iter()
        .find(|a| a.get("name").and_then(Value::as_str) == Some("SHA256SUMS"))
        .and_then(|a| a.get("browser_download_url"))
        .and_then(Value::as_str)
        .ok_or("release missing SHA256SUMS; refusing unverified binary")?;

    let sums = fetch_github_bytes(&client, sums_url, 15, 256 * 1024).await?;
    let sums = String::from_utf8_lossy(&sums);
    let expected_hash = sums
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next()?.trim_start_matches('*');
            (name == asset_name).then(|| hash.to_ascii_lowercase())
        })
        .ok_or_else(|| format!("SHA256SUMS missing entry for {asset_name}"))?;

    let bytes = fetch_github_bytes(&client, bin_url, 60, 64 * 1024 * 1024).await?;
    let actual_hash = rc_engine::doc::sha256_hex(&bytes);
    if actual_hash != expected_hash {
        return Err(format!(
            "SHA-256 mismatch for {asset_name}: expected {expected_hash}, got {actual_hash}"
        ));
    }

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    atomic_write_exec(&exe, &bytes).map_err(|e| format!("install failed: {e}"))?;
    Ok(format!(
        "updated {} to {tag} (SHA-256 verified)",
        exe.display()
    ))
}

async fn fetch_github_bytes(
    client: &rc_engine::search::SearchClient,
    url: &str,
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut current =
        rc_engine::validate_public_url(url).map_err(|e| format!("invalid URL: {e}"))?;
    for _ in 0..=3 {
        let host = current.host_str().unwrap_or("").to_ascii_lowercase();
        let allowed = host == "github.com"
            || host == "api.github.com"
            || host == "objects.githubusercontent.com"
            || host.ends_with(".githubusercontent.com");
        if current.scheme() != "https" || !allowed {
            return Err(format!("refusing download from unexpected host: {host}"));
        }
        let mut resp = client
            .get(current.clone())
            .timeout(Duration::from_secs(timeout_secs))
            .send()
            .await
            .map_err(|e| format!("download failed: {e}"))?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("redirect missing Location")?;
            current = current
                .join(loc)
                .map_err(|e| format!("invalid redirect URL: {e}"))?;
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!("download HTTP {}", resp.status()));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("stream failed: {e}"))?
        {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return Err("download exceeds size cap".into());
            }
            buf.extend_from_slice(&chunk);
        }
        return Ok(buf);
    }
    Err("exceeded redirect limit".into())
}

fn expected_asset_name() -> &'static str {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "rustcrawl-linux-x86_64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "rustcrawl-linux-aarch64"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "rustcrawl-macos-aarch64"
    } else {
        "rustcrawl-unknown"
    }
}

fn atomic_write_exec(dst: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut nonce = [0u8; 6];
    let _ = getrandom::fill(&mut nonce);
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("rustcrawl");
    let tmp = dst.with_file_name(format!(".{name}.{suffix}.new"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn atomic_install(src: &Path, dst: &Path) -> std::io::Result<PathBuf> {
    let bytes = std::fs::read(src)?;
    atomic_write_exec(dst, &bytes)?;
    Ok(dst.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calver_is_compared_numerically() {
        let cmp = compare_calver;
        assert_eq!(cmp("2026.12.26", "2026.12.24"), Some(Ordering::Greater));
        assert_eq!(cmp("2026.12.24", "2026.12.24"), Some(Ordering::Equal));
        assert_eq!(cmp("v2026.9.1", "2026.12.1"), Some(Ordering::Less));
        assert_eq!(cmp("2026.12.24.1", "2026.12.24"), Some(Ordering::Greater));
        assert_eq!(cmp("2026.12.24.0", "2026.12.24"), Some(Ordering::Equal));
        assert_eq!(cmp("nightly", "2026.12.24"), None);
    }

    #[test]
    fn git_failures_are_not_reported_as_up_to_date() {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let dir = std::env::temp_dir().join(format!("rc-update-{}", u64::from_ne_bytes(nonce)));
        std::fs::create_dir(&dir).unwrap();
        let init = Command::new("git").arg("init").arg("-q").arg(&dir).status();
        assert!(init.unwrap().success());
        let err = resolve_revs(&dir).unwrap_err();
        assert!(err.contains("rev-parse"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
