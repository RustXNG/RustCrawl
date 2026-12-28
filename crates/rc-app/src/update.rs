//! Self-update command (`rustcrawl update [--check] [--from DIR]`).
//! Uses CalVer tags (`vYYYY.MMDD.PATCH`, plus legacy `vYYYY.M.D`), SHA-256 verification, or source rebuilds.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rc_engine::search::rustxng_client;
use serde_json::Value;

const REPO: &str = "RustXNG/RustCrawl";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "Usage: rustcrawl update [--check] [--from DIR]
  --check     Check the release or source revision without installing
  --from DIR  Fast-forward a clean checkout of origin's default branch,
              then build and install even if the checkout is current
  -h, --help  Show this help";

#[derive(Debug, Default, PartialEq)]
struct Options {
    check_only: bool,
    from: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Option<Options>, String> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        return Ok(None);
    }
    let mut opts = Options::default();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--check" {
            if opts.check_only {
                return Err("duplicate --check".into());
            }
            opts.check_only = true;
            continue;
        }
        let dir = if arg == "--from" {
            args.next().unwrap_or_default()
        } else {
            arg.strip_prefix("--from=")
                .ok_or_else(|| format!("unexpected argument: {arg}"))?
        };
        if dir.trim().is_empty() || dir.starts_with('-') {
            return Err("--from requires a directory".into());
        }
        if opts.from.replace(PathBuf::from(dir)).is_some() {
            return Err("duplicate --from".into());
        }
    }
    Ok(Some(opts))
}

pub async fn run(args: &[String]) {
    let opts = match parse_args(args) {
        Ok(Some(opts)) => opts,
        Ok(None) => {
            println!("{USAGE}");
            return;
        }
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            std::process::exit(2);
        }
    };
    let result = if let Some(dir) = opts.from {
        if !dir.join("Cargo.toml").is_file() {
            eprintln!("not a RustCrawl source directory: {}", dir.display());
            std::process::exit(2);
        }
        update_from_source(&dir, opts.check_only)
    } else {
        check_github_release(opts.check_only).await
    };
    match result {
        Ok(msg) => println!("{msg}"),
        Err(e) => {
            eprintln!("update failed: {e}");
            std::process::exit(1);
        }
    }
}

fn update_from_source(dir: &Path, check_only: bool) -> Result<String, String> {
    let (local, branch, remote) = resolve_revs(dir)?;
    if check_only {
        return Ok(if local == remote {
            format!("source up to date ({local})")
        } else {
            format!("source differs: {local} -> {remote}")
        });
    }
    verify_checkout(dir, &branch, &local)?;
    let installed = if local != remote {
        git(dir, &["fetch", "--quiet", "origin", &branch])?;
        git(dir, &["merge", "--ff-only", &remote])?;
        // A fast-forward-only merge leaves HEAD untouched when the checkout is ahead.
        verify_at_or_ahead(dir, &branch, &remote)?
    } else {
        local
    };
    // HEAD cannot tell us whether a previous build or install succeeded.
    let built = build_binary(dir)?;
    verify_checkout(dir, &branch, &installed)?;
    let exe = std::env::current_exe()
        .and_then(|exe| atomic_install(&built, &exe))
        .map_err(|e| format!("failed to replace binary: {e}"))?;
    Ok(format!("installed {} from {installed}", exe.display()))
}

fn build_binary(dir: &Path) -> Result<PathBuf, String> {
    let output = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--locked",
            "--bin",
            "rustcrawl",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(dir)
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|e| format!("cargo build: {e}"))?;
    if !output.status.success() {
        return Err("cargo build --release --locked failed".into());
    }
    // Cargo configuration can redirect artifacts outside target/release.
    output
        .stdout
        .split(|&b| b == b'\n')
        .find_map(|line| {
            let msg: Value = serde_json::from_slice(line).ok()?;
            if msg["reason"] == "compiler-artifact" && msg["target"]["name"] == "rustcrawl" {
                return msg["executable"].as_str().map(PathBuf::from);
            }
            None
        })
        .ok_or_else(|| "cargo did not report a rustcrawl executable".into())
}

fn verify_checkout(dir: &Path, branch: &str, commit: &str) -> Result<(), String> {
    if git_out(dir, &["symbolic-ref", "HEAD"])? != branch
        || git_out(dir, &["rev-parse", "--verify", "HEAD"])? != commit
    {
        return Err(format!("expected {branch} at {commit}"));
    }
    if !git(dir, &["status", "--porcelain", "--untracked-files=normal"])?.is_empty() {
        return Err("source checkout must be clean".into());
    }
    Ok(())
}

