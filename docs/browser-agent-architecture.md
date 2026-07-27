# Browser and first-party agent architecture

## Shortest path decision

Keep Tauri. Launch a visible, Company OS-managed Chromium as a separate native
window and control it with Playwright through a narrow local broker. Do not migrate
to Electron or embed CEF unless the separate-window experience is proven to block
the product.

The initial production path is:

```text
desktop command
  -> server-side planning
  -> typed local tool call
  -> Rust policy broker
  -> private browser-host process
  -> pinned Playwright-compatible Chromium
  -> redacted observation, action evidence, and visible result
```

## Browser sessions

Use a dedicated persistent browser profile for each Company OS user or client
context. The user completes sign-in, multifactor authentication, payment entry,
and site challenges directly in the visible browser. Session credentials stay in
the local browser profile and are never exposed as model tool output. The agent
pauses and hands control to the user when a protected interaction is encountered.

## First-party application actions

Instrument Company OS with an internal, WebMCP-inspired action registry. Each
action has a name, description, input schema, output schema, preconditions, risk
class, authorization scope, idempotency behavior, durable success condition, and
optional compensation operation.

The React UI and the agent call the same application services. Agent actions do
not manipulate DOM nodes or private frontend state as an alternate application
path. Expose relevant screen context, selection, and active object identifiers as
structured state so the planner does not need to infer them from pixels.

A compatibility adapter may also register these actions through WebMCP when the
runtime supports it. The internal action contract remains authoritative so the
product is not coupled to an experimental browser API.

## Information sent for planning

The backend planner may receive action schemas, relevant structured application
state, redacted page observations, and prior action results. Passwords, cookies,
one-time codes, payment data, authorization headers, and unrelated page content
are excluded at the local broker.

## Deferred work

- In-window Chromium through CEF.
- A desktop-shell migration to Electron.
- Direct control of a user's ordinary browser profile.
- Automatic promotion of recorded demonstrations into production workflows.

Each item is deferred because the managed Chromium walking skeleton can prove the
core login, session, observation, and actuation experience without it.

## Narrow browser alpha

Backlog owner: Harness V2 Completion. Queue position: after the backlog already
recorded in the post-C7 tracker when this item was assigned. This item must not
interrupt F19 or move ahead of the frozen-feature certification and control-plane
work already in that queue.

### Current Hermes finding and dependency rule

`src-tauri/src/hermes_bridge.rs` is active in the current desktop checkout. The
Tauri composition root exports the module, registers its commands, manages its
state, starts it during app setup, and shuts it down on exit. The current Company
OS local conversation executor also calls `run_contained_hermes_turn`. It is not
safe to classify the file as inherited dead code.

That finding does not make Hermes an architectural dependency for browser use.
The browser alpha must introduce a small Rust-owned browser broker and a versioned
browser-host protocol that are usable without Hermes. If Hermes remains in the
product, a separate adapter may expose the browser action to Hermes; removing
Hermes must not require replacing the browser process, session, policy, or evidence
machinery. Reconcile the authoritative desktop and server branches before coding,
because the current checkout and intended server-planning architecture are not yet
the same thing.

The first alpha proves only the real command loop. It does not prove authenticated
sessions or general browser operation.

North star: from the real desktop chat, the user asks Company OS to open an
allowlisted fixture page and report its title and visible text; a visible Chromium
window opens, and the final answer appears in the same chat.

Acceptance fixture: a deterministic local HTTP page served by the checked-in alpha
fixture server, plus one separate live qualification against `https://example.com`.
The local page has a known title and body so intent does not depend on model grading.

The alpha exposes one compound browser action:

```text
navigate_and_read({ url })
  -> { finalUrl, title, visibleText }
```

The target production composition path is:

```text
desktop chat message
  -> server-side planner with one browser tool schema
  -> typed local-action request delivered to the desktop
  -> Rust browser broker and origin policy (not Hermes)
  -> private JSON-lines browser-host process
  -> Playwright launches visible Chromium and reads the page
  -> structured tool result returns to the server planner
  -> server-side model continuation
  -> final answer renders in desktop chat
```

For developer alpha, reuse the repository's Playwright dependency and its downloaded
Chromium. Do not yet bundle or sign Chromium. The browser host has only `start`,
`navigate_and_read`, and `close`; it writes no cookies, screenshots, downloads, or
profile data. Although the capability is narrow, its process foundation is durable:
the private JSON-lines protocol has an explicit version handshake, request IDs,
timeouts, cancellation, orderly close, malformed-output handling, and one bounded
crash restart. Browser profiles sit behind an abstraction even though the alpha
uses only an ephemeral profile.

The alpha is accepted only when the real desktop entrypoint exercises the backend
model, Rust boundary, child process, browser, tool-result continuation, and rendered
answer. Directly running the Node browser host is code proof, not acceptance.

Break-wire cases disable the model tool registration, reject the fixture origin,
disconnect the desktop local-action delivery, kill the browser host before
navigation, and return malformed browser output. Each must produce the expected
visible failure rather than a fabricated answer. A separate clean-state verifier
must reproduce the public journey and inspect the retained request, policy decision,
browser-host result, planner continuation, and rendered final answer.

After this alpha, add capabilities in this order: one semantic click on the owned
fixture, a persistent automation profile with manual login, user takeover for
protected fields, then packaging and signing. Electron, CEF, arbitrary URLs, file
transfer, network interception, screenshots, and autonomous consequential actions
remain deferred until a demonstrated requirement needs them.
