---
name: verify-whistle
description: Run local verification checks for 0cwa/collie-whistle (fmt, strict clippy, unit tests, live binary conformance suite, and container smoke).
---

# Verify `collie-whistle`

## Prerequisites
- Rust toolchain with `rustfmt` and `clippy` (use rustup toolchain in `~/.cargo/bin`; unset `RUSTC_WRAPPER` if `sccache` conflicts).
- `bash` + `curl` for `conformance/run.sh`.

## Fast inner loop
```sh
cargo test --locked <test_name>
```

## Full local verification (matches `ci.yml`)
```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
cargo test --locked
WHISTLE_LISTEN=127.0.0.1:8080 target/release/collie-whistle &
pid=$!; trap 'kill "$pid" 2>/dev/null || true' EXIT
for _ in $(seq 50); do curl -fs http://127.0.0.1:8080/v1/health && break; sleep 0.2; done
conformance/run.sh http://127.0.0.1:8080
```

## Repro-first and incident-to-check discipline
- Write a failing unit test or conformance fixture (verified against stock ntfy behavior) before fixing a bug; payloads stay opaque.
- Any test run that collects 0 tests is a failure.
- Update this skill in the same PR when build, test, or conformance commands change.