fn is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .map_err(|e| format!("git merge-base --is-ancestor: {e}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!("git merge-base --is-ancestor failed with {status}")),
    }
}

fn verify_at_or_ahead(dir: &Path, branch: &str, remote: &str) -> Result<String, String> {
    if git_out(dir, &["symbolic-ref", "HEAD"])? != branch {
        return Err(format!("expected branch {branch}"));
    }
    let head = git_out(dir, &["rev-parse", "--verify", "HEAD"])?;
    if head != remote && !is_ancestor(dir, remote, &head)? {
        return Err(format!("expected {branch} at or ahead of {remote}"));
    }
    if !git(dir, &["status", "--porcelain", "--untracked-files=normal"])?.is_empty() {
        return Err("source checkout must be clean".into());
    }
    Ok(head)
}

fn resolve_revs(dir: &Path) -> Result<(String, String, String), String> {
    let local = git_out(dir, &["rev-parse", "--verify", "HEAD"])?;
    let head = git_out(dir, &["ls-remote", "--symref", "origin", "HEAD"])?;
    let mut lines = head.lines();
    let branch = lines
        .next()
        .and_then(|s| s.strip_prefix("ref: "))
        .and_then(|s| s.strip_suffix("\tHEAD"))
        .filter(|s| s.starts_with("refs/heads/"))
        .ok_or("cannot determine origin's default branch")?;
    let remote = lines
        .next()
        .and_then(|s| s.strip_suffix("\tHEAD"))
        .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("cannot determine origin's HEAD commit")?;
    Ok((local, branch.into(), remote.into()))
}

