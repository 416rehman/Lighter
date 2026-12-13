## Summary

<!-- Briefly describe what this PR changes and why. -->

## Related Issue

<!-- Fixes #... -->

## Checks

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --locked --workspace --all-targets -- -D warnings`
- [ ] `cargo clippy --locked -p lighter-cli --no-default-features --features bundled-host -- -D warnings`
- [ ] Relevant unit/integration tests pass (`cargo test --locked ...`)
- [ ] No GPL crates introduced into `lighter-cli`, `lighter-ui`, `lighter-worker`, or shell extensions (`cargo xtask license-check --locked`)
- [ ] Updated docs (`README.md`, `docs/USAGE.md`, `docs/INSTALL.md`, `CHANGELOG.md`) if user-facing behavior changed
