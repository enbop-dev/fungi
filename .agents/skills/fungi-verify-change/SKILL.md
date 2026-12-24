---
name: fungi-verify-change
description: Verify substantive Fungi code, test, or build changes with relevant tests and real runtime evidence when needed.
---

# Verify Fungi changes

Identify the changed behavior, affected crates, features, and platforms. Read `TESTING.md` to choose the smallest appropriate test; prefer existing fixtures and `fungi_daemon::test_support` over bespoke daemon setup. Reproduce a reported bug when practical, and assert the user-visible behavior, not just successful execution.

For substantive changes, run focused tests first, then the repository baseline:

```sh
cargo fmt --all -- --check
cargo build
cargo test --all
```

Use existing caches and binaries built from the intended revision and features. Check the relevant platform matrix in `.github/workflows/tests.yml` and `.github/workflows/android-tests.yml`. Rerun affected checks after fixes; do not repeatedly run costly suites without a reason.

Escalate only when the changed behavior requires it:

- Real CLI, daemon, or relay behavior: use the standalone binaries listed in `crates/tests/Cargo.toml` or the local A/B lab described in `TESTING.md`. Standalone binaries and ignored tests are not exercised by `cargo test --all`.
- Lab work: select a unique owned lab directory and explicit binary; use minimum required trust. Verify identities, trust direction, successful bounded ping/connection, or service inspection and endpoint behavior as appropriate. Process status alone is not readiness. Stop the same lab even on failure; keep useful bounded logs and clean only owned data.
- Actual WASI execution: use `crates/daemon/scripts/real-wasi-runtime-smoke.sh` or the relevant standalone test when fake launchers cannot prove the behavior. Migration across released versions: start with migration fixtures, then explicitly run the historical-binary tests in `fungi/tests/migrate_cli.rs` if needed. External artifacts, local sockets, and historical binaries have extra prerequisites; use isolated directories, verify the source, and record the exact artifact or release and candidate revision. Never test against a user's live daemon or data.

Report commands and observed results, including ignored, unavailable, or failed checks and cleanup status. Distinguish actual runtime evidence from fixture tests or compilation. Stop when relevant assertions and the baseline pass, or report what remains blocked; do not claim unrun checks passed.
