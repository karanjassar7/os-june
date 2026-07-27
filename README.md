# Company OS desktop

Company OS desktop is a Tauri 2 application with a React and TypeScript
frontend and a Rust native shell.

## Structure

```text
src/          React application and desktop UI
src-tauri/    Rust application shell, native capabilities, and policy brokers
scripts/      Development, packaging, and verification tooling
spec/         Current enforceable UI and package rules
docs/         Current Company OS architecture decisions
```

## Development

```bash
pnpm install
pnpm tauri:dev
```

Useful checks:

```bash
pnpm check
pnpm typecheck
pnpm test
pnpm test:rust
```

See [desktop architecture](docs/desktop-architecture.md) and
[browser and agent architecture](docs/browser-agent-architecture.md). The current
runtime coupling and partial replacement are recorded in the
[Hermes dependency audit](docs/hermes-dependency-audit.md).
