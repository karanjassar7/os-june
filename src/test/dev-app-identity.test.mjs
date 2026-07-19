import { describe, expect, it } from "vitest";
import { devAppIdentityForBranch } from "../../scripts/dev-app-identity.mjs";

describe("development app identity", () => {
  it("names a Codex issue branch with its issue and harness suffix", () => {
    expect(devAppIdentityForBranch("codex/jun-278-computer-use")).toEqual({
      productName: "Company OS JUN-278 Codex",
      identifier: "ai.goodads.companyos.codex.jun278",
    });
  });

  it("normalizes the issue key while preserving its numeric identity", () => {
    expect(devAppIdentityForBranch("codex/fix-JUN-00278-permissions")).toEqual({
      productName: "Company OS JUN-00278 Codex",
      identifier: "ai.goodads.companyos.codex.jun00278",
    });
  });

  it("supports Claude issue worktrees without conflating their identity", () => {
    expect(devAppIdentityForBranch("claude/jun-278-computer-use")).toEqual({
      productName: "Company OS JUN-278 Claude",
      identifier: "ai.goodads.companyos.claude.jun278",
    });
  });

  it.each([
    "main",
    "codex/refactor-dev-launch",
    "jakub/jun-278-integration",
    "",
  ])("keeps the normal identity for %s", (branch) => {
    expect(devAppIdentityForBranch(branch)).toEqual({
      productName: "Company OS",
      identifier: "ai.goodads.companyos",
    });
  });
});
