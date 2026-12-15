# Quirky managed gateway build

[Mercury documentation](INDEX.md)

## Purpose

Build, verify and hand over the headless gateway that Quirky installs on a user's Mac. It runs without Cargo, CPython or Mercury Desktop on that machine, and it can't be talked into starting Python by its profile.

## Overview

The managed build is `hermes-gateway` compiled with the `quirky-managed` Cargo feature on top of the default features, so the Reliquary crates stay linked even though the build refuses to mount them. Without the feature nothing changes: every gate below compiles to a no-op, and `runtime.describe` carries no `build` member.

A managed binary refuses these routes whatever the profile's settings, installed plugins or environment say:

| Capability id | What is refused |
| --- | --- |
| `python_plugins` | Plugins served by the Hermes Python host, and installing their Python packages |
| `python_memory` | `memory_provider: plugin:<id>`; `memory.provider.set` and `config.set` refuse it, and a hand-edited profile gets no Python memory turn |
| `python_cron_scripts` | Scheduled jobs whose script is a `.py` file. Shell scripts still run |
| `python_host_discovery` | Finding `hermes-python-host` (next to the binary or at `HERMES_PYTHON_HOST`) or a Python Hermes agent (`hermes` on `PATH`, `~/.local/bin/hermes`, `~/.hermes/hermes-agent`) |
| `plugin_auto_update` | The startup and daily plugin catalog refresh. The loop never starts, and `config.set plugin_auto_update true` is refused |
| `plugin_catalog` | Fetching the remote plugin catalog on request |
| `python_execution` | A plugin, MCP or scheduled-job process that is a Python interpreter, `pip`, `uv` or the Python host, named directly, through `env`, or by a script's `#!` line |
| `reliquary_memory` | Mounting or enrolling Reliquary memory; `memory.provider.set` and `config.set` refuse `reliquary`, and `memory.providers` lists it `unsupported`. Its background processing calls models outside a granted turn, and removal from its derived indexes isn't qualified |
| `unmetered_skill_drafting` | `/learn`, `/refine` and `skill.curator.consolidate`, which call the model outside a granted turn. Learning goes through a turn granted `skill_manage`, which only stages a review, or a host-drafted `skill.import` |

Native skills, MCP over HTTP and installed stdio plugins, delegation, notes memory, and Anthropic Messages behave as in the standard build. Reliquary stays linked, for its license notices and source offer, but is never mounted. Discord, Telegram, Slack and Teams messaging stay in. WhatsApp is left out, because its linked adapter runs a Node bridge the headless artifact doesn't ship. A command the model runs through the terminal tool isn't covered here. Execution policy for tools is the job of the host-issued policy contract below.

### Errors a client sees

A refused RPC fails with code `4001`, `data.reason` `unsupported_capability` and `data.capability` set to one of the ids above. The message starts with `unsupported_capability: <id>`. A refusal deeper in a turn, such as a cron run or a plugin that cannot start, carries the same text in its error. `memory.providers` lists a selected Python plugin with `status: "unsupported"` and leaves `effective` null.

### What the binary reports about itself

`runtime.describe` gains a `build` member, and `hermes-gateway --build-info` prints the same object plus `protocol` and `version`:

```json
{"profile":"quirky-managed",
 "unsupported_capabilities":["python_plugins","python_memory","python_cron_scripts","python_host_discovery","plugin_auto_update","plugin_catalog","python_execution","reliquary_memory","unmetered_skill_drafting"],
 "authorization":{"contract":"execution-policy-v1","supported_versions":[1],"required":true,
   "methods":["session.policy.bind","session.policy.get","session.policy.revoke"]},
 "protocol":"hermes-gateway-v1","version":"0.3.1"}
```

`authorization` is the same object `runtime.describe` reports at its top level. In a managed binary `required` is always true. `supported_versions` lists only policy versions every launch path enforces; the manifest copies it, and the artifact is eligible for signing only while it is `[1]` and `required` is true.

### Launching it

A managed gateway always runs in required execution-policy mode. That holds whatever its flags, `GatewayConfig` or `HERMES_GATEWAY_EXECUTION_POLICY` say, on every path that starts one: `gateway run`, `gateway host` and the owner a CLI client would spawn. Quirky launches it like this:

```sh
hermes-gateway gateway run --port 0 --data-dir <profile> --host-key-stdin --parent-lifetime-stdin [--parent-grace-seconds 0-60]
```

- The first line on standard input is the host key: 32 to 512 visible ASCII characters. Without one the gateway refuses to start. A profile served by `gateway host` without one fails to start too.
- The control socket's ticket, token, provider, stop and drain verbs need that key as `params.host_key`. Identity, profile resolution and readiness stay open.
- A session with no active binding runs no turn: `prompt.submit` fails with `4403 policy_required`. Only the host's private client may call `session.policy.bind` and `session.policy.revoke`. Every MCP grant needs a `schema_digest`.
- With `--parent-lifetime-stdin`, the gateway drains and exits when the launcher's end of standard input closes.