fn git_out(dir: &Path, args: &[&str]) -> Result<String, String> {
    let text = git(dir, args)?;
    if text.is_empty() {
        return Err(format!("git {} returned no output", args.join(" ")));
    }
    Ok(text)
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let cmd = args.join(" ");
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git {cmd}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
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
    let expected_hash = parse_sha256sums(&sums, asset_name)?;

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

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_sha256sums(sums: &str, asset_name: &str) -> Result<String, String> {
    let mut found: Option<String> = None;
    for line in sums.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts
            .next()
            .ok_or_else(|| "SHA256SUMS contains malformed line".to_string())?;
        let name = parts
            .next()
            .map(|n| n.trim_start_matches('*'))
            .ok_or_else(|| "SHA256SUMS contains malformed line".to_string())?;
        if !is_sha256_hex(hash) {
            return Err(format!("SHA256SUMS contains invalid hash for {name}"));
        }
        if name == asset_name {
            if let Some(prev) = &found {
                if prev != hash {
                    return Err(format!(
                        "SHA256SUMS has conflicting entries for {asset_name}"
                    ));
                }
            } else {
                found = Some(hash.to_string());
            }
        }
    }
    found.ok_or_else(|| format!("SHA256SUMS missing entry for {asset_name}"))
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
            let joined = current
                .join(loc)
                .map_err(|e| format!("invalid redirect URL: {e}"))?;
            current = rc_engine::validate_public_url(joined.as_str())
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

struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn atomic_write_exec(dst: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut nonce = [0u8; 6];
    getrandom::fill(&mut nonce)
        .map_err(|e| std::io::Error::other(format!("getrandom failed: {e}")))?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("rustcrawl");
    let tmp = dst.with_file_name(format!(".{name}.{suffix}.new"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = std::fs::metadata(dst)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0o755);
        opts.mode(mode);
        mode
    };
    let mut f = opts.open(&tmp)?;
    let mut guard = TempFileGuard {
        path: tmp.clone(),
        active: true,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, dst)?;
    guard.active = false;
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
    fn arguments_are_resolved_before_update() {
        let parse =
            |args: &[&str]| parse_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        for args in [
            &["--from", "repo", "--help"][..],
            &["-h"],
            &["--from", "--help"],
        ] {
            assert_eq!(parse(args), Ok(None));
        }
        for args in [
            &["--from"][..],
            &["--from="],
            &["--from", "--check"],
            &["--from=--check"],
            &["--from", ""],
            &["--from=a", "--from", "b"],
            &["--check", "--check"],
            &["--chek"],
            &["repo"],
            &["--from=a", "--bogus"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        assert_eq!(parse(&[]), Ok(Some(Options::default())));
        let check = Options {
            check_only: true,
            from: Some("repo".into()),
        };
        assert_eq!(parse(&["--check", "--from", "repo"]), Ok(Some(check)));
        assert_eq!(
            parse(&["--from=repo", "--check"]),
            parse(&["--check", "--from", "repo"])
        );
    }

    #[test]
    fn calver_is_compared_numerically() {
        let cmp = compare_calver;
        assert_eq!(cmp("2026.12.26", "2026.12.24"), Some(Ordering::Greater));
        assert_eq!(cmp("2026.12.24", "2026.12.24"), Some(Ordering::Equal));
        assert_eq!(cmp("v2026.9.1", "2026.12.1"), Some(Ordering::Less));
        assert_eq!(cmp("2026.12.24.1", "2026.12.24"), Some(Ordering::Greater));
        assert_eq!(cmp("2026.12.24.0", "2026.12.24"), Some(Ordering::Equal));
        assert_eq!(cmp("2026.1228.0", "2026.12.29"), Some(Ordering::Greater));
        assert_eq!(cmp("2026.1228.1", "2026.1228.0"), Some(Ordering::Greater));
        assert_eq!(cmp("2027.105.0", "2026.1231.9"), Some(Ordering::Greater));
        assert_eq!(cmp("2027.105.0", "2027.105.1"), Some(Ordering::Less));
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

    #[test]
    fn sha256sums_validates_format_and_conflicts() {
        let good = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let other = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let sums = format!("{good}  rustcrawl-linux-x86_64\n{other} *rustcrawl-macos-aarch64\n");
        assert_eq!(
            parse_sha256sums(&sums, "rustcrawl-linux-x86_64").unwrap(),
            good
        );
        // Reject uppercase hex and short hashes.
        let upper = good.to_ascii_uppercase();
        assert!(
            parse_sha256sums(
                &format!("{upper}  rustcrawl-linux-x86_64"),
                "rustcrawl-linux-x86_64"
            )
            .is_err()
        );
        assert!(
            parse_sha256sums("deadbeef  rustcrawl-linux-x86_64", "rustcrawl-linux-x86_64").is_err()
        );
        // Reject conflicting duplicates, accept identical duplicates.
        let dup_bad = format!("{good}  rustcrawl-linux-x86_64\n{other}  rustcrawl-linux-x86_64\n");
        assert!(parse_sha256sums(&dup_bad, "rustcrawl-linux-x86_64").is_err());
        let dup_ok = format!("{good}  rustcrawl-linux-x86_64\n{good}  rustcrawl-linux-x86_64\n");
        assert_eq!(
            parse_sha256sums(&dup_ok, "rustcrawl-linux-x86_64").unwrap(),
            good
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_exec_preserves_existing_mode() {
        use std::os::unix::fs::PermissionsExt;
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let dir = std::env::temp_dir().join(format!("rc-upd-mode-{}", u64::from_ne_bytes(nonce)));
        std::fs::create_dir(&dir).unwrap();
        let dst = dir.join("rustcrawl");
        std::fs::write(&dst, b"old").unwrap();
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o750)).unwrap();

        atomic_write_exec(&dst, b"new").unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        let mode = std::fs::metadata(&dst).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_at_or_ahead_accepts_local_ahead_and_rejects_diverged() {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).unwrap();
        let dir = std::env::temp_dir().join(format!("rc-upd-ahead-{}", u64::from_ne_bytes(nonce)));
        std::fs::create_dir(&dir).unwrap();
        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "1").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", "base"]);
        let base = git_out(&dir, &["rev-parse", "HEAD"]).unwrap();

        std::fs::write(dir.join("a.txt"), "2").unwrap();
        run_git(&["commit", "-q", "-am", "ahead"]);
        let ahead = git_out(&dir, &["rev-parse", "HEAD"]).unwrap();

        assert_eq!(
            verify_at_or_ahead(&dir, "refs/heads/main", &base).unwrap(),
            ahead
        );

        run_git(&["checkout", "-q", "-b", "other", &base]);
        std::fs::write(dir.join("b.txt"), "3").unwrap();
        run_git(&["add", "b.txt"]);
        run_git(&["commit", "-q", "-m", "diverge"]);
        assert!(verify_at_or_ahead(&dir, "refs/heads/other", &ahead).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
