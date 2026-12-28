# Contributing

## Prerequisites

- Rust 1.89+ (edition 2024)
- `clang` on Linux x86_64/aarch64 and Apple silicon for the C11 engine in `crates/rc-native` (x86_64 adds AVX2/FMA assembly; other targets or `--no-default-features` use the pure-Rust fallback with byte-identical DOM distillation, metadata, and link extraction)

## Checks

Run before opening a pull request:

```bash
cargo fmt --all -- --check
cargo test --locked --workspace
cargo test --locked -p rustcrawl-native --no-default-features
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo deny --locked check
```

For changes under `crates/rc-native/native/`, also run the ASan + UBSan step in `.github/workflows/ci.yml`.

## Benchmarks

If a change affects parsing, hashing, or SIMD kernels, include before/after output from:

```bash
cargo run --release -- bench
```

State the CPU model and relevant flags.

## Guidelines

- Keep `unsafe` confined to `crates/rc-native`.
- Do not bypass SSRF, redirect, header-stripping, or size-limit checks.
- Report security issues via [SECURITY.md](SECURITY.md), not public Issues.
- Contributions are licensed under [AGPL-3.0-or-later](LICENSE).
