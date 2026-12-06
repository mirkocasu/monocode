import { randomUUID } from "node:crypto";
import * as codex from "../src/integrations/harness/providers/codex/codex";
import * as claude from "../src/integrations/harness/providers/claude/claude";
import * as cursor from "../src/integrations/harness/providers/cursor/cursor";
import * as grok from "../src/integrations/harness/providers/grok/grok";
import * as opencode from "../src/integrations/harness/providers/opencode/opencode";
import * as pi from "../src/integrations/harness/providers/pi/pi";
import * as omp from "../src/integrations/harness/providers/omp/omp";
import * as fx from "../src/integrations/harness/providers/fx/fx";
import * as hermes from "../src/integrations/harness/providers/hermes/hermes";
import * as antigravity from "../src/integrations/harness/providers/antigravity/antigravity";
import * as devin from "../src/integrations/harness/providers/devin/devin";
import type {
  SendTurnInput,
  CompactContextInput,
  ApprovalDecision,
} from "../src/integrations/harness/core/types";
import {
  killChild,
  resolveClaudeBinary,
  spawnChild,
  unwatchChild,
  watchChild,
  writeChild,
} from "../src/integrations/harness/core/child";
import { mergeStream } from "../src/integrations/harness/core/streamText";
import {
  assistantTextBlocks,
  buildClaudeSpawnArgs,
  buildClaudeUserMessage,
  parseJsonLine,
  streamDeltaFromEvent,
  stringField,
  turnStatusFromResult,
} from "../src/integrations/harness/providers/claude/claudeProtocol";
import { modelsFor } from "../src/features/sessions/model/models";
import type { UserQuestionReply } from "../src/features/sessions/model/userQuestion";
import type { RemoteProvider } from "../src/features/connections/model/protocol";
import {
  buildThreadTitlePrompt,
  parseGeneratedSessionTitle,
  type GeneratedSessionTitle,
} from "../src/features/sessions/model/sessionTitle";
import {
  buildBranchNamePrompt,
  parseBranchName,
} from "../src/features/source-control/model/gitText";
import { generateCodexSessionTitle } from "../src/integrations/harness/providers/codex/codexTitle";
import { generateCodexBranchName } from "../src/integrations/harness/providers/codex/codexGit";
import { generateCursorSessionTitle } from "../src/integrations/harness/providers/cursor/cursorTitle";
import { generateGrokSessionTitle } from "../src/integrations/harness/providers/grok/grokTitle";
import { generateOpenCodeSessionTitle } from "../src/integrations/harness/providers/opencode/opencodeTitle";
import {
  generatePiSessionTitle,
  generateOmpSessionTitle,
} from "../src/integrations/harness/providers/pi/piTitle";
import {
  PI_FLAVOR,
  OMP_FLAVOR,
} from "../src/integrations/harness/providers/pi/piFlavor";
import { respondQuestion as respondPiQuestion } from "../src/integrations/harness/providers/pi/piFamily";

const HOST_CLAUDE_TEXT_MODEL = "claude-haiku-4-5";
const HOST_CLAUDE_INIT_TIMEOUT_MS = 8_000;
const HOST_CLAUDE_TITLE_TIMEOUT_MS = 45_000;
const HOST_CLAUDE_BRANCH_TIMEOUT_MS = 90_000;

function pickHostClaudeTextModel(requested?: string): string {
  const selected = requested?.trim();
  if (selected) return selected;
  const models = modelsFor("claude");
  const haiku = models.find((model) =>
    /haiku/i.test(`${model.nativeId ?? ""} ${model.name} ${model.id}`),
  );
  return haiku?.nativeId ?? HOST_CLAUDE_TEXT_MODEL;
}

/**
 * Non-agentic Claude CLI arguments for remote host title/branch helpers.
 * Passes `--tools ""` and `--max-turns 1` alongside isolated helper flags
 * (no persistence, no MCP, no hooks) so naming helpers cannot run tools or
 * act on the user's session prompt (#1010).
 */
export function buildHostClaudeTextArgs(model?: string): string[] {
  return [
    ...buildClaudeSpawnArgs({
      isolated: true,
      model: pickHostClaudeTextModel(model),
      maxTurns: 1,
    }),
    "--tools",
    "",
  ];
}

