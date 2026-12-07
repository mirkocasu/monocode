import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const app = vi.hoisted(() => ({ listSessions: vi.fn() }));
vi.mock("@/features/workspace/WorkspaceProvider", () => ({
  useWorkspace: () => ({ listSessions: app.listSessions }),
}));

import {
  useSessionPages,
  visibleSessions,
} from "@/features/sessions/useSessionPages";
import type { SessionPage } from "@/features/workspace/WorkspaceProvider";
import type { SessionSummary } from "@/features/workspace/types";

(
  globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }
).IS_REACT_ACT_ENVIRONMENT = true;

const session = (id: string, updatedAt: number) => ({ id, updatedAt }) as SessionSummary;

let root: ReturnType<typeof createRoot>;
let shown: ReturnType<typeof useSessionPages>;
function List({ project, reload }: { project: string; reload: string }) {
  shown = useSessionPages(project, "", true, reload);
  return null;
}
// The first page is read from a timer, so a search can wait for a pause in typing.
const render = async (project: string, reload: string) => {
  await act(async () => root.render(<List project={project} reload={reload} />));
  await act(() => new Promise((resolve) => setTimeout(resolve, 1)));
};
const ids = () => shown?.sessions.map((s) => s.id);

beforeEach(() => {
  app.listSessions.mockReset();
  root = createRoot(document.createElement("div"));
});
afterEach(() => act(() => root.unmount()));

it("reads the first page again when the poll's roster changes, and not otherwise", async () => {
  app.listSessions.mockResolvedValue({ sessions: [session("a", 200)], hasMore: false });
  await render("roster", "a");
  await render("roster", "a");
  expect(app.listSessions).toHaveBeenCalledTimes(1);

  app.listSessions.mockResolvedValue({
    sessions: [session("new", 300), session("a", 200)],
    hasMore: false,
  });
  await render("roster", "a,new");

  expect(app.listSessions).toHaveBeenCalledTimes(2);
  expect(ids()).toEqual(["new", "a"]);
});

it("keeps the pages already scrolled through when the first is read again", async () => {
  app.listSessions.mockResolvedValueOnce({
    sessions: [session("a", 400), session("b", 300)],
    hasMore: true,
  });
  await render("scrolled", "a");
  app.listSessions.mockResolvedValueOnce({
    sessions: [session("c", 200), session("d", 100)],
    hasMore: true,
  });
  await act(async () => shown?.loadMore());
  expect(ids()).toEqual(["a", "b", "c", "d"]);

  app.listSessions.mockResolvedValueOnce({
    sessions: [session("new", 500), session("a", 400)],
    hasMore: true,
  });
  await render("scrolled", "a,new");

  expect(ids()).toEqual(["new", "a", "b", "c", "d"]);
});

