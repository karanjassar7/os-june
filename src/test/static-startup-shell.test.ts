import { describe, expect, it } from "vitest";
import html from "../../index.html?raw";

describe("static startup shell", () => {
  it("shows Company OS before the JavaScript renderer mounts", () => {
    const startupShell = html.match(
      /<div\s+id="company-os-startup-shell"[\s\S]*?<\/div>/,
    )?.[0];

    expect(startupShell).toContain('aria-label="Starting Company OS"');
    expect(startupShell).toContain("Starting Company OS…");
    // BRANDING_TEST_FIXTURE: negative assertion must contain the forbidden legacy name.
    expect(startupShell).not.toMatch(/June/i);
  });
});
