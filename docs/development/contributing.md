# Development and contributing

## Running Tests

```bash
cargo test --workspace --all-features
```

## Linting

```bash
cargo fmt
cargo clippy --workspace --all-targets --all-features
```

## CI/CD

GitHub Actions runs fmt/clippy/doc, an Ubuntu + macOS test matrix, a compatibility suite, `cargo-machete`, coverage, release builds (x86_64/aarch64 Linux, aarch64 macOS) and a separate `cargo-audit`/`cargo-deny` workflow. See [CI.md](../../CI.md).


Fork, branch, make your change with tests, run `cargo fmt` and `cargo clippy`, open a pull request. See [CI.md](../../CI.md).