export async function runHostClaudeTextPrompt(input: {
  cwd: string;
  prompt: string;
  timeoutMs: number;
  model?: string;
}): Promise<string> {
  const { path } = await resolveClaudeBinary();
  const childId = `monocode-host-claude-text-${randomUUID()}`;
  let output = "";
  let closed = false;
  let ready = false;
  let readyDone: (() => void) | null = null;
  let turnDone: (() => void) | null = null;
  let turnFailed: ((error: Error) => void) | null = null;
  let requestTimer: ReturnType<typeof setTimeout> | undefined;

  watchChild(
    childId,
    (line) => {
      const rec = parseJsonLine(line);
      if (!rec) return;
      const type = stringField(rec, "type");
      if (
        type === "system" &&
        (stringField(rec, "subtype") === "init" ||
          stringField(rec, "subtype") === "initialized")
      ) {
        ready = true;
        readyDone?.();
        readyDone = null;
        return;
      }
      if (type === "assistant") {
        const snapshot = assistantTextBlocks(rec).join("");
        if (snapshot) output = mergeStream(output, snapshot);
        return;
      }
      if (type === "stream_event") {
        const delta = streamDeltaFromEvent(rec);
        if (delta?.kind === "assistant") output = mergeStream(output, delta.text);
        return;
      }
      if (type === "result") {
        const result = turnStatusFromResult(rec);
        if (result.status === "failed") {
          turnFailed?.(new Error(result.error ?? "Claude turn failed"));
        } else {
          turnDone?.();
        }
        turnDone = null;
        turnFailed = null;
      }
    },
    () => {
      closed = true;
      readyDone?.();
      readyDone = null;
      turnFailed?.(new Error("Claude text generator exited"));
      turnDone = null;
      turnFailed = null;
    },
  );

  try {
    await spawnChild(
      childId,
      path,
      buildHostClaudeTextArgs(input.model),
      input.cwd,
      { provider: "claude", id: "default" },
      "claude",
    );
    if (!ready) {
      await new Promise<void>((resolve, reject) => {
        if (closed) {
          reject(new Error("Claude text generator exited"));
          return;
        }
        const initTimer = setTimeout(() => {
          readyDone = null;
          resolve();
        }, HOST_CLAUDE_INIT_TIMEOUT_MS);
        readyDone = () => {
          clearTimeout(initTimer);
          if (closed) reject(new Error("Claude text generator exited"));
          else resolve();
        };
      });
    }
    const turnPromise = new Promise<void>((resolve, reject) => {
      if (closed) {
        reject(new Error("Claude text generator exited"));
        return;
      }
      turnDone = resolve;
      turnFailed = reject;
    });
    await writeChild(
      childId,
      JSON.stringify(buildClaudeUserMessage({ text: input.prompt })),
    );
    await Promise.race([
      turnPromise,
      new Promise<void>((_, reject) => {
        requestTimer = setTimeout(
          () => reject(new Error("Claude text generation timed out")),
          input.timeoutMs,
        );
      }),
    ]);
    const trimmed = output.trim();
    if (!trimmed) throw new Error("Claude returned empty output.");
    return trimmed;
  } finally {
    if (requestTimer) clearTimeout(requestTimer);
    unwatchChild(childId);
    await killChild(childId).catch(() => undefined);
  }
}

async function generateHostClaudeSessionTitle(input: {
  sessionId: string;
  cwd: string;
  message: string;
}): Promise<GeneratedSessionTitle | null> {
  try {
    const output = await runHostClaudeTextPrompt({
      cwd: input.cwd,
      prompt: buildThreadTitlePrompt(input.message),
      timeoutMs: HOST_CLAUDE_TITLE_TIMEOUT_MS,
    });
    return parseGeneratedSessionTitle(output, input.message);
  } catch (error) {
    console.debug("[monocode] remote session title", error);
    return null;
  }
}

async function generateHostClaudeBranchName(
  cwd: string,
  message: string,
): Promise<string | null> {
  try {
    const output = await runHostClaudeTextPrompt({
      cwd,
      prompt: buildBranchNamePrompt(message),
      timeoutMs: HOST_CLAUDE_BRANCH_TIMEOUT_MS,
    });
    return parseBranchName(output);
  } catch (error) {
    console.debug("[monocode] remote worktree branch", error);
    return null;
  }
}

export interface HostProvider {
  send(input: SendTurnInput): Promise<void>;
  compact?(input: CompactContextInput): Promise<void>;
  cancel(id: string): Promise<void>;
  stop(id: string): Promise<void>;
  bind(id: string, providerId: string, cwd: string): void;
  approve(id: string, request: number, decision: ApprovalDecision): void;
  answer(id: string, request: number, reply: UserQuestionReply): void;
  generateTitle?(input: {
    sessionId: string;
    cwd: string;
    message: string;
  }): Promise<GeneratedSessionTitle | null>;
  generateBranchName?(cwd: string, message: string): Promise<string | null>;
}