The wire contract and its conformance vectors are in [the gateway README](../crates/gateway/README.md) and [`execution-policy-v1.json`](../crates/gateway/tests/fixtures/execution-policy-v1.json).

### Hard spending budgets

A managed gateway can bound every model request with the host's spending limits. Quirky sets `HERMES_RUST_BASE_URL` to its loopback relay (`/v1/messages`, `/v1/chat/completions`, or `/v1/responses`), `HERMES_RUST_API_KEY` to the route token the relay accepts, and `QUIRKY_SPEND_RELAY` to the same URL as the base. The gateway advertises `quirky-spend-grant-v1` and `quirky-native-providers-v1` in `runtime.describe.capabilities` (and `write-manifest.sh` includes `quirky-native-providers-v1` in `features`), reports `"budget":{"contract":"quirky-spend-grant-v1","mode":"hard",...}` in `runtime.describe`, takes a `spend_grant` on each `prompt.submit` from the host, and sends model requests only to the relay on the matching native protocol, each carrying its admission's grant. A set `QUIRKY_SPEND_RELAY` that isn't a loopback HTTP native relay URL (`/v1/messages`, `/v1/chat/completions`, or `/v1/responses`) equal to the base (or paired with a non-default provider kind) stops startup. Without it the budget is `off` and the gateway runs as before, which is how the packaged smoke runs. The contract, its refusals and its headers are in [the gateway README](../crates/gateway/README.md#hard-spending-budgets), and [`quirky-spend-grant-v1.json`](../crates/gateway/tests/fixtures/quirky-spend-grant-v1.json) is the fixture both sides test against.

## Build the unsigned artifact

On an Apple Silicon Mac with the Xcode command line tools, `jq` and `rustup`, from a clean checkout:

```sh
packaging/quirky/build-macos-arm64.sh <out-dir>
packaging/quirky/package.sh <out-dir> <dist-dir>
```

The build uses the toolchain pinned in [`packaging/quirky/rust-toolchain`](../packaging/quirky/rust-toolchain), fetches the locked dependencies, then builds offline. It reads no signing credentials. `SOURCE_DATE_EPOCH` is the commit time, and checkout, Cargo and rustup paths are remapped for Rust and C, so two machines produce the same bytes.

`<out-dir>` holds exactly these regular files:

| File | Contents |
| --- | --- |
| `hermes-gateway` | The unsigned arm64 executable, carrying only the linker's ad-hoc signature |
| `mercury-build.json` | The build manifest |
| `LICENSE`, `LICENSE-HERMES-AGENT` | Hermes Rust and Hermes Agent MIT licenses |
| `RELIQUARY-NOTICE`, `RELIQUARY-MPL-2.0` | The Reliquary notice the binary prints with `--licenses`, and the MPL-2.0 text from the locked checkout |
| `LODESTONE-LICENSE` | The MIT license of Lodestone, which Reliquary links |
| `THIRD-PARTY-NOTICES` | Every crate linked into the binary: name, version, declared license, source, and the license and notice files it publishes |
| `SOURCE-OFFER` | Corresponding source for each MPL-2.0 component, including the modified `vendor/reliquary-project-environment` at the built commit |
| `DIVERGENCES.md` | Each file this fork changes from the upstream pin, and why |

`package.sh` packs them into `mercury-gateway-quirky-managed-<version>-<sha12>-aarch64-apple-darwin.tar.gz`, a flat ustar archive with fixed owners and times, and writes `<archive>.manifest.json` beside it. That detached manifest is `mercury-build.json` plus `archive {name, sha256, size}`. The archive never holds its own digest.

### Manifest fields

`mercury-build.json` (`schemaVersion` 1) records `name`, `version`, `upstream` and `fork` (repository and 40-hex SHA), `target`, `rust` (rustc and cargo versions), `profile`, `features`, `buildCommand`, `sourceDateEpoch` and `cargoLockSha256`. It also has `wireContract` (`hermes-gateway-v1` and the crate version), `minimumQuirkyBuild` and `profileSchema` from [`packaging/quirky/compatibility.json`](../packaging/quirky/compatibility.json), `runtimeAuthorization`, `eligibleForSigning`, `unsupportedCapabilities`, `binary` (unsigned digest and size), `nativeLibraries` (dynamic links from `otool -L` and statically bundled C or assembly crates) and `thirdPartyCrates`. Finally, `files` lists every file except the manifest itself. The runtime fields are copied from `--build-info`, so they can't disagree with the executable.

## Verify a package

Each verifier exits non-zero and names every problem it found. A package passes only when all its checks hold.

