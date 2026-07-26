# Post-C7 F3 desktop canonical sync source note

Status: `IN_DEVELOPMENT / WIRED_UNPROVEN`

This checkpoint adds the production Company Chat path for desktop convergence:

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

No tests, typechecks, lint, builds, runtime commands, database commands, or acceptance
checks were executed by the implementation task. Luna High owns all test design,
execution, break-wire proof, and independent certification. This checkpoint must not
be promoted from `WIRED_UNPROVEN` until that evidence is complete.

Remaining F3 gaps include offline lifecycle mutations and attachments, broader desktop
edit controls, and full cross-device acceptance through the live web/server/desktop UI.