export const hostProviders: Record<RemoteProvider, HostProvider> = {
  codex: {
    send: codex.sendCodexTurn,
    compact: codex.compactCodexContext,
    cancel: codex.cancelCodexTurn,
    stop: codex.forgetCodexSession,
    bind: codex.bindCodexSession,
    approve: codex.respondCodexApproval,
    answer: codex.respondCodexQuestion,
    generateTitle: generateCodexSessionTitle,
    generateBranchName: generateCodexBranchName,
  },
  claude: {
    send: claude.sendClaudeTurn,
    compact: claude.compactClaudeContext,
    cancel: claude.cancelClaudeTurn,
    stop: claude.forgetClaudeSession,
    bind: claude.bindClaudeSession,
    approve: claude.respondClaudeApproval,
    answer: claude.respondClaudeQuestion,
    generateTitle: generateHostClaudeSessionTitle,
    generateBranchName: generateHostClaudeBranchName,
  },
  cursor: {
    send: cursor.sendCursorTurn,
    cancel: cursor.cancelCursorTurn,
    stop: cursor.forgetCursorSession,
    bind: cursor.bindCursorSession,
    approve: cursor.respondCursorApproval,
    answer: cursor.respondCursorQuestion,
    generateTitle: generateCursorSessionTitle,
  },
  grok: {
    send: grok.sendGrokTurn,
    compact: grok.compactGrokContext,
    cancel: grok.cancelGrokTurn,
    stop: grok.forgetGrokSession,
    bind: grok.bindGrokSession,
    approve: grok.respondGrokApproval,
    answer: grok.respondGrokQuestion,
    generateTitle: generateGrokSessionTitle,
  },
  opencode: {
    send: opencode.sendOpenCodeTurn,
    compact: opencode.compactOpenCodeContext,
    cancel: opencode.cancelOpenCodeTurn,
    stop: opencode.forgetOpenCodeSession,
    bind: opencode.bindOpenCodeSession,
    approve: opencode.respondOpenCodeApproval,
    answer: opencode.respondOpenCodeQuestion,
    generateTitle: generateOpenCodeSessionTitle,
  },
  pi: {
    send: pi.sendPiTurn,
    compact: pi.compactPiContext,
    cancel: pi.cancelPiTurn,
    stop: pi.forgetPiSession,
    bind: pi.bindPiSession,
    approve: pi.respondPiApproval,
    answer: (id, request, reply) =>
      respondPiQuestion(PI_FLAVOR, id, request, reply),
    generateTitle: generatePiSessionTitle,
  },
  omp: {
    send: omp.sendOmpTurn,
    compact: omp.compactOmpContext,
    cancel: omp.cancelOmpTurn,
    stop: omp.forgetOmpSession,
    bind: omp.bindOmpSession,
    approve: omp.respondOmpApproval,
    answer: (id, request, reply) =>
      respondPiQuestion(OMP_FLAVOR, id, request, reply),
    generateTitle: generateOmpSessionTitle,
  },
  fx: {
    send: fx.sendFxTurn,
    cancel: fx.cancelFxTurn,
    stop: fx.forgetFxSession,
    bind: fx.bindFxSession,
    approve: fx.respondFxApproval,
    answer: unsupportedQuestion,
  },
  hermes: {
    send: hermes.sendHermesTurn,
    cancel: hermes.cancelHermesTurn,
    stop: hermes.forgetHermesSession,
    bind: hermes.bindHermesSession,
    approve: hermes.respondHermesApproval,
    answer: unsupportedQuestion,
  },
  antigravity: {
    send: antigravity.sendAntigravityTurn,
    cancel: antigravity.cancelAntigravityTurn,
    stop: antigravity.forgetAntigravitySession,
    bind: antigravity.bindAntigravitySession,
    approve: antigravity.respondAntigravityApproval,
    answer: unsupportedQuestion,
  },
  devin: {
    send: devin.sendDevinTurn,
    compact: devin.compactDevinContext,
    cancel: devin.cancelDevinTurn,
    stop: devin.forgetDevinSession,
    bind: devin.bindDevinSession,
    approve: devin.respondDevinApproval,
    answer: unsupportedQuestion,
    generateTitle: ({ sessionId }) =>
      devin
        .waitForDevinSessionTitle(sessionId)
        .then((title) => (title ? { title, workItem: null } : null)),
  },
};

function unsupportedQuestion(): never {
  throw new Error("This provider does not support questions");
}
