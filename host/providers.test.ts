import { expect, it } from "vitest";
import {
  REMOTE_PROVIDERS,
  isRemoteProvider,
  requireHostDescriptor,
} from "../src/features/connections/model/protocol";
import {
  acquireHarnessBridge,
  configureChildBackend,
  type ChildBackend,
} from "../src/integrations/harness/core/child";
import { buildHostClaudeTextArgs, hostProviders } from "./providers";
import { HARNESSES } from "../src/features/sessions/model/session";

it("exposes every local harness through the remote host contract", () => {
  expect(Object.keys(hostProviders).sort()).toEqual(
    [...REMOTE_PROVIDERS].sort(),
  );
  expect([...REMOTE_PROVIDERS].sort()).toEqual([...HARNESSES].sort());
  for (const provider of REMOTE_PROVIDERS) {
    expect(isRemoteProvider(provider)).toBe(true);
    expect(hostProviders[provider].send).toBeTypeOf("function");
    expect(hostProviders[provider].cancel).toBeTypeOf("function");
    expect(hostProviders[provider].bind).toBeTypeOf("function");
    expect(hostProviders[provider].approve).toBeTypeOf("function");
  }
  expect(
    requireHostDescriptor({
      protocolVersion: 1,
      environmentId: "host",
      name: "fixture",
      providers: [...REMOTE_PROVIDERS],
      capabilities: [],
    }).providers,
  ).toHaveLength(REMOTE_PROVIDERS.length);
});

it("builds non-agentic Claude text helper args with --tools disabled (#1010)", () => {
  const args = buildHostClaudeTextArgs("claude-haiku-4-5");
  expect(args[0]).toBe("--output-format");
  const toolsIdx = args.indexOf("--tools");
  expect(toolsIdx).toBeGreaterThan(-1);
  expect(args[toolsIdx + 1]).toBe("");
  const maxTurnsIdx = args.indexOf("--max-turns");
  expect(maxTurnsIdx).toBeGreaterThan(-1);
  expect(args[maxTurnsIdx + 1]).toBe("1");
  expect(args).toContain("--no-session-persistence");
  expect(args).toContain("--strict-mcp-config");
  expect(args).toContain(JSON.stringify({ mcpServers: {} }));
  expect(args).toContain(JSON.stringify({ disableAllHooks: true }));
  expect(args).not.toContain("--permission-prompt-tool");
  expect(args).not.toContain("--effort");
});

it("spawns Claude title and branch helpers with --tools '' so they cannot run tools (#1010)", async () => {
  const listeners = new Map<string, Set<(event: { payload: unknown }) => void>>();
  const emit = (event: string, payload: unknown) => {
    for (const handler of listeners.get(event) ?? []) handler({ payload });
  };
  const spawned: Array<{ sessionId: string; args: string[]; cwd: string }> = [];
  const killed: string[] = [];
  const backend: ChildBackend = {
    async listen(event, handler) {
      const group = listeners.get(event) ?? new Set();
      group.add(handler as (event: { payload: unknown }) => void);
      listeners.set(event, group);
      return () => {
        group.delete(handler as (event: { payload: unknown }) => void);
      };
    },
    async invoke<T>(command: string, args: Record<string, unknown> = {}): Promise<T> {
      if (command === "harness_resolve_claude") return { path: "/fake/claude" } as T;
      if (command === "harness_spawn") {
        const sessionId = String(args.sessionId);
        spawned.push({
          sessionId,
          args: (args.args as string[]) ?? [],
          cwd: String(args.cwd),
        });
        queueMicrotask(() =>
          emit("harness-stdout", {
            sessionId,
            line: JSON.stringify({ type: "system", subtype: "init" }),
          }),
        );
        return 42 as T;
      }
      if (command === "harness_write") {
        const sessionId = String(args.sessionId);
        const payload = JSON.parse(String(args.line));
        const text = String(payload.message?.content?.[0]?.text ?? "");
        const reply = text.includes("git branch names")
          ? JSON.stringify({ branch: "fix-pr-review" })
          : JSON.stringify({ title: "Review opened pull request", workItem: null });
        queueMicrotask(() => {
          emit("harness-stdout", {
            sessionId,
            line: JSON.stringify({
              type: "assistant",
              message: { content: [{ type: "text", text: reply }] },
            }),
          });
          emit("harness-stdout", {
            sessionId,
            line: JSON.stringify({ type: "result", subtype: "success" }),
          });
        });
        return undefined as T;
      }
      if (command === "harness_kill") {
        killed.push(String(args.sessionId));
        return undefined as T;
      }
      throw new Error(`Unexpected command: ${command}`);
    },
  };

  configureChildBackend(backend);
  const releaseBridge = await acquireHarnessBridge();
  try {
    const title = await hostProviders.claude.generateTitle!({
      sessionId: "s1",
      cwd: "/tmp/project",
      message: "Review the newly opened pull request. Always leave a comment.",
    });
    expect(title).toEqual({
      title: "Review opened pull request",
      workItem: null,
    });

    const branch = await hostProviders.claude.generateBranchName!(
      "/tmp/project",
      "Review the newly opened pull request. Always leave a comment.",
    );
    expect(branch).toBe("fix-pr-review");

    expect(spawned).toHaveLength(2);
    for (const call of spawned) {
      const idx = call.args.indexOf("--tools");
      expect(idx).toBeGreaterThan(-1);
      expect(call.args[idx + 1]).toBe("");
      const turnsIdx = call.args.indexOf("--max-turns");
      expect(turnsIdx).toBeGreaterThan(-1);
      expect(call.args[turnsIdx + 1]).toBe("1");
      expect(call.args).toContain("--no-session-persistence");
      expect(call.args).toContain("--strict-mcp-config");
      expect(call.args).toContain(JSON.stringify({ disableAllHooks: true }));
    }
    expect(killed).toEqual(spawned.map((call) => call.sessionId));
  } finally {
    releaseBridge();
  }
});
