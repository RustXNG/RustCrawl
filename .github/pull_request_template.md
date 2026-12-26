## Summary

<!-- Trigger, before/after behavior, and linked Issue if any. -->

## Checks

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo test --locked --workspace`
- [ ] `cargo test --locked -p rustcrawl-native --no-default-features`
- [ ] `cargo clippy --locked --workspace --all-targets -- -D warnings`
- [ ] `cargo deny --locked check`
- [ ] ASan + UBSan check (if modifying `crates/rc-native/native/`)
- [ ] Benchmark output attached with CPU model (if modifying hot paths)

## Limitations

<!-- Untested platforms, known caveats, or follow-up items. -->
