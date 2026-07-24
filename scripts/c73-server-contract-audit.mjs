import { execFileSync } from "node:child_process";

const [serverWorktree, commit] = process.argv.slice(2);
if (!serverWorktree || !/^[a-f0-9]{40}$/.test(commit ?? "")) {
  throw new Error("usage: node scripts/c73-server-contract-audit.mjs <server-worktree> <commit>");
}

function committedSource(path) {
  return execFileSync("git", ["-C", serverWorktree, "show", `${commit}:${path}`], {
    encoding: "utf8",
  });
}

const service = committedSource("packages/copilot/src/services/agent-loop.ts");
const start = service.indexOf("export async function startConversationAgentLoopTurn");
const end = service.indexOf(
  "export async function resolveConversationAgentLoopClarification",
  start,
);
const turn = service.slice(start, end);
const resultType = service.slice(
  service.indexOf("export interface StartConversationAgentLoopResult"),
  start,
);

for (const pair of [
  "messages: [existing.user, existing.working]",
  "messages: [userMessage, working]",
]) {
  if (!turn.includes(pair)) throw new Error(`managed-turn response drifted: ${pair}`);
}
if ((turn.match(/pending: true/g) ?? []).length !== 2) {
  throw new Error("managed-turn success and replay must both require pending: true");
}
if (!resultType.includes("messages: MessageDTO[]") || !resultType.includes("pending: true")) {
  throw new Error("StartConversationAgentLoopResult drifted");
}

const route = committedSource("packages/copilot/src/api/sessions.ts");
const postStart = route.indexOf("export const POST_messages");
const postEnd = route.indexOf("// --- cross-device canonical conversation sync", postStart);
const postMessages = route.slice(postStart, postEnd);
if (
  !postMessages.includes("jsonBody(req, PostMessageRequest)") ||
  !postMessages.includes("startConversationAgentLoopTurn(ctx")
) {
  throw new Error("canonical POST messages route no longer admits managed turns");
}

console.log(
  "PASS startConversationAgentLoopTurn: canonical POST route; exact two-message success/replay responses; pending: true",
);
