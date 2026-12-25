import { useEffect } from "react";
import { ActivityBar } from "./ActivityBar";
import { CommandPalette } from "./CommandPalette";
import { Inspector } from "./Inspector";
import { Sidebar } from "./Sidebar";
import { StatusBar } from "./StatusBar";
import { TitleBar } from "./TitleBar";
import { WorkspaceTabs } from "./WorkspaceTabs";
import { useTheme } from "@/components/theme/ThemeProvider";
import { anyModalOpen } from "@/components/ui/Modal";
import { useLayout } from "@/store/layout";
import { usePrefs } from "@/store/prefs";
import { nextQueryTitle, useWorkspace } from "@/store/workspace";

export function AppShell() {
  const sidebarVisible = useLayout((s) => s.sidebarVisible);
  const inspectorVisible = useLayout((s) => s.inspectorVisible);
  const editorFontSize = usePrefs((s) => s.editorFontSize);
  useEffect(() => {
    document.documentElement.style.setProperty("--editor-font-size", `${editorFontSize}px`);
  }, [editorFontSize]);
  const { toggle: toggleTheme } = useTheme();

  // Global shortcuts advertised on the Welcome page / Settings: ⌘T new query,
  // ⌘W close tab, ⌘B toggle sidebar, ⌘/ theme, ⌘⇧F format SQL. ⌘K lives in
  // CommandPalette; ⌘↵ / ⌘F are CodeMirror-level bindings.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey) || e.altKey) return;
      // A dialog or the palette owns the keyboard: ⌘W here means "close the
      // overlay", not "close the tab hiding behind it".
      if (anyModalOpen() || useLayout.getState().paletteOpen) return;
      const k = e.key.toLowerCase();
      if (k === "t" && !e.shiftKey) {
        e.preventDefault();
        useWorkspace.getState().openTab({
          id: `query:${crypto.randomUUID()}`,
          kind: "query",
          title: nextQueryTitle(),
        });
      } else if (k === "w" && !e.shiftKey) {
        e.preventDefault();
        const ws = useWorkspace.getState();
        if (ws.activeTabId) ws.closeTab(ws.activeTabId);
      } else if (k === "b" && !e.shiftKey) {
        e.preventDefault();
        useLayout.getState().toggleSidebar();
      } else if (e.key === "/") {
        // CodeMirror binds Mod-/ to toggle-comment and lets the event bubble;
        // inside any editable surface this must stay a comment toggle, not a
        // theme flip.
        const el = document.activeElement as HTMLElement | null;
        if (el?.closest(".cm-editor, input, textarea, [contenteditable]")) {
          return;
        }
        e.preventDefault();
        toggleTheme();
      } else if (k === "f" && e.shiftKey) {
        e.preventDefault();
        window.dispatchEvent(new Event("format-sql"));
      } else if (!e.shiftKey && /^[1-9]$/.test(e.key)) {
        const ws = useWorkspace.getState();
        if (ws.tabs.length > 0) {
          e.preventDefault();
          const idx = e.key === "9" ? ws.tabs.length - 1 : Number(e.key) - 1;
          const target = ws.tabs[Math.min(idx, ws.tabs.length - 1)];
          if (target) ws.setActive(target.id);
        }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [toggleTheme]);

  return (
    <div className="flex h-full w-full select-none flex-col bg-background text-foreground">
      <TitleBar />
      <div className="flex min-h-0 flex-1">
        <ActivityBar />
        {sidebarVisible && <Sidebar />}
        <WorkspaceTabs />
        {inspectorVisible && <Inspector />}
      </div>
      <StatusBar />
      <CommandPalette />
    </div>
  );
}
