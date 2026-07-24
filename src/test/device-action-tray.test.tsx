import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DeviceActionUiStatus } from "../lib/tauri";

const tauriMocks = vi.hoisted(() => ({
  cancel: vi.fn(),
  status: vi.fn(),
  listener: undefined as ((event: { payload: DeviceActionUiStatus }) => void) | undefined,
}));

vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  companyOsDeviceActionCancel: tauriMocks.cancel,
  companyOsDeviceActionStatus: tauriMocks.status,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi
    .fn()
    .mockImplementation(
      (_event: string, listener: (event: { payload: DeviceActionUiStatus }) => void) => {
        tauriMocks.listener = listener;
        return Promise.resolve(() => {
          tauriMocks.listener = undefined;
        });
      },
    ),
}));

import { DeviceActionTray } from "../components/company-chat/DeviceActionTray";

function status(overrides: Partial<DeviceActionUiStatus> = {}): DeviceActionUiStatus {
  return {
    phase: "idle",
    actionId: null,
    message: "No desktop audio action is active.",
    cancellable: false,
    fileName: null,
    ...overrides,
  };
}

beforeEach(() => {
  tauriMocks.status.mockResolvedValue(status());
  tauriMocks.cancel.mockResolvedValue(true);
  tauriMocks.listener = undefined;
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("DeviceActionTray", () => {
  it("stays hidden while no approved desktop action is active", async () => {
    render(<DeviceActionTray />);
    await waitFor(() => expect(tauriMocks.status).toHaveBeenCalledTimes(1));
    expect(screen.queryByLabelText("Desktop audio action")).toBeNull();
  });

  it("shows safe file-selection state and cancels only through the native command", async () => {
    tauriMocks.status.mockResolvedValue(
      status({
        phase: "waiting_for_file",
        actionId: "11111111-1111-4111-8111-111111111111",
        message: "Choose one audio file for the approved transcription.",
        cancellable: true,
      }),
    );
    render(<DeviceActionTray />);

    expect(
      await screen.findByText("Choose one audio file for the approved transcription."),
    ).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(tauriMocks.cancel).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(/claim|lease|manifest|coext_/i)).toBeNull();
  });

  it("reacts to durable recovery events without exposing the selected source path", async () => {
    render(<DeviceActionTray />);
    await waitFor(() => expect(tauriMocks.listener).toBeTypeOf("function"));
    act(() => {
      tauriMocks.listener?.({
        payload: status({
          phase: "recovering",
          actionId: "11111111-1111-4111-8111-111111111111",
          message: "Recovering the selected audio file without repeating completed work.",
          fileName: "customer-call.wav",
        }),
      });
    });

    expect(await screen.findByText("customer-call.wav")).toBeInTheDocument();
    expect(screen.queryByText(/\/Users\/|\/tmp\//)).toBeNull();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
  });

  it("keeps revocation visible and removes the unsafe cancel affordance", async () => {
    tauriMocks.status.mockResolvedValue(
      status({
        phase: "authority_lost",
        actionId: "11111111-1111-4111-8111-111111111111",
        message: "This Mac lost authority. The server will recover the action safely.",
      }),
    );
    render(<DeviceActionTray />);

    expect(await screen.findByText(/lost authority/i)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
  });
});
