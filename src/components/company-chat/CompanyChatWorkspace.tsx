import { IconArrowUp } from "central-icons/IconArrowUp";
import { IconBubble3 } from "central-icons/IconBubble3";
import { IconPencil } from "central-icons/IconPencil";
import { IconPlusMedium } from "central-icons/IconPlusMedium";
import { IconTrashCan } from "central-icons/IconTrashCan";
import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";
import { messageFromError } from "../../lib/errors";
import {
  companyOsCopilotApplyLifecycle,
  companyOsCopilotCreateSession,
  companyOsCopilotConverge,
  companyOsCopilotListMessages,
  companyOsCopilotListSessions,
  companyOsCopilotRegisterDevice,
  companyOsCopilotResumeManagedMessages,
  companyOsCopilotSubmitMessage,
  type CompanyOsCopilotMessage,
  type CompanyOsCopilotSession,
} from "../../lib/tauri";
import "./company-chat.css";

const SELECTED_SESSION_KEY = "company-os:selected-company-chat-session";
const REFRESH_INTERVAL_MS = 5_000;
const MAX_MESSAGE_TEXT_UNITS = 8_000;

export type CompanyChatClient = {
  registerDevice: () => Promise<unknown>;
  /** Optional only for injected legacy test clients. Production always supplies
   * the Rust-owned pull-and-ack convergence command. */
  converge?: typeof companyOsCopilotConverge;
  listSessions: () => Promise<{ data: CompanyOsCopilotSession[] }>;
  createSession: (title?: string) => Promise<CompanyOsCopilotSession>;
  listMessages: (sessionId: string) => Promise<CompanyOsCopilotMessage[]>;
  /** Optional only for injected legacy test clients. Production always supplies
   * the revision-fenced lifecycle mutation command. */
  applyLifecycle?: typeof companyOsCopilotApplyLifecycle;
  submitMessage: typeof companyOsCopilotSubmitMessage;
  resumeManagedMessages: () => ReturnType<typeof companyOsCopilotResumeManagedMessages>;
};

const defaultClient: CompanyChatClient = {
  registerDevice: companyOsCopilotRegisterDevice,
  converge: companyOsCopilotConverge,
  listSessions: () => companyOsCopilotListSessions(100),
  createSession: companyOsCopilotCreateSession,
  listMessages: companyOsCopilotListMessages,
  applyLifecycle: companyOsCopilotApplyLifecycle,
  submitMessage: companyOsCopilotSubmitMessage,
  resumeManagedMessages: companyOsCopilotResumeManagedMessages,
};

type CompanyChatWorkspaceProps = {
  client?: CompanyChatClient;
};

type TitleEdit = {
  draft: string;
  expectedRevision: number;
};

type MessageEdit = {
  messageId: string;
  draft: string;
  expectedRevision: number;
};

function titleForSession(session: CompanyOsCopilotSession) {
  return session.title?.trim() || session.summary?.trim() || "New conversation";
}

function titleForMessage(text: string) {
  const singleLine = text.replace(/\s+/g, " ").trim();
  return singleLine.length > 64 ? `${singleLine.slice(0, 61)}...` : singleLine;
}

