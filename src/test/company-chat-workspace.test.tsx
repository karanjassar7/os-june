import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  CompanyChatWorkspace,
  type CompanyChatClient,
} from "../components/company-chat/CompanyChatWorkspace";
import type {
  CompanyOsCopilotMessage,
  CompanyOsCopilotSession,
  CompanyOsDesktopLocalTurn,
  CompanyOsPendingLocalTurn,
} from "../lib/tauri";

const session: CompanyOsCopilotSession = {
  id: "00000000-0000-4000-8000-000000000001",
  title: "Quarterly planning",
  summary: null,
  status: "active",
  lastMessageAt: "2026-07-20T18:00:00.000Z",
  createdAt: "2026-07-20T17:00:00.000Z",
  updatedAt: "2026-07-20T18:00:00.000Z",
};

const turn: CompanyOsDesktopLocalTurn = {
  id: "00000000-0000-4000-8000-000000000010",
  sessionId: session.id,
  deviceId: "00000000-0000-4000-8000-000000000020",
  clientEventId: "00000000-0000-4000-8000-000000000030",
  completionEventId: null,
  status: "prepared",
  replayed: false,
  contractVersion: "company-os.desktop-local-turn.v1",
  executionProfile: {
    contractVersion: "company-os.desktop-local-turn.v1",
    profile: "company-os.hermes-text-no-tools.v1",
    taskKey: "brain.synthesize",
    route: {
      providerId: "local_openai_compat",
      modelId: "local/mlx-community/gemma-4-31b-it-4bit",
      reasoningEffort: null,
      maxOutputTokens: 8_000,
      routeProfileSha256: `sha256:${"a".repeat(64)}`,
    },
    context: {
      snapshotId: "00000000-0000-4000-8000-000000000040",
      packetSha256: `sha256:${"b".repeat(64)}`,
      contextPolicySha256: `sha256:${"c".repeat(64)}`,
      activeSummaryId: null,
    },
    runtime: {
      engine: "hermes",
      sessionMode: "fresh-contained-session",
      toolPolicy: "none",
      enabledToolsets: [],
    },
  },
  executionProfileSha256: `sha256:${"d".repeat(64)}`,
  contextSnapshotId: "00000000-0000-4000-8000-000000000040",
  packetSha256: `sha256:${"b".repeat(64)}`,
  compiledMessages: [{ role: "user", content: "What changed?" }],
  compiledMessagesSha256: `sha256:${"e".repeat(64)}`,
  userMessageId: "00000000-0000-4000-8000-000000000050",
  assistantMessageId: null,
  executionAttemptId: null,
  leaseExpiresAt: null,
  outputSha256: null,
  errorCode: null,
  createdAt: "2026-07-20T18:00:00.000Z",
  updatedAt: "2026-07-20T18:00:00.000Z",
  completedAt: null,
};

const userMessage: CompanyOsCopilotMessage = {
  id: turn.userMessageId,
  sessionId: session.id,
  role: "user",
  content: "What changed?",
  status: "active",
  revision: 1,
  createdAt: turn.createdAt,
};

const assistantMessage: CompanyOsCopilotMessage = {
  id: "00000000-0000-4000-8000-000000000060",
  sessionId: session.id,
  role: "assistant",
  content: "The durable context path is now active.",
  status: "active",
  revision: 1,
  createdAt: "2026-07-20T18:00:01.000Z",
};

function client(overrides: Partial<CompanyChatClient> = {}): CompanyChatClient {
  return {
    registerDevice: vi.fn(async () => ({})),
    listSessions: vi.fn(async () => ({ data: [session] })),
    createSession: vi.fn(async () => session),
    listMessages: vi.fn(async () => []),
    submitTurn: vi.fn<CompanyChatClient["submitTurn"]>(async () => turn),
    resumeSubmissions: vi.fn(async () => []),
    executeTurn: vi.fn<CompanyChatClient["executeTurn"]>(async () => ({
      ...turn,
      status: "completed",
    })),
    pendingTurns: vi.fn(async () => []),
    ...overrides,
  };
}

