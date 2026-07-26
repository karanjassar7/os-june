# Post-C7 F3 desktop canonical sync source note

Status: `IN_DEVELOPMENT / WIRED_UNPROVEN`

This lineage adds the production Company Chat path for desktop convergence:

```text
Company Chat refresh
  -> typed Tauri invoke
  -> Rust-held Company OS credential and fixed server origin
  -> register desktop sync device
  -> bounded, paginated canonical event pull
  -> strict cursor, authority, event, and payload validation
  -> final cursor acknowledgement
  -> atomic local cursor and authority metadata only
  -> canonical session and message reread
  -> rendered Company Chat state
```

The same convergence path is requested on mount, window focus, visibility return,
the existing visible refresh interval, and browser online reconnect. Pull, validation,
acknowledgement, or local metadata persistence failures remain user-visible and do
not render the conversation as synced.

No message bodies, attachment bytes, lifecycle writes, or offline mutation payloads
are added to local sync storage. The existing protected submission outbox is unchanged.

The next bounded source slice adds online lifecycle controls without adding a second
authority:

```text
Company Chat rename / correct / delete control
  -> typed TypeScript Tauri binding
  -> one registered Rust lifecycle command
  -> Rust-owned device identity and fresh idempotency identity
  -> fixed /api/copilot/sessions/:id/sync/lifecycle route
  -> existing organization, owner, device, active-session, and revision authority
  -> immutable title/message revision or message tombstone event
  -> strict response identity and payload validation in Rust
  -> canonical pull, acknowledgement, session/message reread
  -> the same visible state in Company Chat
```

The webview cannot choose the server origin, bearer token, device identity, or
idempotency identity. The edit form holds the predecessor revision it actually
displayed, so a concurrent edit fails as stale rather than overwriting a newer
version. Only user-authored messages expose correction and deletion controls.
Deletion requires an explicit confirmation and uses the existing immutable
tombstone authority.

No tests, typechecks, lint, builds, runtime commands, database commands, or acceptance
checks were executed by the implementation task. Luna High owns all test design,
execution, break-wire proof, and independent certification. This checkpoint must not
be promoted from `WIRED_UNPROVEN` until that evidence is complete.

## Luna High acceptance contract

The composed campaign must use a fresh SSD-owned gate and the supported desktop and
web entrypoints. It must preserve the full failure inventory before any repair.

- **Code proof:** desktop TypeScript and Rust compile; the registered command and
  lifecycle DTOs remain in lockstep with the server contract.
- **Cohesion proof:** rename, correct, and delete each cross the real desktop UI,
  Tauri command registry, Rust HTTP client, authenticated server API, database
  lifecycle function, durable event ledger, sync pull/ack, canonical reread, and
  rendered desktop and web projections.
- **Intent proof:** exact distinctive title and message text appear on the peer;
  deleted content disappears on both clients and does not reappear after reconnect.
- **Failure proof:** a stale predecessor revision, wrong owner, disabled capability,
  unregistered device, altered response identity, failed cursor acknowledgement, and
  disconnected Tauri registration each fail visibly without displaying a successful
  synchronized state.

Evidence must retain the exact commit and tree, gate ID, commands and results,
organization/user/device/session/message/client-event/event/cursor correlations,
user-visible captures where safe, the complete defect inventory, and clean-state
reproduction instructions. Independent certification must deliberately break at
least one critical seam.

Remaining F3 gaps are offline lifecycle mutation recovery, desktop attachment
selection/upload, and restart-safe offline edits/files. Those require explicit local
retention, quota, sign-out deletion, and sensitive-file policy before browser or
desktop persistence is expanded. Full cross-device acceptance also remains
`UNPROVEN` until the Luna High campaign completes.
