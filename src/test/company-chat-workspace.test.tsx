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
  turn: null,
  parentMessageId: null,
  status: "active",
  revision: 1,
  createdAt: "2026-07-20T18:00:00.000Z",
};

const assistantMessage: CompanyOsCopilotMessage = {
  id: "00000000-0000-4000-8000-000000000060",
  sessionId: session.id,
  role: "assistant",
  content: ASSISTANT_TEXT,
  turn: { kind: "message", text: ASSISTANT_TEXT },
  parentMessageId: userMessage.id,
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

  it("attempts managed recovery through the server path before loading", async () => {
    const resumeManagedMessages = vi.fn(async () => [managedTurn]);
    const testClient = client({
      resumeManagedMessages,
      listMessages: vi.fn(async () => [assistantMessage]),
    });

    render(<CompanyChatWorkspace client={testClient} />);

    expect(await screen.findByText(ASSISTANT_TEXT)).toBeVisible();
    expect(resumeManagedMessages).toHaveBeenCalledTimes(1);
  });

  it("surfaces recovery review while still loading the canonical conversation", async () => {
    const testClient = client({
      resumeManagedMessages: vi.fn(async () => {
        throw new Error(
          "A previous conversation request cannot be retried safely. Review the conversation and send it again if needed.",
        );
      }),
      listMessages: vi.fn(async () => [assistantMessage]),
    });

    render(<CompanyChatWorkspace client={testClient} />);

    expect(await screen.findByText(ASSISTANT_TEXT)).toBeVisible();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "A previous conversation request cannot be retried safely",
    );
  });

  it("sends through managed admission and a canonical server refresh", async () => {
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

  it("renders a typed approval and resumes its parked run with the exact question identity", async () => {
    const question: CompanyOsCopilotMessage = {
      ...assistantMessage,
      id: "00000000-0000-4000-8000-000000000071",
      content: "Create one account note for Acme.",
      turn: {
        kind: "question",
        text: "Create the account note?",
        options: ["Approve once", "Deny"],
        proposedActionId: "action-note-1",
        data: { lifecycle: "donna_approval" },
      },
    };
    const response: CompanyOsCopilotMessage = {
      ...userMessage,
      id: "00000000-0000-4000-8000-000000000072",
      content: "Approve once",
      parentMessageId: question.id,
    };
    const interactionTurn: CompanyOsManagedConversationTurn = {
      ...managedTurn,
      messages: [response],
    };
    const submitMessage = vi.fn<CompanyChatClient["submitMessage"]>(async () => interactionTurn);
    const listMessages = vi
      .fn()
      .mockResolvedValueOnce([question])
      .mockResolvedValueOnce([question, response])
      .mockResolvedValue([question, response]);

    render(<CompanyChatWorkspace client={client({ listMessages, submitMessage })} />);

    expect(await screen.findByText("Create the account note?")).toBeVisible();
    expect(screen.getByText("Create one account note for Acme.")).toBeVisible();
    fireEvent.click(await screen.findByRole("button", { name: "Approve once" }));
    await waitFor(() => expect(submitMessage).toHaveBeenCalledTimes(1));
    expect(submitMessage).toHaveBeenCalledWith({
      sessionId: session.id,
      text: "Approve once",
      answer: "Approve once",
      questionMessageId: question.id,
      clientCreatedAt: expect.any(String),
    });
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "Approve once" })).not.toBeInTheDocument(),
    );
  });

  it("uses typed interaction fields for a free-text clarification response", async () => {
    const question: CompanyOsCopilotMessage = {
      ...assistantMessage,
      id: "00000000-0000-4000-8000-000000000073",
      content: "Which customer should I check?",
      turn: {
        kind: "question",
        text: "Which customer should I check?",
        options: [],
        data: { lifecycle: "donna_clarification" },
      },
    };
    const submitMessage = vi.fn<CompanyChatClient["submitMessage"]>(async () => managedTurn);
    render(
      <CompanyChatWorkspace
        client={client({ listMessages: vi.fn(async () => [question]), submitMessage })}
      />,
    );

    const composer = await screen.findByPlaceholderText("Answer Donna");
    fireEvent.change(composer, { target: { value: "Acme" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    await waitFor(() => expect(submitMessage).toHaveBeenCalledTimes(1));
    expect(submitMessage.mock.calls[0]?.[0]).toMatchObject({
      sessionId: session.id,
      text: "Acme",
      answer: "Acme",
      questionMessageId: question.id,
    });
  });

  it("does not treat generic question or method projections as Donna interactions", async () => {
    const genericQuestion: CompanyOsCopilotMessage = {
      ...assistantMessage,
      id: "00000000-0000-4000-8000-000000000074",
      content: "A generic projected question",
      turn: { kind: "question", text: "A generic projected question", options: ["Continue"] },
    };
    const method: CompanyOsCopilotMessage = {
      ...assistantMessage,
      id: "00000000-0000-4000-8000-000000000075",
      content: "A method projection",
      turn: { kind: "method", text: "A method projection", options: ["Run"] },
    };
    const submitMessage = vi.fn<CompanyChatClient["submitMessage"]>(async () => managedTurn);
    render(
      <CompanyChatWorkspace
        client={client({
          listMessages: vi.fn(async () => [genericQuestion, method]),
          submitMessage,
        })}
      />,
    );

    const composer = await screen.findByRole("textbox", { name: "Message Donna" });
    expect(screen.queryByRole("button", { name: "Continue" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Run" })).not.toBeInTheDocument();
    fireEvent.change(composer, { target: { value: "A fresh message" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    await waitFor(() => expect(submitMessage).toHaveBeenCalledTimes(1));
    expect(submitMessage).toHaveBeenCalledWith({
      sessionId: session.id,
      text: "A fresh message",
      clientCreatedAt: expect.any(String),
    });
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

  it("submits ordinary messages without a local Hermes, model, or provider path", async () => {
    const submitMessage = vi.fn<CompanyChatClient["submitMessage"]>(async () => managedTurn);
    const testClient = client({
      submitMessage,
      listMessages: vi
        .fn()
        .mockResolvedValueOnce([])
        .mockResolvedValueOnce([userMessage])
        .mockResolvedValueOnce([userMessage, assistantMessage]),
    });

    render(<CompanyChatWorkspace client={testClient} />);
    const composer = await screen.findByRole("textbox", { name: "Message Donna" });
    fireEvent.change(composer, { target: { value: "Use the server brain" } });
    fireEvent.click(screen.getByRole("button", { name: "Send message" }));

    await waitFor(() => expect(submitMessage).toHaveBeenCalledTimes(1));
    expect(Object.keys(submitMessage.mock.calls[0]?.[0] || {}).sort()).toEqual([
      "clientCreatedAt",
      "sessionId",
      "text",
    ]);
    expect(await screen.findByText(ASSISTANT_TEXT)).toBeVisible();
  });
});
