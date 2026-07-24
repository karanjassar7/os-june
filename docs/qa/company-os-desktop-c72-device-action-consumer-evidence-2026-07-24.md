# Company OS Desktop C7.2 Device-Action Consumer Evidence

Date: 2026-07-24

## Authority

- Source repository: `/Users/karan/Library/CloudStorage/Dropbox/oranges-docs/AI/Karan-Company-OS/Karan+Company-OS/company-os-desktop`
- Required source commit: `dc244864c9812078de3a53bad60d38d10a378b4f`
- Isolated worktree: `/Volumes/ExtremeSSD/gates/company-os-desktop-c72-consumer`
- Branch: `codex/harness-v2-c72-desktop-device-consumer-20260724`
- Preserved implementation predecessors: `9d6ed88f`, `5239f591`, `420e83a2`
- Server contract inspected read-only: `/Volumes/ExtremeSSD/gates/company-os-c72-device-transcription`
- Server files changed: none

## Integrity Verdict

`wired_unproven`

The packaged desktop production path is implemented, registered, compiled, and regression-tested. Tests cross the real native client functions and HTTP serialization with a deterministic local server only at the external edge. A packaged app has not yet been exercised against the accepted C7.2 server through browser authentication, Keychain, real presence, native file picker, upload, restart, and public result. This document therefore does not claim native UAT or release acceptance.

## User Outcome

When an approved server job needs audio from a Mac, Company OS Desktop now:

1. Advertises the exact approved audio capability through its token-bound device presence.
2. Polls only while that presence lease is live, then claims one exact action before opening a picker.
3. Lets the user choose one supported audio file and shows a safe, cancellable status tray.
4. Uploads the file to server transcription with all action, claim, lease, manifest, and idempotency bindings.
5. Completes or fails the durable server action and leaves the original server job to consume the result.
6. Persists a private recovery journal so a restart does not duplicate a provider call.
7. Stops when the Keychain credential, device lease, claim fence, cancellation, or server authority changes.

No local model, local transcription provider, Hermes reasoning loop, bearer, raw audio, transcript, or source path crosses the presentation IPC boundary.

## Production Composition

`Keychain conversation-v1 bearer -> POST/PATCH device presence -> GET next action -> POST claim -> private journal -> native single-file picker -> governed /api/ext/v2/voice/transcribe -> POST complete/fail -> server-owned original job`

The presence heartbeat and claimed action run concurrently so a slow presence renewal cannot starve claim renewal. Upload retries reuse the exact idempotency key, authority headers, multipart boundary, and request bytes.

## Proof

### Code

- Strict server DTO parsing, payload digest validation, claim and presence fencing.
- Private atomic `0600` journal in a `0700` directory, bounded to 16 entries.
- Supported MIME and 8 MiB file bounds; symlink, directory, empty, relative, changed, and oversized files fail closed.
- Safe UI projection contains only phase, action ID, message, cancellable flag, and file name.

### Cohesion

- Native commands are registered in the real Tauri invoke handler.
- Runtime state and recovery setup are installed before the production presence loop.
- The tray is mounted at the application shell and listens to the native event.
- The deterministic test server observes requests emitted by the production reqwest functions rather than a replacement adapter.

### Intent

- Claim occurs before picker or upload.
- No presence means no action request.
- Only one selected audio file is accepted.
- Provider-edge recovery does not replay a live claimed action.
- User cancellation settles the exact action where authority remains live.
- No local reasoning or provider selection is introduced.

### Failure

- Terminal 401/403/409/422 responses are not blindly retried.
- Safe 503/transport retries preserve byte-identical payloads.
- Claim renewal rejects changed owner, lease generation, manifest, claim generation, or claimed-at time.
- Concurrent claim-expiry extensions remain valid during completion/failure settlement without weakening immutable fences.
- Malformed recovery state, Keychain drift, presence loss, task panic, and fence loss stop local execution and leave the server to reconcile.
- Branding break-wire injects visible legacy text and confirms the gate fails.

## Commands And Results

- `pnpm install --frozen-lockfile --store-dir /Volumes/ExtremeSSD/gates/pnpm-store`: PASS.
- `pnpm exec biome check` on the new tray and its tests: PASS, zero diagnostics.
- `pnpm typecheck`: PASS.
- `pnpm build`: PASS; existing Vite dynamic-import and chunk-size warnings only.
- `pnpm branding:check`: PASS, zero unallowlisted visible June strings.
- `pnpm branding:break-wire`: PASS, both injected legacy-brand cases rejected.
- `pnpm test`: PASS, 189 files; 2,961 passed, 2 existing skips, 0 failed.
- `cargo fmt --all -- --check`: PASS.
- `cargo check --lib --locked`: PASS, zero warnings.
- `cargo clippy --lib --locked -- -D warnings`: PASS.
- Focused native consumer suite: PASS, 16 passed, 0 failed, 0 ignored.
- `cargo test --lib --locked`: PASS, 1,026 passed, 0 failed, 6 existing ignored.
- `git diff --check`: PASS.
- Added-line credential scan for common secret patterns: PASS, no matches.

All Rust build scratch used:

- `TMPDIR=/Volumes/ExtremeSSD/gates/tmp/company-os-desktop-c72-tmp`
- `CARGO_TARGET_DIR=/Volumes/ExtremeSSD/gates/tmp/company-os-desktop-c72-target`

## Disk Hygiene

- Root free before cleanup: about 6.4 GiB; SSD free: about 833 GiB.
- Removed only two owned stale helper directories from `/var/folders`: approximately 54 MiB and 445 MiB.
- Root free immediately after cleanup: about 6.9 GiB.
- Removed the lane-owned 5.1 GiB Rust target and 4.8 MiB temporary directory after all gates passed.
- Final root free after cleanup: about 8.8 GiB; SSD free: about 834 GiB.
- No remaining owned `company-os-swift-helper-*` directory was found in the current user's temporary directory.

## Changed Files

- `src-tauri/src/company_os.rs`
- `src-tauri/src/company_os_device_action.rs`
- `src-tauri/src/company_os_device_action_runtime.rs`
- `src-tauri/src/company_os_presence.rs`
- `src-tauri/src/lib.rs`
- `src/app/App.tsx`
- `src/components/company-chat/DeviceActionTray.tsx`
- `src/lib/tauri.ts`
- `src/styles/app.css`
- `src/test/device-action-tray.test.tsx`
- `docs/qa/company-os-desktop-c72-device-action-consumer-evidence-2026-07-24.md`

## Server-Owned Follow-Up

The read-only server audit found these items outside this desktop lane:

- The accepted aggregate C7.2 server commit and packaged integration environment still need to be frozen for native proof.
- The generic ext.voice route still permits a headerless non-device transcription path; the conversation-v1 device action path itself requires all six action headers.
- The current manifest qualification is fixture-backed rather than a separately accepted live manifest catalog.
- Transcript-expiry enforcement at every read projection remains server-owned.
- A terminal fail response can be returned before all stale caller fences are rechecked; this client treats mismatches as recovery rather than success.
- Provider-edge, scheduler-lock, and action-terminalization break wires remain part of server certification.

These findings were not edited or represented as fixed by this branch.

## Deferred Acceptance

Required later proof: packaged Company OS app against the accepted server, real browser-authenticated Keychain credential, real presence, native picker, upload, server result, restart after an ambiguous provider edge, cancellation/revocation, and cleanup. Independent verification must run from a clean worktree before promotion.
