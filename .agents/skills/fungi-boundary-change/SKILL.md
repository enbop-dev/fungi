---
name: fungi-boundary-change
description: Plan changes to Fungi CLI, RPC, P2P, persisted-state, trust, or runtime lifecycle contracts before editing.
---

# Fungi boundary changes

Identify the intended behavior, affected consumers, and compatibility boundary before editing. Follow only the applicable paths:

- CLI, local daemon RPC, and remote service control are distinct interfaces. Check callers and their current contracts, including `crates/daemon-grpc/proto/fungi_daemon.proto`, `crates/util/src/protocols.rs`, and `crates/daemon/src/service_control.rs`. Preserve existing meanings and wire compatibility unless a breaking change is intentional. Regenerate changed protobuf bindings with `cargo build -p fungi-daemon-grpc` on a target other than `aarch64-unknown-linux-gnu`, with `protoc` available; inspect the generated diff. The excluded target uses checked-in bindings.
- Device registration is not incoming authorization. Preserve trust direction and the global allow-list boundary; protocol policy can only narrow it. See `crates/daemon/src/inbound_access.rs` and `crates/stream/src/policy.rs`.
- For persistent data, inspect `crates/config`, `crates/config-migrate`, and the relevant service state. Preserve identities, user data, and desired state; check migration, retry, and failure handling as applicable. Reconcile saved intent and observed runtime state instead of assuming an error means rollback.
- For service execution, inspect `crates/daemon/src/runtime` for manifest resolution, host-path grants, launch permissions, lifecycle, and provider behavior. Distinguish a real Wasmtime workload from a fake launcher or external TCP service.

For compatibility or upgrade claims, identify the baseline release and candidate revision. Consider the CLI, App, and public usage skill under `skills/fungi` when their contracts change. Update only affected documentation.

Choose the smallest positive and negative checks that demonstrate the intended boundary, including failure or restart where relevant. Proceed once the intended contract and verification are clear; surface unintended breaks or unresolved risks rather than silently broadening the change. Use `fungi-verify-change` for verification.
