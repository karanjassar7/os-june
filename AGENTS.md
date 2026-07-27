# Company OS desktop agent instructions

## Product and architecture

This repository is the Company OS desktop application. The desktop shell is
Tauri 2, the frontend is React and TypeScript under `src/`, and native code is
Rust under `src-tauri/`. Treat the current code and current Company OS documents
as the source of truth.

The repository was bootstrapped from an earlier product shell. Historical
product decisions, roadmaps, and feature specifications from that shell are not
architectural constraints. Some inherited internal source identifiers may remain;
do not infer current product intent from them and do not rename them incidentally.

## Default decision rule

Always present and implement the shortest production-wired path to the requested
outcome first. Propose additional infrastructure only when a concrete security,
reliability, platform, or migration constraint justifies it. State that reason and
the extra backlog explicitly.

## Working boundaries

- Preserve Tauri, React, and Rust unless the requested outcome is proven to
  require a shell change.
- Keep authorization, credential custody, and consequential-action policy in a
  local native enforcement boundary rather than model prompts.
- Prefer semantic application actions over DOM selectors for first-party UI.
- Use the supported public desktop entrypoint for acceptance evidence.
- Do not treat mocks, isolated modules, or smoke tests as release proof.
- Use `pnpm` for JavaScript dependencies and the existing Cargo workspaces for
  Rust.

## Current documents

- `docs/desktop-architecture.md`
- `docs/browser-agent-architecture.md`
- `spec/index.md` for still-applicable UI and package rules
