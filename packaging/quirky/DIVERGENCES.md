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

## Hard spending budgets and native providers

The `quirky-spend-grant-v1` and `quirky-native-providers-v1` contracts agreed with Quirky's loopback relay (`/v1/messages`, `/v1/chat/completions`, `/v1/responses`). The engine change compiles into every build but does nothing until a gateway gives a turn a grant or puts the process in hard-budget mode, which only a managed build launched with `QUIRKY_SPEND_RELAY` does. A standard build refuses a `spend_grant` where upstream ignored the unknown field.

- `crates/engine/src/spend_grant.rs`, `crates/engine/src/spend_grant/tests.rs`: grants, the native relay suffix/protocol check, per-call attribution headers and the decision whether a model request may be sent.
- `crates/engine/src/provider.rs`, `crates/engine/src/provider/tests.rs`: native `/responses` endpoint detection, every model request asks that decision before any connection, each attempt carries the headers, and a relay refusal is terminal.
- `crates/engine/src/context.rs`, `crates/engine/src/lib.rs`, `crates/engine/src/subagents.rs`, `crates/engine/src/subagents/execution.rs`: compaction, the turn's own call and delegated children are attributed, fallback is off and background children are refused under a grant.
- `crates/engine/tests/spend_grant.rs`: engine turns in hard-budget mode against a relay fixture.
- `crates/gateway/src/spend_budget.rs`, `crates/gateway/src/spend_budget/tests.rs`, `crates/gateway/src/authority.rs`, `crates/gateway/src/lib.rs`, `crates/gateway/src/owner/cli.rs`: launch mode, `runtime.describe` (`quirky-spend-grant-v1` and `quirky-native-providers-v1`), and binding a grant to the admission it creates.
- `crates/gateway/tests/spend_grant.rs`, `crates/gateway/tests/fixtures/quirky-spend-grant-v1.json`: the managed gateway process test and the shared wire fixture, copied verbatim from Quirky's `src/main/mercury/__fixtures__/spend-grant-v1.json` at `f96e1a80da1856e8eac2790af5246d44aede844d`.
- `.github/workflows/spend-grant.yml`: the spend grant workflow for its own branches.

## Native memory and reviewed skills

Owner controls for notes memory (`memory-notes-v1`) and reviewed skills (`skill-transfer-v1`), for Avatar and Bots running as independent owners. Upstream behavior is unchanged except where listed.

- `crates/engine/src/memory.rs`, `crates/engine/src/memory/admin.rs`, `crates/engine/src/memory/admin/tests.rs`, `crates/engine/src/memory/sources.rs`: note attribution and revisions beside each notes file, host-written project notes, and the notes generation that makes an open conversation reload after a host change. The Markdown format and the model's `memory` tool are upstream's.
- `crates/engine/src/managed_skills.rs`, `crates/engine/src/managed_skills/pins.rs`, `crates/engine/src/managed_skills/pins/tests.rs`, `crates/engine/src/managed_skills/freshness.rs`, `crates/engine/src/managed_skills/transfer.rs`, `crates/engine/src/managed_skills/transfer/tests.rs`, `crates/engine/src/managed_skills/provenance.rs`, `crates/engine/src/managed_skills/rollback.rs`, `crates/engine/src/managed_skill_tool.rs`: turn-pinned skill reads, stale review state, and export and fenced import of an approved revision.
- `crates/gateway/src/notes_memory.rs`, `crates/gateway/src/skill_reviews.rs`, `crates/gateway/src/profile_memory.rs`: the private `memory.notes.*`, `skill.export` and `skill.import` methods, stale fields on `skill.review.*`, and the per-turn notes binding.
- `crates/gateway/src/stock_plugins.rs`, `crates/gateway/src/native_command_runner.rs`: the managed build mounts no memory plugin (`reliquary_memory`) and refuses `/learn` and `/refine` (`unmetered_skill_drafting`). `methods.rs` and `python_memory.rs`, listed above, refuse `reliquary` and `skill.curator.consolidate` the same way.
- `crates/gateway/src/teams/actions.rs`, `crates/gateway/src/teams.rs`: `memory.notes.*`, `skill.export` and `skill.import` join the owner-only `UnscopedProfile` arm of the Teams action table, beside `skill.review.*`. A Teams member calling one gets `permission_denied` and member discovery leaves it out, where an unclassified method would answer `unsupported_method`. Owner calls don't go through this table. The classification test expects 159 advertised methods, upstream's 152 plus these seven. When rebasing, keep the seven in that arm and set the count to upstream's total plus seven. Classify any method upstream adds on its own merits rather than copying these, because the owner-only arm denies every member.
- `crates/gateway/tests/native_memory.rs`: two independent owners against a loopback model, through restart, correction, forgetting, stale reviews, pinning, rollback, transfer and denied tools.
- `crates/engine/src/skill_usage_tests.rs`: upstream's skill read tests, moved unchanged out of `crates/engine/src/lib.rs` to keep that file under the repository's 2,000-line limit.
- `.github/workflows/native-memory.yml`: the native memory workflow for its own branches.

## Packaging and verification

- `Cargo.lock`: locks the `0.3.1` version bump on `hermes-gateway` and `hermes-gateway-core` so signed `quirky-native-providers-v1` builds coexist with `0.3.0`.
- `packaging/quirky/`: the build entrypoint, toolchain and compatibility pins, notice staging, manifest writer, package and signature verifiers, refusal cases, divergence and rollback checks, and this file.
- `scripts/quirky-managed-smoke/`: the packaged smoke driver, with the fake provider and client from Quirky's M01 qualification harness.
- `.github/workflows/quirky-managed.yml`: the managed build workflow.

## Documentation

- `docs/quirky-managed-build.md`: the managed build contract.
- `docs/INDEX.md`, `docs/development.md`, `docs/verification.md`, `crates/gateway/README.md`: links to it, the managed memory behavior and hard spending budgets.
