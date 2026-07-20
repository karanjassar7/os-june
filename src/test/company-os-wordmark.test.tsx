import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { CompanyOsWordmark } from "../components/brand/CompanyOsWordmark";

describe("CompanyOsWordmark", () => {
  it("renders the visible product name as inspectable text", () => {
    const { container } = render(<CompanyOsWordmark />);

    expect(screen.getByRole("img", { name: "Company OS" })).toBeVisible();
    expect(container.querySelector("text")).toHaveTextContent("Company OS");
    // BRANDING_TEST_FIXTURE: negative assertion must contain the forbidden legacy name.
    expect(container.textContent).not.toMatch(/June/i);
  });
});