function pendingTurn(id: string): CompanyOsPendingLocalTurn {
  return {
    sessionId: session.id,
    turnId: id,
    clientEventId: turn.clientEventId,
    stage: "completion_pending",
    turn: { ...turn, id },
    runtimeBinding: null,
    pendingCompletion: {},
    updatedAt: turn.updatedAt,
  };
}

describe("CompanyChatWorkspace", () => {
  beforeEach(() => {
    localStorage.clear();
    HTMLElement.prototype.scrollIntoView = vi.fn();
  });

  it("replays every pending turn through the governed native command and still loads after one failure", async () => {
    const executeTurn = vi
      .fn<CompanyChatClient["executeTurn"]>()
      .mockRejectedValueOnce(new Error("First pending turn was rejected"))
      .mockResolvedValueOnce({ ...turn, status: "completed" });
    const testClient = client({
      pendingTurns: vi.fn(async () => [pendingTurn("turn-1"), pendingTurn("turn-2")]),
      executeTurn,
      listMessages: vi.fn(async () => [assistantMessage]),
    });

    render(<CompanyChatWorkspace client={testClient} />);

    expect(await screen.findByText(assistantMessage.content!)).toBeVisible();
    expect(testClient.resumeSubmissions).toHaveBeenCalledTimes(1);
    expect(executeTurn).toHaveBeenNthCalledWith(1, session.id, "turn-1");
    expect(executeTurn).toHaveBeenNthCalledWith(2, session.id, "turn-2");
    expect(screen.getByRole("alert")).toHaveTextContent("First pending turn was rejected");
  });

  it("sends through durable submit, one native execution, and a canonical server refresh", async () => {
    const submitTurn = vi.fn<CompanyChatClient["submitTurn"]>(async () => turn);
    const executeTurn = vi.fn<CompanyChatClient["executeTurn"]>(async () => ({
      ...turn,
      status: "completed",
    }));
    const listMessages = vi
      .fn()
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([userMessage])
      .mockResolvedValueOnce([userMessage, assistantMessage]);
    const testClient = client({ submitTurn, executeTurn, listMessages });

    render(<CompanyChatWorkspace client={testClient} />);
    await screen.findByRole("textbox", { name: "Message Donna" });

    fireEvent.change(screen.getByRole("textbox", { name: "Message Donna" }), {
      target: { value: "What changed?" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    await waitFor(() => expect(executeTurn).toHaveBeenCalledTimes(1));
    expect(submitTurn).toHaveBeenCalledTimes(1);
    expect(submitTurn.mock.calls[0]?.[0]).toMatchObject({
      sessionId: session.id,
      text: "What changed?",
    });
    expect(executeTurn).toHaveBeenCalledWith(session.id, turn.id);
    const answer = await screen.findByText(assistantMessage.content!);
    expect(answer).toBeVisible();
    expect(within(answer.closest("article")!).getByText("Donna")).toBeVisible();
  });

  it("restores the draft when the durable prepare step fails", async () => {
    const testClient = client({
      submitTurn: vi.fn(async () => {
        throw new Error("Server unavailable");
      }),
    });

    render(<CompanyChatWorkspace client={testClient} />);
    const composer = await screen.findByRole("textbox", { name: "Message Donna" });
    fireEvent.change(composer, { target: { value: "Do not lose this" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("Server unavailable");
    expect(composer).toHaveValue("Do not lose this");
  });

  it("does not expose model, provider, or tool controls in the user surface", async () => {
    const hiddenSystemMessage: CompanyOsCopilotMessage = {
      ...assistantMessage,
      id: "00000000-0000-4000-8000-000000000070",
      role: "system",
      content: "Internal policy must not render",
    };
    render(
      <CompanyChatWorkspace
        client={client({ listMessages: vi.fn(async () => [hiddenSystemMessage]) })}
      />,
    );
    await screen.findByRole("textbox", { name: "Message Donna" });

    expect(screen.queryByRole("button", { name: /model|provider|tool/i })).not.toBeInTheDocument();
    expect(screen.queryByText(hiddenSystemMessage.content!)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Send message" })).toBeDisabled();
  });
});
