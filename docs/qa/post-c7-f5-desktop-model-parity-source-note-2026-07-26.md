# Post-C7 F5 desktop model parity source note

Date: 2026-07-26

Status: `WIRED_UNPROVEN`

## Authority and bounded outcome

This successor starts from immutable F3 desktop commit
`2dfc0617b44c13c7a699760cee56833599f68b4c`. It preserves F3 conversation
sync, rename, correction, deletion, typed interaction, and protected recovery
semantics while adding the MI-026 desktop half of the frozen Company OS
conversation model-selection contract.

The desktop reads the same session-bound model choices and immutable selection
history as web, submits one exact optimistic choice for the next ordinary
message, and shows the resulting model lineage beside that exact user message.
It does not own a policy store or accept arbitrary model, provider, route, or
runtime identity.

## Production composition map

1. The signed-in desktop opens an owned Company OS Copilot session.
2. Rust reads the mounted no-store `model-choices` and `model-selections`
   projections through the existing fixed-origin bearer path.
3. Strict Rust contracts reject a wrong session, unknown fields, malformed
   policy lineage, duplicate history, an unqualified model key, or
   choice/catalog disagreement.
4. The React surface displays only the server-returned choices, explanation,
   and speed/privacy/cost impact.
5. Send captures `Automatic` or one specific qualified model with the exact
   policy lock and stores it inside the OS-protected recovery payload before
   the first request byte leaves the process.
6. The existing public
   `POST /api/copilot/sessions/:id/messages` path admits the message and the
   server freezes the effective selection. A parked clarification or approval
   continues its existing run without a new selection.
7. Refresh joins immutable selection history to the exact canonical user
   message and renders `organization default` or `chosen for this message`.

## Wiring and proof definitions

| Requirement | Production seam | Unexecuted proof definition |
| --- | --- | --- |
| Same server choices as web | fixed Tauri GET commands and strict v1 contracts | Rust contract definitions and workspace component definitions |
| One-message optimistic selection | typed Tauri input and protected v3 recovery payload | exact request/retry definitions |
| No active-run mutation | interactions reject `modelSelection` | Rust and workspace interaction definitions |
| Policy drift | policy identity comparison resets the picker to Automatic | workspace authority-refresh definition |
| Durable lineage | selection history joined by exact user message id | workspace refreshed-badge definition |
| Fail-closed authority | either projection failure disables ordinary admission | workspace unavailable-state definition |

## Four proof classes

- Code: strict contracts, exact qualified keys, positive safe policy versions,
  session binding, protected retry identity, and immutable history uniqueness.
- Cohesion: definitions cross the Tauri command registry, authenticated Company
  OS transport, public Copilot routes, desktop workspace, and public message
  admission.
- Intent: a specific choice affects one next message, resets to Automatic after
  admission, does not alter the organization default, and cannot alter a parked
  run.
- Failure: wrong-session projections, choice/catalog disagreement, duplicate or
  orphaned lineage, unavailable history, missing policy authority, stale lock,
  and interaction model mutation fail closed.

## Evidence contract

No test, typecheck, lint, build, database, runtime, browser, or port command was
run in this source task. The proof files are definitions only.

A later separate Luna High campaign must use `company-os-gate-env` against the
exact semantically composed candidate. It must exercise a real signed-in
desktop public path, mounted APIs, migrations 229 and 230, worker/router,
approved deterministic provider edge, durable result, refresh, web parity, and
break-wire failures. Evidence must preserve session, user-message, run, policy,
selection, provider/model, request, recovery, and rendered-lineage identities.

Until that campaign and independent clean-state verification pass, this slice
remains `WIRED_UNPROVEN`.

## Scope exclusions

No Email, Gmail, Slack, Funnel, CRM, migration, manifest, lockfile, shared web
or worker composition, root package, database, runtime, browser, or port state
is changed.
