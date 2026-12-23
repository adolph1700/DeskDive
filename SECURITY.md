# Security and Privacy Policy

DeskDive observes desktop screens, optionally listens to microphone input, and dispatches mouse and keyboard actions on your computer under user supervision. Because desktop control carries real local consequences, a bug that lets DeskDive act more broadly than intended or disclose private content is a security issue even when no attacker is involved.

## Reporting a vulnerability

Report suspected vulnerabilities privately through GitHub Security Advisories:

https://github.com/lymvista/DeskDive/security/advisories/new

Please do not open public issues, pull requests, or discussions for undisclosed security bugs. Include:

- the DeskDive version or commit SHA and your operating system, display server, and architecture,
- what you configured and ran, what DeskDive did, and what it should have done,
- the smallest reproducible setup using synthetic data rather than personal keys, screenshots, or recordings.

What counts as a security report:

- an action executes when it should require local `Confirm`, or continues after physical takeover, `Esc` twice, or `Stop`,
- an excluded application or protected text field is captured, traversed, or acted on contrary to the documented boundary,
- an API key, typed text, prompt, screenshot, or window title enters operational logs or leaves for an unintended endpoint,
- another local user or unauthenticated process can drive DeskDive over its IPC socket or named pipe,
- an installer, checksum verification, or helper invocation runs an unintended executable.

If a model simply chooses a poor step inside allowed boundaries, file a normal bug report instead. If you believe an API key was exposed, revoke it directly at your model provider and never paste live keys into an issue or advisory.

## Three separate privacy statements

These guarantees cover different paths and should never be conflated:

1. **Automatic reporting.** DeskDive has no built-in background analytics or crash-report uploader. It does maintain local usage and session-history JSONL records under `~/.config/deskdive/telemetry/`.
2. **Operational logs.** DeskDive's operational logs (`src/logging/`) are designed to record structural diagnostics, timing, counts, and error categories without recording prompts, replies, screenshots, microphone audio, clipboard contents, or API keys. This guarantee does not extend to arbitrary interactive stderr messages returned from remote provider error bodies.
3. **Other local storage.** Credentials, optional profile memory, session history, recordings, exported screenshots, and some platform capture intermediates may exist on disk. Disabling operational log files (`max_file_bytes = 0`) does not disable those independent storage paths.

## What leaves your computer?

### Launch modes and routing defaults

Ordinary configuration defaults are `speech = "disabled"`, `brain = "disabled"`, `decide = "local"`, `motor = "direct"`, and `verify = "os"`. Separate credential-based auto-selection runs only when launching `deskdive run` without an explicit config file.

| Mode or command | What can leave the computer | When sharing stops / fallback |
| --- | --- | --- |
| `deskdive run` (no config) | Detects available env/file credentials (prefers Gemini Live for voice, DeepSeek for `--text-only`). Selected Brain receives prompts and eligible screen frames. | With no credentials, Brain stays disabled. No automatic failover switches to an unrelated inference provider. |
| `deskdive run --text-only` | Typed prompts and eligible screen images to the selected Brain. | Disables standalone audio initialization. Caveat: attaching to an already-running voice-enabled daemon does not reconfigure the daemon's active microphone setting. |
| Explicit config (`[routing]`) | Each of the five roles (`speech`, `brain`, `decide`, `motor`, `verify`) talks only to its bound loopback, LAN, or hosted endpoint. | Validation and binding errors propagate. Note that private LAN hosts (`192.168.x.x`, `.local`) receive data outside this computer; only `127.0.0.1`, `::1`, and `localhost` stay on device. |
| `deskdive mcp` (standalone) | Disables Brain and Speech. Sends requested observation frames/metadata to the requesting MCP host; configured Decide, Motor, or Verify can still make model calls. | Ends on Stop or stdin EOF. |
| `deskdive mcp` (attached) | Uses the running daemon's active config and forwards requested observations to the MCP host. | Disconnecting an MCP client does not cancel an already-admitted operation. |
| `deskdive ui` / bare launch | Local console, config, ledger, and daemon IPC. Setup wizard only contacts providers when you run checks or save and start a session. | Provider probes and daemon startup are separate actions. |
| `daemon run` / `daemon start` | Resident session; configured speech can listen immediately on start. Optional Watch and external agents have independent lifetimes. | Session `Stop` leaves the daemon resident; `daemon stop` shuts it down. |
| `--headless` | Suppresses the HUD. Capture still runs if a display is available. | Local `Confirm` is unavailable, so confirmation-gated actions refuse immediately. |
| `standard`, `step_confirm`, `dry_run`, `guide` | Execution modes restrict actuation, not necessarily planning or visual inference. | `dry_run` plans without input; `guide` limits actions to annotation and observation. |

