import { create } from "zustand";
import { persist } from "zustand/middleware";
import { api } from "@/lib/api";
import type { WorkspaceTab } from "@/types";

// Editor buffers live outside the store (rdb:buf:<tabId> in localStorage,
// rdb:sql:<tabId> primes in sessionStorage) — scrub them when tabs close so
// storage doesn't accumulate orphans.
function cleanupTabStorage(ids: string[]) {
  for (const id of ids) {
    try {
      localStorage.removeItem(`rdb:buf:${id}`);
      sessionStorage.removeItem(`rdb:sql:${id}`);
    } catch { /* unavailable storage must not prevent connection cleanup */ }
    try { void api.closeEditorSession(id).catch(() => {}); } catch { /* test/browser IPC unavailable */ }
  }
}

function persistedTab(tab: WorkspaceTab): WorkspaceTab {
  const saved = { ...tab };
  delete saved.dirty;
  delete saved.transactionOpen;
  delete saved.explainRequested;
  delete saved.explainSnapshot;
  delete saved.sourceSessionIdentity;
  delete saved.explainRunning;
  return saved;
}

function needsCloseConfirmation(tab: WorkspaceTab): boolean {
  return !!(tab.transactionOpen || tab.explainRunning || tab.dirty);
}

interface WorkspaceState {
  tabs: WorkspaceTab[];
  activeTabId: string | null;
  openTab: (tab: WorkspaceTab) => void;
  setTabDirty: (id: string, dirty: boolean) => void;
  closeTab: (id: string, force?: boolean) => void;
  closeOthers: (id: string, force?: boolean) => void;
  closeToRight: (id: string, force?: boolean) => void;
  closeAll: (force?: boolean) => void;
  pendingClose: (() => void) | null;
  confirmClose: () => void;
  cancelClose: () => void;
  setActive: (id: string) => void;
}

/** Next free "Query N" title; localized for display by lib/tabTitles. */
export function nextQueryTitle(): string {
  let max = 0;
  for (const tab of useWorkspace.getState().tabs) {
    if (tab.kind !== "query") continue;
    const n = Number(/^Query (\d+)$/.exec(tab.title)?.[1] ?? 0);
    max = Math.max(max, n);
  }
  return `Query ${max + 1}`;
}

export const useWorkspace = create<WorkspaceState>()(
  persist(
    (set, get) => ({
      tabs: [
        {
          id: "welcome",
          kind: "welcome",
          title: "Welcome",
        },
      ],
      activeTabId: "welcome",
      pendingClose: null,
      confirmClose: () => { const action = get().pendingClose; set({pendingClose: null}); action?.(); },
      cancelClose: () => set({pendingClose: null}),
      openTab: (tab) => {
        const existing = get().tabs.find((t) => t.id === tab.id);
        if (existing) {
          // Merge the incoming fields so a re-request (eg. an FK jump that
          // carries new initialFilters) reaches the mounted view; plain
          // "focus this tab" calls keep the stored tab as it was.
          set({
            tabs: get().tabs.map((t) => (t.id === tab.id ? { ...t, ...tab } : t)),
            activeTabId: tab.id,
          });
          return;
        }
        set({ tabs: [...get().tabs, tab], activeTabId: tab.id });
      },
      closeTab: (id, force = false) => {
        if (!force && get().tabs.some((tab) => tab.id === id && needsCloseConfirmation(tab))) { set({pendingClose: () => get().closeTab(id, true)}); return; }
        cleanupTabStorage([id]);
        const tabs = get().tabs.filter((t) => t.id !== id);
        const activeTabId =
          get().activeTabId === id
            ? tabs[tabs.length - 1]?.id ?? null
            : get().activeTabId;
        set({ tabs, activeTabId });
      },
      closeOthers: (id, force = false) => {
        if (!force && get().tabs.some((tab) => tab.id !== id && needsCloseConfirmation(tab))) { set({pendingClose: () => get().closeOthers(id, true)}); return; }
        const kept = get().tabs.filter((t) => t.id === id);
        if (kept.length === 0) return;
        cleanupTabStorage(
          get()
            .tabs.filter((t) => t.id !== id)
            .map((t) => t.id)
        );
        set({ tabs: kept, activeTabId: id });
      },
      closeToRight: (id, force = false) => {
        const tabs = get().tabs;
        const idx = tabs.findIndex((t) => t.id === id);
        if (idx < 0) return;
        if (!force && tabs.slice(idx + 1).some((tab) => needsCloseConfirmation(tab))) { set({pendingClose: () => get().closeToRight(id, true)}); return; }
        cleanupTabStorage(tabs.slice(idx + 1).map((t) => t.id));
        const kept = tabs.slice(0, idx + 1);
        const active = get().activeTabId;
        set({
          tabs: kept,
          activeTabId: kept.some((t) => t.id === active) ? active : id,
        });
      },
      closeAll: (force = false) => {
        if (!force && get().tabs.some((tab) => needsCloseConfirmation(tab))) { set({pendingClose: () => get().closeAll(true)}); return; }
        cleanupTabStorage(get().tabs.map((t) => t.id));
        set({ tabs: [], activeTabId: null });
      },
      setActive: (id) => set({ activeTabId: id }),
      setTabDirty: (id, dirty) => {
        const current = get().tabs.find((t) => t.id === id);
        if (!current || !!current.dirty === dirty) return;
        set({
          tabs: get().tabs.map((t) => (t.id === id ? { ...t, dirty } : t)),
        });
      },
    }),
    {
      // Restores the open workspace across restarts. Editor buffers are
      // restored separately by QueryEditorView from rdb:buf:<tabId>.
      name: "rdb:workspace",
      partialize: (s) => ({ tabs: s.tabs.map(persistedTab), activeTabId: s.activeTabId }),
      merge: (persisted, current) => {
        const p = (persisted ?? {}) as Partial<
          Pick<WorkspaceState, "tabs" | "activeTabId">
        >;
        const tabs = p.tabs && p.tabs.length > 0 ? p.tabs.map(persistedTab) : current.tabs;
        const activeTabId =
          p.activeTabId && tabs.some((t) => t.id === p.activeTabId)
            ? p.activeTabId
            : (tabs[0]?.id ?? null);
        return { ...current, tabs, activeTabId };
      },
    }
  )
);