function sessionTime(session: CompanyOsCopilotSession) {
  const value = session.lastMessageAt || session.updatedAt || session.createdAt;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "";
  return new Intl.DateTimeFormat(undefined, {
    hour: "numeric",
    minute: "2-digit",
  }).format(date);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isDonnaInteraction(message: CompanyOsCopilotMessage) {
  if (message.role !== "assistant" || message.turn?.kind !== "question") return false;
  const lifecycle = isRecord(message.turn.data) ? message.turn.data.lifecycle : undefined;
  return lifecycle === "donna_clarification" || lifecycle === "donna_approval";
}

function unresolvedInteraction(messages: CompanyOsCopilotMessage[]) {
  const interactionIds = new Set(messages.filter(isDonnaInteraction).map((message) => message.id));
  const resolvedQuestions = new Set(
    messages
      .filter(
        (message) =>
          message.role === "user" &&
          message.parentMessageId &&
          interactionIds.has(message.parentMessageId),
      )
      .map((message) => message.parentMessageId as string),
  );
  return [...messages]
    .reverse()
    .find((message) => isDonnaInteraction(message) && !resolvedQuestions.has(message.id));
}

export function CompanyChatWorkspace({ client = defaultClient }: CompanyChatWorkspaceProps) {
  const [sessions, setSessions] = useState<CompanyOsCopilotSession[]>([]);
  const [activeSessionId, setActiveSessionId] = useState<string>();
  const [messages, setMessages] = useState<CompanyOsCopilotMessage[]>([]);
  const [draft, setDraft] = useState("");
  const [initializing, setInitializing] = useState(true);
  const [creating, setCreating] = useState(false);
  const [sending, setSending] = useState(false);
  const [lifecycleBusy, setLifecycleBusy] = useState(false);
  const [titleEdit, setTitleEdit] = useState<TitleEdit>();
  const [messageEdit, setMessageEdit] = useState<MessageEdit>();
  const [error, setError] = useState<string>();
  const activeSessionRef = useRef(activeSessionId);
  const messageRequestRef = useRef(0);
  const refreshPromiseRef = useRef<Promise<string | undefined>>();
  const transcriptEndRef = useRef<HTMLDivElement>(null);
  const lifecycleEditing = titleEdit !== undefined || messageEdit !== undefined;
  activeSessionRef.current = activeSessionId;

  const loadMessages = useCallback(
    async (sessionId: string) => {
      const request = ++messageRequestRef.current;
      const next = await client.listMessages(sessionId);
      if (request === messageRequestRef.current && activeSessionRef.current === sessionId) {
        setMessages(
          next.filter(
            (message) =>
              message.status !== "deleted" &&
              (message.role === "user" || message.role === "assistant"),
          ),
        );
      }
    },
    [client],
  );

  const loadSessions = useCallback(async () => {
    const response = await client.listSessions();
    setSessions(response.data);
    const current = activeSessionRef.current;
    const retained = current && response.data.some((session) => session.id === current);
    if (retained) return current;
    const remembered = localStorage.getItem(SELECTED_SESSION_KEY) || undefined;
    const selected =
      response.data.find((session) => session.id === remembered)?.id || response.data[0]?.id;
    setActiveSessionId(selected);
    activeSessionRef.current = selected;
    if (selected) localStorage.setItem(SELECTED_SESSION_KEY, selected);
    return selected;
  }, [client]);

  const refresh = useCallback(async () => {
    if (refreshPromiseRef.current) return refreshPromiseRef.current;
    const request = (async () => {
      let syncError: string | undefined;
      if (client.converge) {
        await client.converge();
      } else {
        await client.registerDevice();
        syncError = "Conversation sync verification is unavailable.";
      }
      const selected = await loadSessions();
      if (selected) await loadMessages(selected);
      return syncError;
    })();
    refreshPromiseRef.current = request;
    try {
      return await request;
    } finally {
      if (refreshPromiseRef.current === request) refreshPromiseRef.current = undefined;
    }
  }, [client, loadMessages, loadSessions]);

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        let recoveryError: string | undefined;
        try {
          await client.resumeManagedMessages();
        } catch (cause) {
          recoveryError = messageFromError(cause);
        }
        if (!cancelled) {
          const syncError = await refresh();
          setError(recoveryError || syncError);
        }
      } catch (cause) {
        if (!cancelled) setError(messageFromError(cause));
      } finally {
        if (!cancelled) setInitializing(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, refresh]);

  useEffect(() => {
    const refreshVisibleConversation = () => {
      if (document.visibilityState === "hidden" || sending || lifecycleBusy) return;
      void refresh()
        .then((syncError) => setError(syncError))
        .catch((cause) => setError(messageFromError(cause)));
    };
    const timer = window.setInterval(refreshVisibleConversation, REFRESH_INTERVAL_MS);
    window.addEventListener("focus", refreshVisibleConversation);
    window.addEventListener("online", refreshVisibleConversation);
    document.addEventListener("visibilitychange", refreshVisibleConversation);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", refreshVisibleConversation);
      window.removeEventListener("online", refreshVisibleConversation);
      document.removeEventListener("visibilitychange", refreshVisibleConversation);
    };
  }, [lifecycleBusy, refresh, sending]);

  // biome-ignore lint/correctness/useExhaustiveDependencies: message/status changes trigger scrolling.
  useEffect(() => {
    transcriptEndRef.current?.scrollIntoView({ block: "end" });
  }, [messages, sending]);

  const selectSession = useCallback(
    async (sessionId: string) => {
      setActiveSessionId(sessionId);
      activeSessionRef.current = sessionId;
      localStorage.setItem(SELECTED_SESSION_KEY, sessionId);
      setMessages([]);
      setTitleEdit(undefined);
      setMessageEdit(undefined);
      setError(undefined);
      try {
        await loadMessages(sessionId);
      } catch (cause) {
        setError(messageFromError(cause));
      }
    },
    [loadMessages],
  );

  const createConversation = useCallback(async () => {
    if (creating || sending || lifecycleBusy || lifecycleEditing) return undefined;
    setCreating(true);
    setError(undefined);
    try {
      const session = await client.createSession("New conversation");
      setSessions((current) => [session, ...current.filter((item) => item.id !== session.id)]);
      setActiveSessionId(session.id);
      activeSessionRef.current = session.id;
      localStorage.setItem(SELECTED_SESSION_KEY, session.id);
      setMessages([]);
      return session.id;
    } catch (cause) {
      setError(messageFromError(cause));
      return undefined;
    } finally {
      setCreating(false);
    }
  }, [client, creating, lifecycleBusy, lifecycleEditing, sending]);

  const pendingInteraction = useMemo(() => unresolvedInteraction(messages), [messages]);
  const activeSession = sessions.find((session) => session.id === activeSessionId);

  const sendMessage = useCallback(
    async (interactionAnswer?: string) => {
      const text = (interactionAnswer ?? draft).trim();
      if (
        !text ||
        sending ||
        lifecycleBusy ||
        lifecycleEditing ||
        text.length > MAX_MESSAGE_TEXT_UNITS
      ) return;
      setSending(true);
      setError(undefined);
      try {
        let sessionId = activeSessionRef.current;
        if (!sessionId) {
          const session = await client.createSession(titleForMessage(text));
          sessionId = session.id;
          setSessions((current) => [session, ...current]);
          setActiveSessionId(sessionId);
          activeSessionRef.current = sessionId;
          localStorage.setItem(SELECTED_SESSION_KEY, sessionId);
        }
        setDraft("");
        await client.submitMessage({
          sessionId,
          text,
          ...(pendingInteraction ? { answer: text, questionMessageId: pendingInteraction.id } : {}),
          clientCreatedAt: new Date().toISOString(),
        });
        await loadMessages(sessionId);
        const syncError = await refresh();
        setError(syncError);
      } catch (cause) {
        setError(messageFromError(cause));
        setDraft((current) => current || text);
        const sessionId = activeSessionRef.current;
        if (sessionId) {
          await loadMessages(sessionId).catch(() => undefined);
        }
      } finally {
        setSending(false);
      }
    },
    [
      client,
      draft,
      lifecycleBusy,
      lifecycleEditing,
      loadMessages,
      pendingInteraction,
      refresh,
      sending,
    ],
  );

  const onComposerKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      void sendMessage();
    }
  };

  const startTitleEdit = useCallback(() => {
    if (!activeSession || lifecycleBusy || sending) return;
    if (!client.applyLifecycle || !activeSession.titleRevision) {
      setError("Conversation editing is unavailable until desktop sync is refreshed.");
      return;
    }
    setMessageEdit(undefined);
    setTitleEdit({
      draft: activeSession.title || "",
      expectedRevision: activeSession.titleRevision,
    });
    setError(undefined);
  }, [activeSession, client.applyLifecycle, lifecycleBusy, sending]);

  const saveTitle = useCallback(async () => {
    const sessionId = activeSessionRef.current;
    const title = titleEdit?.draft.trim();
    if (!client.applyLifecycle || !sessionId || !titleEdit || !title || title.length > 200) return;
    setLifecycleBusy(true);
    setError(undefined);
    try {
      await client.applyLifecycle({
        eventType: "session.title_revised",
        sessionId,
        expectedRevision: titleEdit.expectedRevision,
        title,
      });
      setTitleEdit(undefined);
      setError(await refresh());
    } catch (cause) {
      setError(messageFromError(cause));
      await refresh().catch(() => undefined);
    } finally {
      setLifecycleBusy(false);
    }
  }, [client, refresh, titleEdit]);

  const startMessageEdit = useCallback(
    (message: CompanyOsCopilotMessage) => {
      if (lifecycleBusy || sending) return;
      if (!client.applyLifecycle || !message.revision || !message.content) {
        setError("This message cannot be corrected from the desktop yet.");
        return;
      }
      setTitleEdit(undefined);
      setMessageEdit({
        messageId: message.id,
        draft: message.content,
        expectedRevision: message.revision,
      });
      setError(undefined);
    },
    [client.applyLifecycle, lifecycleBusy, sending],
  );

  const saveMessageEdit = useCallback(async () => {
    const sessionId = activeSessionRef.current;
    const content = messageEdit?.draft.trim();
    if (
      !client.applyLifecycle ||
      !sessionId ||
      !messageEdit ||
      !content ||
      content.length > 16_000
    ) return;
    setLifecycleBusy(true);
    setError(undefined);
    try {
      await client.applyLifecycle({
        eventType: "message.revised",
        sessionId,
        messageId: messageEdit.messageId,
        expectedRevision: messageEdit.expectedRevision,
        content,
      });
      setMessageEdit(undefined);
      setError(await refresh());
    } catch (cause) {
      setError(messageFromError(cause));
      await refresh().catch(() => undefined);
    } finally {
      setLifecycleBusy(false);
    }
  }, [client, messageEdit, refresh]);

  const deleteMessage = useCallback(
    async (message: CompanyOsCopilotMessage) => {
      const sessionId = activeSessionRef.current;
      if (
        !client.applyLifecycle ||
        !sessionId ||
        !message.revision ||
        lifecycleBusy ||
        sending
      ) return;
      if (!window.confirm("Delete this message from the conversation on every synced device?")) {
        return;
      }
      setLifecycleBusy(true);
      setError(undefined);
      try {
        await client.applyLifecycle({
          eventType: "message.tombstoned",
          sessionId,
          messageId: message.id,
          expectedRevision: message.revision,
          reason: "user_deleted_from_desktop",
        });
        if (messageEdit?.messageId === message.id) setMessageEdit(undefined);
        setError(await refresh());
      } catch (cause) {
        setError(messageFromError(cause));
        await refresh().catch(() => undefined);
      } finally {
        setLifecycleBusy(false);
      }
    },
    [client, lifecycleBusy, messageEdit?.messageId, refresh, sending],
  );

  const onTitleEditKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Enter") {
      event.preventDefault();
      void saveTitle();
    } else if (event.key === "Escape") {
      setTitleEdit(undefined);
    }
  };

  const draftTextUnits = useMemo(() => draft.trim().length, [draft]);
  const syncLabel = initializing
    ? "Connecting..."
    : sending || lifecycleBusy
      ? "Working..."
      : error
        ? "Needs attention"
        : "Synced";

  return (
    <section className="company-chat" aria-label="Donna">
      <aside className="company-chat-sessions" aria-label="Donna conversations">
        <div className="company-chat-sessions-header">
          <h2>Donna</h2>
          <button
            type="button"
            className="company-chat-icon-button"
            aria-label="New conversation"
            title="New conversation"
            disabled={creating || sending || lifecycleBusy || lifecycleEditing}
            onClick={() => void createConversation()}
          >
            <IconPlusMedium size={15} />
          </button>
        </div>
        <div className="company-chat-session-list">
          {sessions.map((session) => (
            <button
              key={session.id}
              type="button"
              className="company-chat-session"
              data-active={session.id === activeSessionId || undefined}
              aria-current={session.id === activeSessionId ? "page" : undefined}
              onClick={() => void selectSession(session.id)}
            >
              <span className="company-chat-session-title">{titleForSession(session)}</span>
              <span className="company-chat-session-time">{sessionTime(session)}</span>
            </button>
          ))}
          {!initializing && sessions.length === 0 ? (
            <p className="company-chat-empty-list">No conversations yet</p>
          ) : null}
        </div>
      </aside>

      <div className="company-chat-conversation">
        <header className="company-chat-header">
          <div className="company-chat-header-main">
            {titleEdit ? (
              <div className="company-chat-title-edit">
                <input
                  value={titleEdit.draft}
                  aria-label="Conversation title"
                  maxLength={200}
                  autoFocus
                  disabled={lifecycleBusy}
                  onChange={(event) =>
                    setTitleEdit((current) =>
                      current ? { ...current, draft: event.currentTarget.value } : current,
                    )
                  }
                  onKeyDown={onTitleEditKeyDown}
                />
                <button
                  type="button"
                  className="company-chat-text-button"
                  disabled={!titleEdit.draft.trim() || lifecycleBusy}
                  onClick={() => void saveTitle()}
                >
                  Save
                </button>
                <button
                  type="button"
                  className="company-chat-text-button"
                  disabled={lifecycleBusy}
                  onClick={() => setTitleEdit(undefined)}
                >
                  Cancel
                </button>
              </div>
            ) : (
              <>
                <h1>{activeSession ? titleForSession(activeSession) : "Donna"}</h1>
                {activeSession ? (
                  <button
                    type="button"
                    className="company-chat-inline-action"
                    aria-label="Rename conversation"
                    title="Rename conversation"
                    disabled={lifecycleBusy || sending}
                    onClick={startTitleEdit}
                  >
                    <IconPencil size={13} />
                  </button>
                ) : null}
              </>
            )}
            <span className="company-chat-sync-state">{syncLabel}</span>
          </div>
        </header>

        <div className="company-chat-transcript" role="log" aria-live="polite">
          {initializing ? (
            <div className="company-chat-centered-state" role="status">
              Loading conversation...
            </div>
          ) : messages.length === 0 ? (
            <div className="company-chat-empty">
              <IconBubble3 size={24} />
              <h2>Donna</h2>
            </div>
          ) : (
            messages.map((message) => {
              const isPendingInteraction = pendingInteraction?.id === message.id;
              const projectedText = message.turn?.text?.trim();
              const content = message.content?.trim();
              const displayText =
                message.role === "user" ? content || projectedText : projectedText || content;
              const isEditing = messageEdit?.messageId === message.id;
              return (
                <article key={message.id} className="company-chat-message" data-role={message.role}>
                  <div className="company-chat-message-heading">
                    <span className="company-chat-message-role">
                      {message.role === "user"
                        ? "You"
                        : message.role === "assistant"
                          ? "Donna"
                          : message.role}
                    </span>
                    {message.role === "user" && !isEditing ? (
                      <span className="company-chat-message-actions">
                        <button
                          type="button"
                          className="company-chat-inline-action"
                          aria-label="Correct message"
                          title="Correct message"
                          disabled={lifecycleBusy || sending}
                          onClick={() => startMessageEdit(message)}
                        >
                          <IconPencil size={12} />
                        </button>
                        <button
                          type="button"
                          className="company-chat-inline-action"
                          aria-label="Delete message"
                          title="Delete message"
                          disabled={lifecycleBusy || sending}
                          onClick={() => void deleteMessage(message)}
                        >
                          <IconTrashCan size={12} />
                        </button>
                      </span>
                    ) : null}
                  </div>
                  {isEditing && messageEdit ? (
                    <div className="company-chat-message-edit">
                      <textarea
                        value={messageEdit.draft}
                        aria-label="Correct message text"
                        rows={3}
                        maxLength={16_000}
                        autoFocus
                        disabled={lifecycleBusy}
                        onChange={(event) =>
                          setMessageEdit((current) =>
                            current ? { ...current, draft: event.currentTarget.value } : current,
                          )
                        }
                      />
                      <div>
                        <button
                          type="button"
                          className="company-chat-text-button"
                          disabled={!messageEdit.draft.trim() || lifecycleBusy}
                          onClick={() => void saveMessageEdit()}
                        >
                          Save correction
                        </button>
                        <button
                          type="button"
                          className="company-chat-text-button"
                          disabled={lifecycleBusy}
                          onClick={() => setMessageEdit(undefined)}
                        >
                          Cancel
                        </button>
                      </div>
                    </div>
                  ) : (
                    <>
                      <p>{displayText || ""}</p>
                      {message.role !== "user" &&
                      projectedText &&
                      content &&
                      projectedText !== content ? (
                        <p>{content}</p>
                      ) : null}
                    </>
                  )}
                  {isPendingInteraction && message.turn?.options?.length ? (
                    <div className="agent-approval-actions">
                      {message.turn.options.map((option) => (
                        <button
                          key={option}
                          type="button"
                          className="btn btn-secondary"
                          disabled={sending || lifecycleBusy || lifecycleEditing}
                          onClick={() => void sendMessage(option)}
                        >
                          {option}
                        </button>
                      ))}
                    </div>
                  ) : null}
                </article>
              );
            })
          )}
          {sending ? (
            <div className="company-chat-working" role="status">
              <span />
              <span />
              <span />
            </div>
          ) : null}
          <div ref={transcriptEndRef} />
        </div>

        <div className="company-chat-composer-wrap">
          {error ? (
            <p className="company-chat-error" role="alert">
              {error}
            </p>
          ) : null}
          {draftTextUnits > MAX_MESSAGE_TEXT_UNITS ? (
            <p className="company-chat-error" role="alert">
              Message is too long
            </p>
          ) : null}
          <div className="company-chat-composer">
            <textarea
              value={draft}
              aria-label={pendingInteraction ? "Answer Donna" : "Message Donna"}
              placeholder={pendingInteraction ? "Answer Donna" : "Message Donna"}
              rows={1}
              disabled={initializing || sending || lifecycleBusy || lifecycleEditing}
              onChange={(event) => setDraft(event.currentTarget.value)}
              onKeyDown={onComposerKeyDown}
            />
            <button
              type="button"
              className="company-chat-send"
              aria-label="Send message"
              title="Send message"
              disabled={
                !draft.trim() ||
                draftTextUnits > MAX_MESSAGE_TEXT_UNITS ||
                initializing ||
                sending ||
                lifecycleBusy ||
                lifecycleEditing
              }
              onClick={() => void sendMessage()}
            >
              <IconArrowUp size={16} />
            </button>
          </div>
        </div>
      </div>
    </section>
  );
}