### Outbound data by role and optional feature

| Role or feature | Outbound payload | Boundary and stop rule |
| --- | --- | --- |
| **Brain (HTTP)** | Commands, conversation items, tool schemas/results, optional profile memory, and the current JPEG capture. | Turn-based. Prior screenshots are pruned from replay history, though retries can resend current pixels. `store: false` on OpenAI Responses is a request parameter, not proof of vendor retention. |
| **Brain (Realtime)** | Session config, instructions, model, tools, text, eligible JPEG frames, microphone PCM when enabled, tool responses, and playback events. | Connections may stay dormant between turns. Pause, physical takeover, or Stop cancels active work and drops microphone capture. |
| **Decide** | Transcript/context, action summaries, candidate labels/coordinates, optional PNG frames, and visual conditions. | Local-first Decide consults a configured remote secondary only when needed. Failed remote risk advice escalates to review. |
| **Motor (`direct` / grounding / Dexter)** | `direct` makes zero network calls. Grounding sends target query and PNG. Dexter (`vla-msgpack`) sends geometry, warm-up/successive JPEGs, instruction, pointer state, and session IDs. | Dexter connections may stay warm for subsequent goals. |
| **Verify (`os` / visual)** | `os` makes zero network calls (focus, title, clipboard digest, pixel diff stay local). Visual verifier sends before/after images and expected effect. | Hybrid verification can escalate to full before/after frames when local evidence is inconclusive. |
| **Aggregate gateway** | Role payload plus session/generation/model, JPEG, monitor geometry, active-window metadata, and pointer. | Clipboard digest predicates are deliberately omitted from aggregate requests. |
| **Speech (`passthrough` / HTTP / realtime)** | `passthrough` forwards PCM to an audio-capable Brain. HTTP transcription uploads bounded 16 kHz mono WAV segments (up to 30 s). Separate realtime transcription streams PCM without Brain instructions or memory. | Mute removes the recognizer. Certain streaming rejections retry the same WAV without streaming on the same endpoint. |
| **Wake words (`wake_enabled = true`)** | Transcript matching runs locally, but controlled transcription and optional `speech_eot` are restricted strictly to loopback hosts (`127.0.0.1`, `::1`, `localhost`). | Remote speech endpoints are rejected when wake words are enabled. |
| **Optional `speech_eot` / voice output** | `speech_eot` sends an 8-second PCM16 window without a model credential. Voice output (`/v1/audio/speech`) sends committed final replies without an API key and is disabled by default. | EOT failure accepts normal pause timing; TTS failure keeps the text reply. |
| **Watch (default off)** | Changed passive frames and configured condition to the selected visual Decider. | Non-loopback routes require `allow_remote = true` and `max_calls`. Watch can keep running during session pause until daemon cancellation. |
| **Frame Tap (default off)** | Clean RGB frames and geometry to a local authenticated subscriber. | Requires opt-in, visible indicator, clear entry evidence, and app coverage. Review or lost evidence stops sharing. |
| **CLI diagnostics** | `self-check` is strictly local. `doctor` sends DNS/TCP/TLS/HTTP GET or WS probes (query stripped, no credentials; 404/405 may probe sibling `/models` or `/healthz` on the same origin). `doctor --auth` performs an authenticated realtime handshake with no user media. `provider test` uses the same unauthenticated probe. **`bench` and `bench --gui` can send real desktop captures to configured routes.** | Note: `provider test` without `--role` on an `opencode` profile without an explicit endpoint currently falls back to the legacy loopback URL instead of the hosted catalog default; pass `--role` or an explicit endpoint until fixed. |
| **MCP, ACP uplinks, external surface, policy evaluator** | MCP sends requested JPEG/geometry/window metadata (or requested semantic snapshot) to the MCP host. ACP sends prompts and working directory to configured local executables. External policy evaluator receives step classification, app, and URL hostname (omits full payload and full URL). | External hosts and executables enforce their own network behavior. |

HTTP requests disable redirects, and realtime retries stay on the original configured URL. WebSocket transports respect environment-configured HTTP CONNECT and SOCKS5/5h proxies plus `NO_PROXY`. Model endpoints permit `http`, `https`, `ws`, and `wss`; encryption depends on the scheme you configure.

