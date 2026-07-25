import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

function source(path) {
  return readFileSync(resolve(process.cwd(), path), "utf8");
}

const workspace = source("src/components/company-chat/CompanyChatWorkspace.tsx");
const conversation = source("src-tauri/src/company_os_conversation.rs");
const hermes = source("src-tauri/src/hermes_bridge.rs");
const presence = source("src-tauri/src/company_os_presence.rs");
const deviceAction = source("src-tauri/src/company_os_device_action.rs");
const composition = source("src-tauri/src/lib.rs");

describe("C7.3 optional desktop adapter compatibility boundary", () => {
  it("keeps managed conversations on the canonical server route", () => {
    expect(workspace).toContain("companyOsCopilotSubmitMessage");
    expect(workspace).toContain("companyOsCopilotResumeManagedMessages");
    expect(workspace).not.toMatch(/companyOsCopilot(?:SubmitTurn|ExecuteTurn|PendingTurns)/);

    const start = conversation.indexOf("pub async fn company_os_copilot_submit_message");
    const end = conversation.indexOf("pub async fn company_os_copilot_prepare_turn", start);
    const managedBoundary = conversation.slice(start, end);
    expect(start).toBeGreaterThan(-1);
    expect(end).toBeGreaterThan(start);
    expect(managedBoundary).toContain('"/api/copilot/sessions/{}/messages"');
    expect(managedBoundary).not.toMatch(/hermes|local-turns|LOCAL_EXECUTION/iu);
  });

  it("withdraws Hermes before command resolution, install, or spawn", () => {
    const start = hermes.indexOf("async fn start_hermes_bridge_inner");
    const resolve = hermes.indexOf("resolve_hermes_command(app", start);
    const spawn = hermes.indexOf("spawn_embedded_hermes_runtime(&mut cmd, &runtime_permit)", start);
    const startBoundary = hermes.slice(start, resolve);
    expect(startBoundary).toContain("let runtime_permit = require_embedded_hermes()?");
    expect(resolve).toBeGreaterThan(start);
    expect(spawn).toBeGreaterThan(resolve);
    expect(hermes.slice(resolve, spawn)).toContain("&runtime_permit");

    const resolutionStart = hermes.indexOf("async fn resolve_hermes_command");
    const install = hermes.indexOf("install_managed_hermes_runtime(app", resolutionStart);
    const resolutionBoundary = hermes.slice(resolutionStart, install);
    expect(resolutionBoundary).toContain("runtime_permit: &EmbeddedHermesRuntimePermit");
    expect(hermes.slice(install, install + 100)).toContain("runtime_permit");

    const spawnWrapper = hermes.indexOf("fn spawn_embedded_hermes_runtime");
    const osHelper = hermes.indexOf("fn spawn_os_helper", spawnWrapper);
    const spawnBoundary = hermes.slice(spawnWrapper, osHelper);
    expect(spawnBoundary).toContain("_runtime_permit: &EmbeddedHermesRuntimePermit");
    expect(spawnBoundary).toContain("command.spawn()");
  });

  it("keeps server registration, presence, and approved device actions off the Hermes wire", () => {
    for (const command of [
      "company_os_copilot_submit_message",
      "company_os_copilot_resume_managed_messages",
      "company_os_device_action_status",
      "company_os_device_action_cancel",
    ]) {
      expect(composition).toContain(command);
    }
    expect(composition).toContain("company_os_presence::setup(app)");
    expect(presence.split("#[cfg(test)]")[0]).not.toContain("hermes_bridge::");
    expect(deviceAction.split("#[cfg(test)]")[0]).not.toContain("hermes_bridge::");
  });
});
