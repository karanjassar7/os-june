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
  content: "The durable context path is now active.",
  status: "active",
  revision: 1,
  createdAt: "2026-07-20T18:00:01.000Z",
};

const managedTurn: CompanyOsManagedConversationTurn = {
  messages: [
    userMessage,
    {
      ...assistantMessage,
      content: "Working on it...",
    },
  ],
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

    expect(await screen.findByText(assistantMessage.content!)).toBeVisible();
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
    const answer = await screen.findByText(assistantMessage.content!);
    expect(answer).toBeVisible();
    expect(within(answer.closest("article")!).getByText("Donna")).toBeVisible();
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

  it("creates an exact server session for the product-level new-session request", async () => {
    const createSession = vi.fn(async () => session);
    const onHandled = vi.fn();
    render(
      <CompanyChatWorkspace
        client={client({ createSession, listSessions: vi.fn(async () => ({ data: [] })) })}
        newConversationRequestId="managed-new-1"
        onNewConversationRequestHandled={onHandled}
      />,
    );

    await waitFor(() => expect(createSession).toHaveBeenCalledWith("New conversation"));
    expect(createSession).toHaveBeenCalledTimes(1);
    expect(onHandled).toHaveBeenCalledWith("managed-new-1");
  });

  it("does not consume a product-level new-session request when server creation fails", async () => {
    const createSession = vi.fn(async () => {
      throw new Error("server unavailable");
    });
    const onHandled = vi.fn();
    render(
      <CompanyChatWorkspace
        client={client({ createSession, listSessions: vi.fn(async () => ({ data: [] })) })}
        newConversationRequestId="managed-new-failed"
        onNewConversationRequestHandled={onHandled}
      />,
    );

    await screen.findByText("server unavailable");
    expect(createSession).toHaveBeenCalledTimes(1);
    expect(onHandled).not.toHaveBeenCalled();
  });

  it("keeps ordinary managed chat alive when local Hermes and local model commands are off", async () => {
    const localTurn = vi.fn(async () => {
      throw new Error("local turn disabled");
    });
    const localModel = vi.fn(async () => {
      throw new Error("local model disabled");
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
      { executeLocalTurn: localTurn, selectLocalModel: localModel },
    );

    render(<CompanyChatWorkspace client={testClient} />);
    const composer = await screen.findByRole("textbox", { name: "Message Donna" });
    fireEvent.change(composer, { target: { value: "Use the server brain" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    await waitFor(() => expect(submitMessage).toHaveBeenCalledTimes(1));
    expect(localTurn).not.toHaveBeenCalled();
    expect(localModel).not.toHaveBeenCalled();
    expect(await screen.findByText(assistantMessage.content!)).toBeVisible();
  });
});