## Where data lives on disk

Let `D` denote `~/.config/deskdive`.

| Path | Contents | Access control |
| --- | --- | --- |
| `D/deskdive.toml` (or `--config`) | Providers, endpoints, routing, policy, UI settings, Watch config | Managed rewrites use atomic private replacement; initial wizard uses `File::create_new` |
| `D/env`, `.lock`, `.<UUID>.tmp` | Plaintext named API credentials (environment variables take precedence) | Strict private-file read (`0600` Unix / protected current-user Win32 DACL), symlink/reparse rejection, no implicit Windows upgrade on credential read |
| `D/memory/<profile>.md` | Optional persistent reference text (default `default`, 1,500 chars) | Private directory and upgrading read; drafts survive conflicts for recovery |
| `D/telemetry/usage-YYYY-MM-DD.jsonl` | UTC time, role, sanitized provider/model ID, token/image counts, retries, estimated cost | Private daily append (`0700`/`0600` Unix, native Win32 DACL) |
| `D/telemetry/history-YYYY-MM-DD.jsonl` | Session/turn IDs, state, timing, action classes, normalized points, confirmation flags (no prompt text or pixels) | Same private ledger |
| `D/run/deskdive.sock`, `.controller`, `.tap` (+ `.lock`) | Unix IPC endpoints and daemon nonce metadata (`$XDG_RUNTIME_DIR` or `/tmp/deskdive-<uid>-<hash>/` fallback) | Directory `0700`, socket/lock `0600`, matching UID |
| `\\.\pipe\deskdive-ipc-<SID>` | Windows local IPC named pipes | Current-user DACL, remote clients rejected, client verifies owner SID |
| `D/run/daemon.log`, `.1`, `.lock` | Bounded operational logs (default `warn`, `2 MiB x 2`, range `4 KiB-16 MiB`; `0` disables log files) | Private upgrading opens, exclusive writer lock, nonblocking 256-slot queue |
| `D/recordings/*.mp4` (and `.part`/sidecars) | Opt-in screen recordings (HUD inclusion defaults true) | Unix dir requests `0700`; native media writers do not share universal `private_fs` ACL parity or crash-safe temp cleanup |
| `<screenshots.dir>/deskdive-<UUID>.png` | Explicitly provisioned still export | Private staged file, identity/permission recheck, non-overwriting publish |
| `D/screencast/screencast-token` | Opt-in Wayland ScreenCast selection restore token | Directory `0700`, file `0600`, single-link, directory-relative `O_NOFOLLOW` |
| `$XDG_RUNTIME_DIR/deskdive-shot-<UUID>/` | KDE Spectacle full-screen temp capture and isolated config dir | Both directories request `0700`; recursive cleanup on normal drop |
| `D/run/runtime.lock`, `surface.lock`, `D/session` | Local ownership locks and remembered Linux session choice | Standard files inside config/runtime dirs |
| `<bench-output>/{samples.jsonl,summary.json,summary.csv}` | Operator-run benchmark outputs | Standard files in operator-chosen directory |

Windows private file and directory permissions are created and verified directly through native Win32 security descriptor APIs (`src/private_fs/windows.rs`) without spawning `powershell.exe`. On Unix, `private_fs` enforces `0700`/`0600`, effective UID matching, single hard-link checks where required, and explicit symlink rejection (`O_NOFOLLOW`). On Windows, reparse points are rejected in both metadata and opened handles.

### Memory clearing (`zeroize 1.9.2`)

DeskDive clears selected credential buffers when they are dropped, including stored API-key values (`SecretValue`), credential-file read/rewrite working buffers, temporary HTTP/WebSocket authorization construction strings, HTTP CONNECT request buffers, and SOCKS5 login packets (`src/config/credentials.rs`, `src/models/brain/transport.rs`, `src/models/brain/transport/proxy.rs`).

This reduces the lifetime of sensitive data in application memory. It does not guarantee removal of every copy from process memory, operating-system environment variables, allocator reallocations, initial stdin/TUI input strings, retained HTTP/Dexter header maps, TLS/kernel buffers, swap, or crash dumps. Persistent memory, transcripts, prompts, screenshots, and PCM buffers have no general zeroization contract.

## Operational logging design (`src/logging/`)

