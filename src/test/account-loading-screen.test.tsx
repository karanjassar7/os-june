import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { AccountLoadingScreen } from "../components/account/AccountLoadingScreen";

describe("AccountLoadingScreen", () => {
  it("renders an explicit branded startup state instead of a blank window", () => {
    render(<AccountLoadingScreen />);

    expect(screen.getByRole("status", { name: "Starting Company OS" })).toBeInTheDocument();
    expect(screen.getByText("Starting Company OS…")).toBeVisible();
    // BRANDING_TEST_FIXTURE: negative assertion must contain the forbidden legacy name.
    expect(screen.queryByText(/June/i)).not.toBeInTheDocument();
  });
});
