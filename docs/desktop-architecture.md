# Desktop architecture

## Current composition

Company OS desktop uses:

- Tauri 2 as the desktop shell and window lifecycle.
- React and TypeScript for the application UI.
- Rust for native integrations, local enforcement, process management, and the
  Tauri command surface.
- A separately deployed service for model inference and other server-owned work.

The inherited Hermes runtime is still production-composed in the current desktop
checkout. See [Hermes dependency audit](hermes-dependency-audit.md) for the exact
current paths and the partial server-managed Donna replacement found on newer
branches.

The supported application path is:

```text
user action or command
  -> React application
  -> Tauri command or local agent bridge
  -> Rust policy and capability boundary
  -> local implementation or governed external adapter
  -> durable result and rendered UI state
```

## Decision rule

Preserve this composition and add the smallest vertical capability that reaches a
real user-visible result. A new browser engine, desktop shell, daemon, queue, or
protocol must solve a demonstrated limitation rather than a hypothetical future
need.

## Native trust boundary

The Rust layer owns grants, credential custody, process lifecycle, target
validation, approvals, revocation, audit evidence, and emergency stop behavior.
The model may propose typed operations, but it is not the enforcement point.