- Default level is `warn`; non-DeskDive crate targets are suppressed.
- Records are capped at `12` fields, `256 B` per field, `1,024 B` per record, and `4,096 B` per rendered line. Raw byte buffers and arbitrary error objects are omitted.
- Exit redaction strips URL credentials, queries, and fragments, masks recognized key/token prefixes and auth headers, abbreviates home paths, and escapes control sequences (CRLF/ANSI).
- After installation, panics emit a fixed `process_panic` event without the panic payload.
- Queue saturation drops new diagnostic records and counts drops rather than stalling desktop control or release paths.

## Threat model and OWASP Agentic (`ASI01-ASI10`) safeguards

No LLM-based desktop agent can guarantee complete immunity to indirect prompt steering from web pages, documents, or app UI text. DeskDive limits blast radius in OS and execution-layer code. Test counts in parentheses are direct `#[test]` / `#[tokio::test]` declarations in each source file (including conditional and ignored checks).

| OWASP Agentic Category | Implemented controls and honest limits | Primary anchors and tests |
| --- | --- | --- |
| **ASI01 Agent Goal Hijack** | Screen content is treated as data, memory as non-authoritative reference material, and every proposal passes local admission. Indirect steering remains possible. | `src/control/owner/admission.rs` · `tests/safety_v04_suite.rs` (38) |
| **ASI02 Tool Misuse & Exploitation** | Typed tool parsing, execution modes, action rules, local escalation, and target preflight. Effectiveness depends on classification and OS evidence. | `src/control/policy.rs`, `src/control/execution.rs` · `tests/mcp_suite.rs` (48), `tests/block_suite.rs` (23) |
| **ASI03 Identity & Privilege Abuse** | Single foreground grant, revocable epochs, committed proposal IDs, and same-user OS IPC identity (`peer_cred` UID on Unix, owner SID on Windows). | `src/control/owner/authority.rs`, `src/daemon/ipc/` · `tests/authority_suite.rs` (38), `tests/daemon_suite.rs` (45) |
| **ASI04 Agentic Supply Chain** | Validated executable presets, bounded local skin loading, installer `SHA256SUMS` verification, and separated signing workflow. External agents remain separate trust decisions. | `src/daemon/uplink.rs`, `scripts/install.sh` · `tests/installer_bad_checksum.rs` (1) |
| **ASI05 Unexpected Code Execution** | Typed desktop proposals, native target checks, explicit argv arrays (no shell string concatenation), and cleared helper environments (Job Objects on Windows). | `src/subprocess/mod.rs`, `src/control/native.rs` · `tests/supervised_suite.rs` (8) |
| **ASI06 Memory & Context Poisoning** | Profile-scoped memory, trusted write origins, content checks, revision-checked writes, and reference-only prompt framing. Filters cannot judge semantic trustworthiness. | `src/config/memory.rs`, `src/control/owner/dialogue/turn.rs` · `tests/memory_suite.rs` (19), `tests/reset_session_suite.rs` (6) |
| **ASI07 Insecure Inter-Agent Comm** | Closed IPC request enum, version checks, bounded frames, daemon nonce validation on extensions. External MCP hosts and agents remain outside DeskDive's control. | `src/daemon/ipc.rs`, `src/surface/local.rs` · `tests/daemon_suite.rs` (45) |
| **ASI08 Cascading Failures** | Cancellation, deadlines, bounded recovery, session spend limits, and preservation of uncertain action outcomes without blind retry. | `src/models/brain/transport.rs`, `src/control/owner/session.rs` · `tests/fault_matrix_suite.rs` (18, 2 ignored), `tests/host_suite.rs` (37) |
| **ASI09 Human-Agent Trust Exploitation** | Private `ReviewApproval` type constructible only by control code, verified physical origin, matching presentation ID, refreshed evidence, and deadlines. No MCP confirm tool exists. | `src/control/owner/review.rs`, `src/mcp.rs` · `tests/mcp_suite.rs` (48), `tests/control_suite.rs` (206) |
| **ASI10 Rogue Agents** | Physical takeover, `Esc` twice (`350 ms` window), HUD `Stop`, epoch revocation, hold release, and late-edge reconciliation. Depends on OS monitor and input backend. | `src/control/owner/intervention.rs`, `src/control/hold.rs` · `tests/authority_suite.rs` (38), `tests/safety_v04_suite.rs` (38) |

Key precision notes:

