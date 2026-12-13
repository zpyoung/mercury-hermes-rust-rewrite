# Downstream divergences from upstream Mercury

This fork builds the Quirky managed gateway from upstream `itsflownium/mercury-hermes-rust-rewrite` at `cda9167e28368f1bad57dbb8a8d123897c94ff51`. Every file that differs from that commit is listed here with why. [`check-divergences.sh`](check-divergences.sh) fails CI when a changed file has no line here. Without the `quirky-managed` feature, the Rust changes compile to upstream behavior.

## Managed build gates

- `crates/engine/src/managed.rs`: the `quirky-managed` capability list, the `unsupported_capability` error, and the refusal and Python program decisions. Each takes whether the build is managed, so the standard build's tests cover both outcomes.
- `crates/engine/src/lib.rs`: declares the `managed` module.
- `crates/engine/Cargo.toml`, `crates/gateway/core/Cargo.toml`, `crates/gateway/Cargo.toml`: the `quirky-managed` feature.
- `crates/engine/src/plugins.rs`: `python_host` and `python_hermes` find nothing, Python plugin installs are refused, and the Python plugin bridge isn't compiled in.
- `crates/engine/src/plugins/runtime.rs`: Python plugin workers and the legacy bridge are refused before any process starts.
- `crates/engine/src/plugins/updates.rs`: the remote plugin catalog isn't fetched.
- `crates/engine/src/plugins/bridge_source_tests.rs`: the legacy bridge source is written when missing or changed and reused when current.
- `crates/engine/src/plugins/python_fixtures.rs`: the sentinel fixture scripts the discovery and managed-bridge tests share, with a readiness check that each one runs and records its launch.
- `crates/engine/src/plugins/managed_bridge_tests.rs`: the managed build refuses the legacy bridge at its entry with a typed error and launches no sentinel.
- `crates/engine/src/plugins/python_discovery_tests.rs`: standard-build tests for Python discovery, the legacy bridge and package installs, each case in its own process with fixture shell scripts in place of Python.
- `crates/engine/src/plugin_worker.rs`, `crates/engine/src/mcp.rs`: a worker or stdio MCP server that would run Python is refused before spawning.
- `crates/engine/src/cron/script.rs`: `.py` job scripts are refused, and a Python program in the script command is checked.
- `crates/gateway/src/plugin_updates.rs`, `crates/gateway/src/lib.rs`: the plugin update loop doesn't start. `runtime.describe` and `--build-info` report the build, and refusals map to the `unsupported_capability` wire error.
- `crates/gateway/src/owner/cli.rs`: `hermes-gateway --build-info`, and the `--require-execution-policy`, `--host-key-stdin` and `--parent-lifetime-stdin` launch flags.
- `crates/gateway/src/bundled.rs`: the managed build registers no WhatsApp adapters. The linked one needs the bundled Node bridge, and its bridge lookup embeds the build checkout's path, which breaks reproducibility.
- `crates/gateway/src/methods.rs`: `config.set` refuses `plugin_auto_update: true` and `memory_provider: plugin:<id>`.
- `crates/gateway/src/python_memory.rs`: plugin memory providers are refused and reported `unsupported`.
- `crates/gateway/src/python_memory_tests.rs`, `crates/gateway/src/managed_build_tests.rs`: the hostile-profile gateway test.

## Host-issued execution policy

The `execution-policy-v1` contract, merged from the fork's policy work. The managed build always runs it in required mode.

- `crates/engine/src/execution_policy.rs`, `crates/engine/src/offered_tools.rs`, `crates/engine/src/subagents.rs`, `crates/engine/src/subagents/execution.rs`, `crates/engine/tests/execution_policy.rs`: policy parsing, canonical digests, inventory resolution and turn-time enforcement, including for delegated children.
- `crates/gateway/src/session_policy.rs`: the policy mode, host key, bindings and `session.policy.*` methods. `launch_mode` puts every managed gateway in required mode, and `authorization` is the description `runtime.describe` and `--build-info` share.
- `crates/gateway/src/authority.rs`, `crates/gateway/src/permissions.rs`, `crates/gateway/src/owner/mod.rs`: admission under the policy, the method permissions, and the host key on control-socket verbs.
- `crates/gateway/tests/session_policy.rs`, `crates/gateway/tests/fixtures/execution-policy-v1.json`: the contract tests and conformance vectors.
- `.github/workflows/execution-policy.yml`: the policy workflow for its own branches.

## Session identity on MCP calls

The `mcp-session-binding-v1` extension. Without an `mcp_session` grant on `session.policy.bind`, profile MCP requests are unchanged.

- `crates/engine/src/mcp_session.rs`, `crates/engine/src/mcp_session/transport_tests.rs`: the grant, its in-memory capability, the session and call headers and the transport tests.
- `crates/engine/src/execution_policy.rs`, `crates/engine/src/lib.rs`, `crates/engine/src/subagents.rs`: a binding holds the grant and gives each admitted turn and delegated child its own view.
- `crates/engine/src/mcp.rs`, `crates/engine/src/mcp/http.rs`, `crates/engine/src/connector.rs`: the headers go only to the bound profile endpoint, every request rechecks the binding, and a bound endpoint gets no batching, hooks, model `_meta` or URLs in errors.
- `crates/gateway/src/session_policy.rs`, `crates/gateway/src/lib.rs`: grant validation and one-time capabilities on `session.policy.bind`, the turn view at admission, and the `runtime.describe` member.
- `crates/gateway/tests/mcp_session.rs`, `crates/gateway/tests/fixtures/mcp-session-binding-v1.json`: the two-session integration test and conformance vectors.

## Packaging and verification

- `packaging/quirky/`: the build entrypoint, toolchain and compatibility pins, notice staging, manifest writer, package and signature verifiers, refusal cases, divergence and rollback checks, and this file.
- `scripts/quirky-managed-smoke/`: the packaged smoke driver, with the fake provider and client from Quirky's M01 qualification harness.
- `.github/workflows/quirky-managed.yml`: the managed build workflow.

## Documentation

- `docs/quirky-managed-build.md`: the managed build contract.
- `docs/INDEX.md`, `docs/development.md`, `docs/verification.md`, `crates/gateway/README.md`: links to it and the managed memory behavior.
