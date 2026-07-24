import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

const workspaceSource = readFileSync(
  resolve(process.cwd(), "src/components/company-chat/CompanyChatWorkspace.tsx"),
  "utf8",
);
const nativeConversationSource = readFileSync(
  resolve(process.cwd(), "src-tauri/src/company_os_conversation.rs"),
  "utf8",
);

describe("managed Company Chat boundary", () => {
  it("has no desktop-local turn, Hermes, or local-model authority", () => {
    expect(workspaceSource).toContain("companyOsCopilotSubmitMessage");
    expect(workspaceSource).toContain("companyOsCopilotResumeManagedMessages");
    expect(workspaceSource).not.toMatch(/companyOsCopilot(?:SubmitTurn|ExecuteTurn|PendingTurns)/);
    expect(workspaceSource).not.toMatch(/Hermes|localModel|selectModel|providerId/);
  });

  it("admits the native managed command only through the canonical server messages route", () => {
    const managedCommandStart = nativeConversationSource.indexOf(
      "pub async fn company_os_copilot_submit_message",
    );
    const legacyCommandStart = nativeConversationSource.indexOf(
      "pub async fn company_os_copilot_prepare_turn",
      managedCommandStart,
    );
    const managedCommandSource = nativeConversationSource.slice(
      managedCommandStart,
      legacyCommandStart,
    );

    expect(managedCommandStart).toBeGreaterThan(-1);
    expect(legacyCommandStart).toBeGreaterThan(managedCommandStart);
    expect(managedCommandSource).toContain('"/api/copilot/sessions/{}/messages"');
    expect(managedCommandSource).not.toMatch(
      /LOCAL_TURN|LOCAL_EXECUTION|hermes_|execute_staged_local|submit_staged_local/iu,
    );
  });
});