describe("return and pagination guards", () => {
  const fullSession = (id: string): SessionSummary => ({
    id,
    projectId: "project",
    title: id,
    harness: "grok",
    model: "grok-4.7",
    branch: "main",
    updatedAt: 1,
  });
  const page = (...ids: string[]): SessionPage => ({
    sessions: ids.map(fullSession),
    hasMore: false,
  });
  let project = 0;
  let latest: ReturnType<typeof useSessionPages>;
  let localRoot: ReturnType<typeof createRoot>;
  let container: HTMLDivElement;
  function Probe({ active, query }: { active: boolean; query: string }) {
    const pages = useSessionPages(`project-${project}`, query, active);
    latest = pages;
    return (
      <output>
        {visibleSessions(pages, [], query, (session) => session)
          .map((session) => session.id)
          .join(",")}
      </output>
    );
  }
  const renderProbe = (active: boolean, query = "") =>
    act(() => localRoot.render(<Probe active={active} query={query} />));
  const fetchPage = () =>
    act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
  beforeEach(() => {
    vi.useFakeTimers();
    app.listSessions.mockReset();
    project += 1;
    container = document.createElement("div");
    localRoot = createRoot(container);
  });
  afterEach(() => {
    act(() => localRoot.unmount());
    vi.useRealTimers();
  });

  it("lists new handoffs after returning to the same project without switching projects", async () => {
    app.listSessions.mockResolvedValue(page("parent"));
    renderProbe(true);
    await fetchPage();
    expect(container.textContent).toBe("parent");
    renderProbe(false);
    app.listSessions.mockResolvedValue(
      page("handoff-two", "handoff-one", "parent"),
    );
    await fetchPage();
    expect(app.listSessions).toHaveBeenCalledTimes(1);
    renderProbe(true);
    await fetchPage();
    expect(app.listSessions).toHaveBeenLastCalledWith(
      `project-${project}`,
      "",
      0,
    );
    expect(container.textContent).toBe("handoff-two,handoff-one,parent");
  });

  it("ignores an old page response from the covered route and preserves search on return", async () => {
    let resolveOld!: (page: SessionPage) => void;
    app.listSessions.mockReturnValueOnce(
      new Promise<SessionPage>((resolve) => {
        resolveOld = resolve;
      }),
    );
    renderProbe(true, "handoff");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(250);
    });
    renderProbe(false, "handoff");
    await act(async () => resolveOld(page("stale-handoff")));
    expect(container.textContent).toBe("");
    app.listSessions.mockResolvedValue(page("new-handoff"));
    renderProbe(true, "handoff");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(250);
    });
    expect(app.listSessions).toHaveBeenLastCalledWith(
      `project-${project}`,
      "handoff",
      0,
    );
    expect(container.textContent).toBe("new-handoff");
  });

  it("ignores a next page that arrives after returning and refreshing the first page", async () => {
    let resolveMore!: (page: SessionPage) => void;
    app.listSessions.mockResolvedValueOnce({
      ...page("parent"),
      hasMore: true,
    });
    renderProbe(true);
    await fetchPage();
    app.listSessions.mockReturnValueOnce(
      new Promise<SessionPage>((resolve) => {
        resolveMore = resolve;
      }),
    );
    act(() => latest!.loadMore());
    expect(latest!.loadingMore).toBe(true);
    renderProbe(false);
    app.listSessions.mockResolvedValueOnce(
      page("handoff-two", "handoff-one", "parent"),
    );
    renderProbe(true);
    await fetchPage();
    await act(async () => resolveMore({ ...page("stale-tail"), hasMore: true }));
    expect(container.textContent).toBe("handoff-two,handoff-one,parent");
    expect(latest!.hasMore).toBe(false);
    expect(latest!.loadingMore).toBe(false);
  });

  it("discards a next page received while covered and permits pagination on the next visit", async () => {
    let resolveOld!: (page: SessionPage) => void;
    app.listSessions.mockResolvedValueOnce({
      ...page("parent"),
      hasMore: true,
    });
    renderProbe(true);
    await fetchPage();
    app.listSessions.mockReturnValueOnce(
      new Promise<SessionPage>((resolve) => {
        resolveOld = resolve;
      }),
    );
    act(() => latest!.loadMore());
    renderProbe(false);
    await act(async () => resolveOld(page("stale-tail")));
    expect(container.textContent).toBe("parent");
    act(() => latest!.loadMore());
    expect(app.listSessions).toHaveBeenCalledTimes(2);
    app.listSessions.mockResolvedValueOnce({
      ...page("handoff", "parent"),
      hasMore: true,
    });
    renderProbe(true);
    await fetchPage();
    app.listSessions.mockResolvedValueOnce(page("valid-tail"));
    await act(async () => latest!.loadMore());
    expect(app.listSessions).toHaveBeenLastCalledWith(
      `project-${project}`,
      "",
      2,
    );
    expect(container.textContent).toBe("handoff,parent,valid-tail");
  });

  it("does not let an obsolete pagination completion clear a newer loading state", async () => {
    let resolveOld!: (page: SessionPage) => void;
    let resolveNew!: (page: SessionPage) => void;
    app.listSessions.mockResolvedValueOnce({
      ...page("parent"),
      hasMore: true,
    });
    renderProbe(true);
    await fetchPage();
    app.listSessions.mockReturnValueOnce(
      new Promise<SessionPage>((resolve) => {
        resolveOld = resolve;
      }),
    );
    act(() => latest!.loadMore());
    renderProbe(false);
    app.listSessions.mockResolvedValueOnce({
      ...page("handoff", "parent"),
      hasMore: true,
    });
    renderProbe(true);
    await fetchPage();
    app.listSessions.mockReturnValueOnce(
      new Promise<SessionPage>((resolve) => {
        resolveNew = resolve;
      }),
    );
    act(() => latest!.loadMore());
    await act(async () => resolveOld(page("stale-tail")));
    expect(latest!.loadingMore).toBe(true);
    expect(container.textContent).toBe("handoff,parent");
    act(() => latest!.loadMore());
    expect(app.listSessions).toHaveBeenCalledTimes(4);
    await act(async () => resolveNew(page("valid-tail")));
    expect(latest!.loadingMore).toBe(false);
    expect(container.textContent).toBe("handoff,parent,valid-tail");
  });
});