- `packaging/quirky/verify-archive.sh <archive> <manifest> [fork-sha] [unpack-dir]` checks the archive digest, size and name, refuses members that aren't flat regular files, and compares the detached manifest with the archived one. It then runs `verify-build.sh` on the unpacked files.
- `packaging/quirky/verify-build.sh <dir> [fork-sha]` checks the exact file set and every digest and size. It also checks that the executable is thin arm64 and links only `/usr/lib` and system frameworks, with no Python library. The binary must hold none of the Python plugin bridge or CPython text, and its `--build-info` and `--licenses` must match the manifest and `RELIQUARY-NOTICE`. The notices must be present, and `SOURCE-OFFER` must name the built commit and the locked Reliquary commit. It refuses a manifest unless `runtimeAuthorization` is required, enforces exactly version 1 with the bind, get and revoke methods, and `eligibleForSigning` is true.
- `packaging/quirky/verify-signature.sh <executable> <team-id> <signed-sha256> [<mercury-build.json> <unsigned-sha256>]` accepts a signed executable only when its digest is pinned and codesign verifies it strictly. The signature must chain from a Developer ID Application certificate to Apple's root and carry the expected team, the hardened runtime and a secure timestamp. Gatekeeper must report a notarized Developer ID signature, and the unsigned manifest must name the unsigned digest and be eligible for signing.

## Sign and notarize

Signing runs only in Quirky's trusted CI, which holds the Developer ID and notary credentials. That job checks out this repository at a pinned SHA, runs `build-macos-arm64.sh`, signs `hermes-gateway` with the hardened runtime and no entitlements, notarizes it, and writes the final manifest the installer trusts. It must refuse a build whose `eligibleForSigning` is not `true`. This repository has no signing secrets. Its CI proves only that `verify-signature.sh` refuses unsigned, ad-hoc, tampered, unpinned and ineligible inputs.

## What CI runs

The [Quirky managed build](../.github/workflows/quirky-managed.yml) workflow runs on pushes to `avatar-bots-mercury`, `mercury/996-*` and `mercury/1006-*` branches, and on demand. Each job runs on macOS 15:

- `managed-tests` runs the gate tests with `--features quirky-managed`, then launches the managed gateway in hard-budget and `off` modes against a relay fixture (`--test spend_grant`).
- `standard-tests` runs the same gates in the standard build, which must refuse nothing, with the pinned CPython and a built `hermes-python-host` as upstream Build provisions them, so the Python cron and memory tests prove the stock routes still work. Only this job has Python.
- Two `build` replicas build and package from different checkout paths on separate runners.
- `verify` fails unless the two archives are byte-identical. It runs `verify-archive.sh`, [`check-divergences.sh`](../packaging/quirky/check-divergences.sh) and [`negative-tests.sh`](../packaging/quirky/negative-tests.sh), which damages good packages in 28 ways and fails unless each verifier refuses each one with the expected reason.
- `smoke` unpacks the verified archive, with no build tools used, and runs [the packaged smoke](../scripts/quirky-managed-smoke/smoke.mjs). Its clean round runs chat, memory, skill and MCP turns in a sandbox that hides Python, developer tools, Homebrew, `/usr/local`, `/Applications`, `/Users` and the network. Its sentinel round repeats them on a hostile profile with sentinel Python programs planted everywhere the standard build looks, then waits past the plugin update window. Every round runs under a system-wide `fs_usage` exec trace, started through a root-owned copy of [exec-trace.sh](../scripts/quirky-managed-smoke/exec-trace.sh) that signals only the tracer it started and fails the round when the tracer has to be killed; the job first runs that wrapper's tests. A round fails on any sentinel launch, traced Python launch attempt, catalog refresh or Python process. A control round first proves the sandbox refuses a direct `python3` launch and the trace still sees it. Dispatch the workflow with `smoke_artifact_run` set to an earlier run's id to rerun only the smoke against that run's verified artifact; a rerun never becomes a rollback target.
- `retain` finds the newest earlier `quirky-managed-qualified` artifact that a successful run of this workflow built from a commit in the history of `avatar-bots-mercury` or `main`, and verifies it and its smoke results with [`check-rollback.sh`](../packaging/quirky/check-rollback.sh). Artifacts from other runs or from unmerged commits are skipped, and the chosen one's manifest must name the commit its run built. The check fails rather than start a new chain when a GitHub answer it needs is missing, or when the last target from reviewed history has expired. Only a run on `avatar-bots-mercury` or `main` then uploads its own package as the new rollback target for 90 days. A development branch runs the same tests, smoke and check but never enters the rollback pool.

## Related docs

- [Gateway API and headless operations](../crates/gateway/README.md)
- [Build, test, and ship](development.md)
- [Downstream divergences](../packaging/quirky/DIVERGENCES.md)

## Notes

The clean round emulates a Mac without developer tools by sandboxing the gateway on a hosted runner that has them; it isn't a fresh machine. The unified log can miss sandbox events, so a quiet log is recorded as evidence but never counted as proof; the exec trace and the sentinels are the proof. The sentinel round has Python allowed by the sandbox, so its zero-launch result comes from the binary.
