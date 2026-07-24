# C7.3 Desktop Security Compatibility Evidence

Status: `wired_unproven` pending aggregate public acceptance.

## Scope and audit

- Desktop base: `6979881b2be875cf80b07697668bd78d6a60ee7d`.
- Server reference (read-only): `06236e740973263a2a2a8e17b3bc821473db5480`.
- Existing at the desktop base: token-bound C7.1 presence, C7.2 poll/claim/renew/upload/settle, durable cancellation/restart journal, and a local-only contained Hermes turn path.
- Existing at the server reference: canonical conversation message/result contracts, context snapshot result identity, bounded child tasks, desktop background runs, governed desktop tool keys, device-action contracts, same-run recovery, conversation projection, and scheduler fail-stop requirements.
- Missing at the desktop base: the Company Chat caller still selected the legacy local-turn route; no fail-closed embedded-adapter withdrawal mode existed; selected-file recovery had a symlink check/open race and verified replacement content only after reading it.

## Production composition

```text
Company Chat workspace
  -> registered Tauri company_os_copilot_submit_message command
  -> durable managed-submission outbox
  -> POST /api/copilot/sessions/:id/messages
  -> server context / Agent Work / tools / child tasks / background execution
  -> canonical conversation messages polled by the desktop

server-approved desktop transcription
  -> C7.1 presence and public Ext v2 device-action poll
  -> exact fenced claim and user file picker
  -> no-follow open plus durable filesystem identity check before resumed read
  -> governed public voice upload and exact action settlement
  -> server same-run recovery and public result

explicit local desktop capability
  -> embedded Hermes policy
  -> enabled: existing contained/local path
  -> withdrawn, disabled, or invalid: local unavailable before resolution/install/spawn
```

The managed conversation, presence, and device-action registrations are outside the Hermes policy branch. The legacy local-turn commands remain registered only for compatibility and fail locally when the optional adapter is withdrawn.

## Proof matrix

| Proof | Command | Result |
|---|---|---|
| Server contract audit | `git -C /Volumes/ExtremeSSD/gates/company-os-c72-device-transcription grep -n -E 'PostMessageRequest\|RunTurnResult\|BoundedChildTask\|BackgroundRunClientKind\|DeviceTranscriptionActionPayload\|DeviceActionDTO' 06236e740973263a2a2a8e17b3bc821473db5480 -- packages/copilot/src/contracts.ts` | Exit 0; required C7.2 contracts present. |
| Exact managed-turn response | `node scripts/c73-server-contract-audit.mjs /Volumes/ExtremeSSD/gates/company-os-c72-device-transcription 06236e740973263a2a2a8e17b3bc821473db5480` | Exit 0; canonical POST route, exact two-message replay/new responses, and `pending: true` verified. |
| Managed native code/intent | `PATH=/Users/karan/.cargo/bin:$PATH cargo test --manifest-path src-tauri/Cargo.toml --locked --lib managed_ -- --nocapture` | Exit 0; 5 passed, 0 failed, 0 ignored, 1036 filtered; 11m31s clean compile. |
| Device boundary/failure | `PATH=/Users/karan/.cargo/bin:$PATH cargo test --manifest-path src-tauri/Cargo.toml --locked --lib company_os_device_action:: -- --nocapture` | Exit 0; 16 passed, 0 failed, 0 ignored, 1025 filtered; 0.26s tests. |
| Journal/privacy/restart/cancel | `src-tauri/target/debug/deps/os_june_lib-bb8cd7eb8e121072 'company_os_device_action_runtime::' --nocapture` | Exit 0; 4 passed, 0 failed, 0 ignored, 1037 filtered. |
| Adapter withdrawal | `src-tauri/target/debug/deps/os_june_lib-bb8cd7eb8e121072 embedded_adapter_ --nocapture` | Exit 0; 2 passed, 0 failed, 0 ignored, 1039 filtered. |
| File identity recovery | `src-tauri/target/debug/deps/os_june_lib-bb8cd7eb8e121072 selected_file_ --nocapture` | Exit 0; 4 passed, 0 failed, 0 ignored, 1037 filtered. |
| Caller and break-wire | `node_modules/.bin/vitest run src/test/company-chat-workspace.test.tsx src/test/c73-desktop-compat-boundary.test.mjs` | Exit 0; 2 files and 8 tests passed. |
| Type | `node_modules/.bin/tsc --noEmit` | Exit 0. |
| Lint/format | `node_modules/.bin/biome check scripts/c73-server-contract-audit.mjs src/components/company-chat/CompanyChatWorkspace.tsx src/lib/tauri.ts src/test/company-chat-workspace.test.tsx src/test/c73-desktop-compat-boundary.test.mjs` and `PATH=/Users/karan/.cargo/bin:$PATH cargo fmt --manifest-path src-tauri/Cargo.toml -- --check` | Exit 0; 5 frontend/audit files clean; Rust format clean. |

## Intent and failure proof

- Managed chat submits and resumes only through the canonical server messages route. Local execution and model-selection hooks are not called when the adapter is unavailable.
- Withdrawal is checked before command resolution, managed install, or process spawn. Unknown mode values fail closed without echoing configuration values.
- New journals retain device/inode identity. Recovery rejects a changed path, regular-file replacement, and symlink substitution before reading replacement bytes. Pre-C7.3 journals retain exact-content restart recovery.
- Journal schema is allowlisted and retains identifiers, path metadata, file identity, length, and digest only. Tests assert no bearer, raw audio, transcript, or local file contents are persisted.
- Cancellation remains action-scoped. Presence and device-action production sources have no Hermes wire.
- Break-wire assertions fail if managed chat reintroduces local-turn/Hermes calls, if withdrawal moves after resolution/install/spawn, or if server/presence/device registrations disappear.

## Acceptance limits

- Per instruction, no Chrome, CuaDriver, Keychain, packaged app, external provider, or live Hermes proof was run. No Hermes pin, runtime, model, dependency version, or lockfile changed.
- No aggregate public-entrypoint browser acceptance or independent clean-worktree certification was run. Therefore cohesion is `UNPROVEN`, not accepted.
- External edges: server and transcription providers were not called; deterministic in-process HTTP fixtures exercised only the existing production client request shape.
- Required skips: aggregate browser/packaged/live qualification intentionally excluded by task scope.

## Resource hygiene

- Free space: 830 GiB before verification; 826 GiB after dependency compilation; 829 GiB after ownership-scoped cleanup.
- Build-script note: macOS system-audio and dictation helper installation reported cross-filesystem rename warnings in this external-volume worktree; neither helper was executed and those capabilities were outside this slice.
- Retained source artifact: this evidence file and the committed source/tests only. Gate-owned `node_modules`, Rust `target`, and helper placeholders are removed after verification; no process, listener, database, external provider state, or extra worktree is retained.