- **Local Confirm**: All four inspected native desktop backends advertise `keyboard_confirmation = false`; confirmation requires a physically verified HUD click on the local desktop.
- **Protected text entry**: `UnknownFocus` defaults to Block. On macOS, explicit Confirm eligibility requires stable identity and dual AX `NoValue` evidence. Positive protection persists for the same target until fresh clear evidence arrives.
- **App exclusions**: Native capture checks full-source coverage before capture and publication, and excludes matching or unidentified apps from semantic traversal. On native Wayland compositors lacking coverage, nonempty `excluded_apps` fails closed.
- **Physical takeover**: The release chain revokes authority, cancels queued work and holds, releases native/adapter inputs, and reconciles late native events. Unconditional latency across every possible OS stall is never claimed.

## Verify it yourself

Reproduce the privacy, logging, authority, and isolation suites from source (Linux headless runs use `xvfb-run -a` for X11 tests):

```bash
# Storage, credentials, logging canaries, memory, and recordings
cargo test --locked --lib private_fs::
cargo test --locked --lib config::credentials::
cargo test --locked --lib logging::
cargo test --locked --test logging_suite
cargo test --locked --test config_v04_suite
cargo test --locked --test memory_suite
cargo test --locked --test recording_suite

# Authority, local Confirm isolation, MCP boundary, supervision, and faults
cargo test --locked --test authority_suite
cargo test --locked --test safety_v04_suite
cargo test --locked --test block_suite
cargo test --locked --test mcp_suite
cargo test --locked --test supervised_suite
cargo test --locked --test fault_matrix_suite
```

Platform-specific checks:

- **Linux CI parity**: `xvfb-run -a cargo test --locked` and `xvfb-run -a cargo test --locked --features wayland`.
- **Windows**: `cargo test --locked --lib private_fs::`, `cargo test --locked --test native_win32_suite private_store::`, and (with NTFS symlink privilege) `cargo test --locked --test native_win32_suite private_store::file_reparse_point_never_opens_or_appends_to_private_target -- --ignored --exact`.
- **macOS**: `cargo test --locked --test native_macos_suite`.

Network egress note: running inside a `--network none` container confirms offline execution works, not that a binary never attempts outbound connections under every configuration. For strict zero-egress verification, pair explicit loopback-only routing with OS firewall rules or packet capture on the target host.

## Reviewing contributions and CI posture

Every pull request diff (including tests, build scripts, workflows, and agent instructions) is reviewed before merge:

- Fork PR CI runs in `.github/workflows/ci.yml` with `contents: read` and `persist-credentials: false`, with zero signing or release credentials.
- No `pull_request_target` workflow exists. Scheduled triage (`pr-gate.yml`, `stale.yml`) performs API-only operations without checking out PR code.
- Windows release signing is isolated to its dedicated job inside `.github/workflows/release.yml`, separate from build jobs and publication.
- Workflow supply-chain hardening: all 11 tag-based GitHub Actions across the five workflow files are pinned to immutable 40-character commit SHAs (`dtolnay/rust-toolchain@stable` continues tracking upstream Rust stable patches), and `pages.yml` scopes `pages: write` and `id-token: write` strictly to its `deploy` job.

## Official distribution channels, code signing, and audit status

Official DeskDive binaries, install scripts, and `SHA256SUMS` are published only from `https://github.com/lymvista/DeskDive` and indexed at `https://deskdive.dev/`. Always verify downloaded archives against the GitHub Release `SHA256SUMS`.

### Current signing and audit status

- **Windows code signing**: Free code signing infrastructure is integrated via [SignPath.io](https://signpath.io/) with certificate issuance by [SignPath Foundation](https://signpath.org/) for Windows release artifacts built from public source via GitHub Actions (`.github/workflows/release.yml`). **The Windows release signing certificate is currently pending issuance from SignPath Foundation**; until issued, verify official Windows builds via `SHA256SUMS`.
- **macOS code signing**: macOS binaries are currently unsigned and not notarized. Clear quarantine with `xattr -d com.apple.quarantine` after verifying `SHA256SUMS`, or build from source.
- **Third-party security audit**: DeskDive has not yet completed a paid independent third-party penetration test. All source code, dependency lockfiles, threat-model documentation, and regression suites are open for public audit.

### SignPath roles and privacy statement

- **Committers and Reviewers**: `@lymvista` (all external pull requests are reviewed before merge).
- **Approvers**: `@lymvista` (every release signing request requires manual approval).
- All signing and source repository accounts require multi-factor authentication (MFA). Only release artifacts built directly from public source in this repository via `.github/workflows/release.yml` are submitted for signing.
- This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.
