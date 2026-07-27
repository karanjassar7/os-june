# Hermes dependency audit

Audit date: 2026-07-25

Checked-out branch: `karan/company-os-mac-port`

Checked-out commit: `dc244864c9812078de3a53bad60d38d10a378b4f`

## Conclusion

Hermes has not been removed from the checked-out desktop source. It is a
production-composed external runtime, not merely a leftover type name or dormant
file. Static composition shows multiple user-reachable paths into it. This audit
did not launch the app and therefore classifies the current dependency as
`wired_unproven`, not `accepted`.

A partial replacement does exist on newer local branches. The server-managed
Donna route sends a message to the canonical Company OS server Agent Work path
and no longer asks React to execute a desktop-local Hermes turn. That change is
absent from the checked-out branch. More importantly, it replaces Hermes for one
Donna submission path only; it does not remove Hermes from the desktop app.

## What is wired in the checked-out branch

### Desktop composition and lifecycle

`src-tauri/src/lib.rs`:

- exports `hermes_bridge` as an application module;
- registers the Hermes status, start, stop, session, filesystem, skill, MCP,
  toolset, messaging, cron, and connector-runtime commands in the Tauri invoke
  handler;
- manages `HermesBridge` as application state;
- calls `hermes_bridge::start_on_app_start` during Tauri setup;
- calls `hermes_bridge::shutdown` on application exit.

Startup is substantive. `start_on_app_start` reaps recorded orphan processes,
starts the managed runtime when it is available, and starts its messaging
gateway. The runtime is also started lazily by user actions if it was not
auto-started.

### Checked-out Donna execution path

The checked-out Donna path is:

```text
Sidebar -> Donna
  -> CompanyChatWorkspace.submitTurn
  -> company_os_copilot_submit_turn
  -> Company OS server prepares a desktop-local turn
  -> CompanyChatWorkspace.executeTurn
  -> company_os_copilot_execute_turn
  -> hermes_bridge::run_contained_hermes_turn
  -> local Hermes dashboard/WebSocket session
  -> completion is posted to the Company OS server
  -> server messages are rendered in Donna
```

The server owns the compiled prompt, model route, context hashes, and durable
turn state, but Hermes still executes the model turn on the desktop. The wire
contract says this explicitly:

- profile: `company-os.hermes-text-no-tools.v1`;
- runtime engine: `hermes`;
- session mode: `fresh-contained-session`;
- tool policy: `none`.

This is a contained, no-tools use of Hermes, but it is still a hard runtime
dependency for Donna in this checkout.

### Separate Agent workspace

The sidebar also exposes the inherited Agent workspace. It is a direct Hermes
client rather than a compatibility label:

```text
Sidebar -> New session / Agent
  -> AgentWorkspace
  -> startHermesBridge / ensureHermesBridgeSession
  -> HermesGatewayClient
  -> Hermes JSON-RPC methods such as session.create and prompt.submit
  -> Hermes event stream, sessions, files, tools, approvals, and artifacts
  -> Agent UI
```

`AgentWorkspace.tsx` imports and uses the Hermes gateway, control-plane event
classifier, sessions, model switching, branching, compression, steering,
artifacts, pending actions, trace buffer, filesystem, skill/toolset inventory,
and process controls. This is broad user-reachable coupling.

### Routines, note chat, settings, and notifications

Hermes is also composed outside the two main chat surfaces:

- Routines use Hermes cron jobs and open their runs as Hermes sessions.
- Connector triggers call `hermes_bridge::trigger_cron_job`.
- Note chat stores and resolves its conversation as a Hermes session.
- Agent HUD, sidebar session lists, notifications, and project filing use Hermes
  session identities.
- Settings mounts Hermes-backed installed-skills, skill lifecycle, toolsets,
  MCP catalog, MCP diagnostics, MCP server, OAuth, filtering, security, and
  external-directory surfaces.
- Memory configuration invokes Hermes runtime-policy reapplication.
- Computer-use grant changes invoke Hermes runtime config changes.
- Update/relaunch shutdown explicitly stops Hermes.

### MCP machinery

The MCP machinery in `hermes_bridge.rs` is active whenever a Hermes runtime is
started. The bridge writes and registers Company OS-owned MCP servers in the
Hermes `config.yaml`, including context, web, image, video, recorder, computer
use, Gmail, Google Calendar, and Linear adapters. It also preserves and
administers user-added MCP servers and tool filters.

This machinery is not used by the contained Donna turn because that execution
profile forces no tools. It is used by the interactive Agent workspace, routines,
settings/admin flows, and connector-triggered runtime configuration. Therefore it
cannot be removed solely because Donna moves to server-side Agent Work.

## Build, packaging, and release dependency

Hermes is not a Rust crate dependency. It is a managed Python/executable runtime
launched as a child process and communicated with through HTTP/WebSocket and CLI
surfaces.

The dependency is embedded in the build and release system:

- Tauri resource configuration includes `native/hermes` and
  `native/hermes-skills` on macOS and Windows.
- `src-tauri/build.rs` requires the resource directory to exist, validates the
  pinned runtime stamps, and creates a placeholder for development builds.
