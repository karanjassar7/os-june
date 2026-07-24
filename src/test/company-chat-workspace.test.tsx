import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  CompanyChatWorkspace,
  type CompanyChatClient,
} from "../components/company-chat/CompanyChatWorkspace";
import type {
  CompanyOsCopilotMessage,
  CompanyOsCopilotSession,
  CompanyOsManagedConversationTurn,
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

const ASSISTANT_TEXT = "The durable context path is now active.";

const userMessage: CompanyOsCopilotMessage = {
  id: "00000000-0000-4000-8000-000000000050",
  sessionId: session.id,
  role: "user",
  content: "What changed?",
  status: "active",
  revision: 1,
  createdAt: "2026-07-20T18:00:00.000Z",
};

const assistantMessage: CompanyOsCopilotMessage = {
  id: "00000000-0000-4000-8000-000000000060",
  sessionId: session.id,
  role: "assistant",
  content: ASSISTANT_TEXT,
  status: "active",
  revision: 1,
  createdAt: "2026-07-20T18:00:01.000Z",
};

const managedTurn: CompanyOsManagedConversationTurn = {
  messages: [userMessage, { ...assistantMessage, content: "Working on it..." }],
  requestId: "00000000-0000-4000-8000-000000000030",
  runId: "00000000-0000-4000-8000-000000000010",
  contextSnapshotId: "00000000-0000-4000-8000-000000000040",
  pending: true,
};

function client(overrides: Partial<CompanyChatClient> = {}): CompanyChatClient {
  return {
    registerDevice: vi.fn(async () => ({})),
    listSessions: vi.fn(async () => ({ data: [session] })),
    createSession: vi.fn(async () => session),
    listMessages: vi.fn(async () => []),
    submitMessage: vi.fn<CompanyChatClient["submitMessage"]>(async () => managedTurn),
    resumeManagedMessages: vi.fn(async () => []),
    ...overrides,
  };
}

describe("CompanyChatWorkspace", () => {
  beforeEach(() => {
    localStorage.clear();
    HTMLElement.prototype.scrollIntoView = vi.fn();
  });

  it("replays durable managed submissions through the server path before loading", async () => {
    const resumeManagedMessages = vi.fn(async () => [managedTurn]);
    const testClient = client({
      resumeManagedMessages,
      listMessages: vi.fn(async () => [assistantMessage]),
    });

    render(<CompanyChatWorkspace client={testClient} />);

    expect(await screen.findByText(ASSISTANT_TEXT)).toBeVisible();
    expect(resumeManagedMessages).toHaveBeenCalledTimes(1);
  });

  it("sends through durable managed admission and a canonical server refresh", async () => {
    const submitMessage = vi.fn<CompanyChatClient["submitMessage"]>(async () => managedTurn);
    const listMessages = vi
      .fn()
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([userMessage])
      .mockResolvedValueOnce([userMessage, assistantMessage]);
    const testClient = client({ submitMessage, listMessages });

    render(<CompanyChatWorkspace client={testClient} />);
    await screen.findByRole("textbox", { name: "Message Donna" });

    fireEvent.change(screen.getByRole("textbox", { name: "Message Donna" }), {
      target: { value: "What changed?" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    await waitFor(() => expect(submitMessage).toHaveBeenCalledTimes(1));
    expect(submitMessage.mock.calls[0]?.[0]).toMatchObject({
      sessionId: session.id,
      text: "What changed?",
    });
    const answer = await screen.findByText(ASSISTANT_TEXT);
    expect(answer).toBeVisible();
    const answerArticle = answer.closest("article");
    expect(answerArticle).not.toBeNull();
    expect(within(answerArticle as HTMLElement).getByText("Donna")).toBeVisible();
  });

  it("restores the draft when the durable prepare step fails", async () => {
    const testClient = client({
      submitMessage: vi.fn(async () => {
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
    const hiddenPolicy = "Internal policy must not render";
    const hiddenSystemMessage: CompanyOsCopilotMessage = {
      ...assistantMessage,
      id: "00000000-0000-4000-8000-000000000070",
      role: "system",
      content: hiddenPolicy,
    };
    render(
      <CompanyChatWorkspace
        client={client({ listMessages: vi.fn(async () => [hiddenSystemMessage]) })}
      />,
    );
    await screen.findByRole("textbox", { name: "Message Donna" });

    expect(screen.queryByRole("button", { name: /model|provider|tool/i })).not.toBeInTheDocument();
    expect(screen.queryByText(hiddenPolicy)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Send message" })).toBeDisabled();
  });

  it("keeps managed chat independent of unavailable local runtime capabilities", async () => {
    const executeLocalTurn = vi.fn(async () => {
      throw new Error("embedded Hermes unavailable");
    });
    const submitMessage = vi.fn<CompanyChatClient["submitMessage"]>(async () => managedTurn);
    const testClient = Object.assign(
      client({
        submitMessage,
        listMessages: vi
          .fn()
          .mockResolvedValueOnce([])
          .mockResolvedValueOnce([userMessage])
          .mockResolvedValueOnce([userMessage, assistantMessage]),
      }),
      { executeLocalTurn },
    );

    render(<CompanyChatWorkspace client={testClient} />);
    const composer = await screen.findByRole("textbox", { name: "Message Donna" });
    fireEvent.change(composer, { target: { value: "Use the server brain" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    await waitFor(() => expect(submitMessage).toHaveBeenCalledTimes(1));
    expect(executeLocalTurn).not.toHaveBeenCalled();
    expect(await screen.findByText(ASSISTANT_TEXT)).toBeVisible();
  });
});