- macOS and Windows release workflows build, cache, sign, bundle, and audit the
  Hermes payload.
- bundle, audit, upgrade-check, smoke, native-import, and contained-turn scripts
  are checked in.
- `THIRD_PARTY_NOTICES.md` and bundled skill resources include Hermes material.

The local `.tauri-hermes/hermes` currently contains only a placeholder. That
means this checkout does not have a locally populated release payload; it does
not mean the application or release pipeline has stopped depending on Hermes.
The bridge can resolve/install the managed runtime when the bundle is absent.

## The partial replacement that exists elsewhere

Newer local branches, including
`karan/company-os-desktop-c73-server-brain-20260724` at `87a74b81`, contain a
different default Donna path:

```text
CompanyChatWorkspace.submitMessage
  -> company_os_copilot_submit_message
  -> POST /api/copilot/sessions/{sessionId}/messages
  -> canonical server-owned Agent Work execution
  -> server messages are rendered in Donna
```

That code explicitly says it never prepares or executes a desktop-local model
turn. It is mounted in those branches through
`company_os_copilot_submit_message` and
`company_os_copilot_resume_managed_messages`.

Status from this source audit:

| Capability | Checked-out branch | Newer server-brain branches |
|---|---|---|
| Default Donna submission | Hermes local turn | Server-managed Agent Work |
| Desktop-local Hermes compatibility commands | Mounted and used by Donna | Still mounted, no longer used by default Donna UI |
| Hermes process startup and state | Mounted | Still mounted |
| Separate Agent workspace | Hermes-backed and reachable | Still Hermes-backed and reachable |
| Routines and connector-triggered jobs | Hermes-backed | Still Hermes-backed |
| Skills and MCP administration | Hermes-backed | Still Hermes-backed |
| Note chat, HUD, sessions, artifacts | Hermes-backed | Still Hermes-backed |
| Release bundling/signing | Hermes-backed | Still Hermes-backed |

The replacement is therefore best described as **coded and mounted on newer
branches for the Donna path, but not present in this checkout and not an app-wide
Hermes removal**. This audit has not examined an accepted public-entrypoint test
bundle for those branches, so their server-managed route remains
`wired_unproven` here.

## Reachability matrix

| Seam | Registration / caller | Implementation | Status |
|---|---|---|---|
| Tauri module | `src-tauri/src/lib.rs` | `src-tauri/src/hermes_bridge.rs` | `wired_unproven` |
| Runtime state | `.manage(HermesBridge::default())` | process and proxy state in `HermesBridge` | `wired_unproven` |
| Startup | `.setup(...) -> start_on_app_start` | orphan recovery, spawn, gateway start | `wired_unproven` |
| Checked-out Donna | `CompanyChatWorkspace.executeTurn` | `run_contained_hermes_turn` | `wired_unproven` |
| Agent workspace | App `agent` view | `HermesGatewayClient` and bridge commands | `wired_unproven` |
| Routines | `RoutinesView`, connector triggers | Hermes cron/gateway | `wired_unproven` |
| Skills/MCP settings | `AppSettings` mounted sections | Hermes admin API/config | `wired_unproven` |
| Packaging | Tauri resources and release workflows | bundled managed runtime | `wired_unproven` |
| Server-managed Donna replacement | absent at checked-out HEAD | present on newer branches | `not_present_here`; `wired_unproven` there |
| App-wide Hermes replacement | no production composition found | none identified | `not_started` |

## Shortest safe removal sequence

If the intended product no longer uses Hermes, removal should be vertical and
consumer-first rather than deleting `hermes_bridge.rs` first:

1. Select and compose the authoritative server-managed Donna branch, then prove
   Donna through the supported desktop entrypoint without starting or calling
   Hermes.
2. Decide the fate of the separate Agent workspace, routines, note chat, skills,
   MCP administration, connector jobs, computer use, and Hermes session-based
   UI. Each retained outcome needs a non-Hermes production path.
3. Move reusable local policy/process functionality into product-owned Rust
   brokers with contracts that do not mention Hermes. Browser control is one such
   broker; MCP, local actions, and credential custody require separate decisions.
4. Remove frontend callers and Tauri command registrations. A break-wire build
   with `hermes_bridge` unavailable must still support every retained public
   journey.
5. Remove startup/state/shutdown wiring and the runtime resolver/installer.
6. Remove Tauri resources, bundle/sign/audit workflows, scripts, bundled skills,
   notices, tests, and data migration/cleanup only after no supported consumer
   remains.

Deleting the bridge or its MCP code before steps 1-4 would break reachable
product surfaces. Merging only the server-brain Donna change would reduce the
dependency but would not justify removing the runtime from the application
bundle.

## Proof not performed in this audit

This was a read-only source and composition audit. It did not:

- build or launch the desktop app;
- populate or execute the bundled Hermes runtime;
- send a real Donna or Agent message;
- run a release bundle inspection;
- run break-wire acceptance against either branch.

Consequently, all static reachability findings are `wired_unproven`. Independent
runtime proof is required before changing any row to `accepted` or before claiming
that a replacement branch fully removes a dependency.
