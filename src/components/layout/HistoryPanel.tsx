import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  Clipboard,
  Loader2,
  RefreshCw,
  Search,
  Trash2,
} from "lucide-react";
import { api, type HistoryEntry } from "@/lib/api";
import { cn } from "@/lib/cn";
import { copyText } from "@/lib/clipboard";
import { useWorkspace } from "@/store/workspace";
import { useConnections } from "@/store/connections";
import { toast } from "@/store/toasts";
import { useT } from "@/store/i18n";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";

export function HistoryPanel() {
  const [entries, setEntries] = useState<HistoryEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [q, setQ] = useState("");
  const [statusFilter, setStatusFilter] = useState<"all" | "ok" | "error">("all");
  const [connFilter, setConnFilter] = useState<string>("");
  const [confirmOpen, setConfirmOpen] = useState(false);
  const mountedRef = useRef(true);
  const openTab = useWorkspace((s) => s.openTab);
  const connections = useConnections((s) => s.list);
  const t = useT();

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const es = await api.listHistory(200);
      if (mountedRef.current) setEntries(es);
    } catch (e: unknown) {
      if (mountedRef.current) toast.error(t("history.load_failed"), String(e));
    } finally {
      if (mountedRef.current) setLoading(false);
    }
  }, [t]);

  useEffect(() => {
    mountedRef.current = true;
    void load();
    const onUpdated = () => void load();
    window.addEventListener("history-updated", onUpdated);
    return () => {
      mountedRef.current = false;
      window.removeEventListener("history-updated", onUpdated);
    };
  }, [load]);

  const filtered = useMemo(() => {
    const needle = q.trim().toLowerCase();
    return entries.filter((e) => {
      if (statusFilter === "ok" && e.error) return false;
      if (statusFilter === "error" && !e.error) return false;
      if (connFilter && e.connection_id !== connFilter) return false;
      if (!needle) return true;
      return (
        e.sql.toLowerCase().includes(needle) ||
        (e.error ?? "").toLowerCase().includes(needle)
      );
    });
  }, [entries, q, statusFilter, connFilter]);

  const onOpen = (e: HistoryEntry) => {
    const id = `query:hist:${e.id}`;
    // Prime BEFORE openTab (a fresh tab reads sessionStorage in its mount
    // initializer), then also dispatch for an already-open tab that won't
    // remount.
    sessionStorage.setItem(`rdb:sql:${id}`, e.sql);
    openTab({
      id,
      kind: "query",
      title: "Query",
      subtitle: timeAgo(e.at),
      connectionId: e.connection_id,
    });
    window.dispatchEvent(
      new CustomEvent("set-editor-sql", { detail: { tabId: id, sql: e.sql } })
    );
  };

  const doClear = async () => {
    try {
      await api.clearHistory();
      setEntries([]);
    } catch (e: unknown) {
      toast.error(t("settings.history.failed"), String(e));
    }
  };

  return (
    <div className="flex h-full flex-col">
      <div className="flex items-center justify-between px-3 pb-2 pt-3">
        <div className="text-[11px] font-semibold uppercase tracking-wider text-muted-foreground">
          {t("sidebar.history")}
        </div>
        <div className="flex items-center gap-0.5">
          <button
            onClick={() => void load()}
            title={t("common.refresh")}
            className="grid h-6 w-6 place-items-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <RefreshCw className="h-3.5 w-3.5" />
          </button>
          <button
            onClick={() => setConfirmOpen(true)}
            title={t("sidebar.clear")}
            className="grid h-6 w-6 place-items-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <Trash2 className="h-3.5 w-3.5" />
          </button>
        </div>
      </div>
      <div className="space-y-1.5 px-2 pb-2">
        <div className="flex h-7 items-center gap-1.5 rounded-md border border-border/70 bg-surface px-2 text-[12px]">
          <Search className="h-3 w-3 text-muted-foreground" />
          <input
            value={q}
            onChange={(e) => setQ(e.target.value)}
            placeholder={t("common.filter")}
            className="min-w-0 flex-1 border-0 bg-transparent outline-none placeholder:text-muted-foreground/60"
          />
        </div>
        <div className="flex items-center gap-1">
          <div className="flex items-center gap-0.5 rounded-md bg-surface-muted p-0.5 text-[10.5px]">
            {(
              [
                ["all", t("history.filter.all")],
                ["ok", t("history.filter.ok")],
                ["error", t("history.filter.error")],
              ] as const
            ).map(([id, label]) => (
              <button
                key={id}
                type="button"
                onClick={() => setStatusFilter(id)}
                className={cn(
                  "rounded px-1.5 py-0.5 transition-colors",
                  statusFilter === id
                    ? "bg-surface font-medium text-foreground shadow-soft"
                    : "text-muted-foreground hover:text-foreground"
                )}
              >
                {label}
              </button>
            ))}
          </div>
          {connections.length > 1 && (
            <select
              value={connFilter}
              onChange={(e) => setConnFilter(e.target.value)}
              className="h-6 min-w-0 flex-1 truncate rounded-md border border-border/70 bg-surface px-1.5 text-[10.5px] text-foreground outline-none focus:border-brand/60"
            >
              <option value="">{t("history.all_connections")}</option>
              {connections.map((c) => (
                <option key={c.id} value={c.id}>
                  {c.name}
                </option>
              ))}
            </select>
          )}
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        {loading ? (
          <div className="flex items-center justify-center gap-1.5 py-6 text-[12px] text-muted-foreground">
            <Loader2 className="h-3 w-3 animate-spin" />
            {t("common.loading")}
          </div>
        ) : filtered.length === 0 ? (
          <div className="px-4 py-6 text-center text-[12px] text-muted-foreground">
            {entries.length === 0 ? t("sidebar.history.empty") : t("sidebar.history.no_matches")}
          </div>
        ) : (
          <ul className="space-y-0.5 px-2 pb-3">
            {filtered.map((e) => {
              const conn = connections.find((c) => c.id === e.connection_id);
              return (
                <li key={e.id}>
                  <button
                    onDoubleClick={() => onOpen(e)}
                    onClick={() => onOpen(e)}
                    className={cn(
                      "group flex w-full flex-col gap-1 rounded-md border border-transparent px-2 py-1.5 text-left hover:border-border/60 hover:bg-accent/40"
                    )}
                  >
                    <div className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
                      {e.error ? (
                        <AlertTriangle className="h-3 w-3 text-danger" />
                      ) : (
                        <CheckCircle2 className="h-3 w-3 text-success" />
                      )}
                      <span className="truncate font-medium text-foreground/90">
                        {conn?.name ?? e.connection_id.slice(0, 8)}
                      </span>
                      <span className="ml-auto tabular-nums">
                        {e.elapsed_ms}ms
                      </span>
                      <span
                        role="button"
                        tabIndex={0}
                        title={t("common.copy")}
                        onClick={(ev) => {
                          ev.stopPropagation();
                          void copyText(e.sql).then((ok) => {
                            if (ok) toast.success(t("common.copied"));
                          });
                        }}
                        onKeyDown={(ev) => {
                          if (ev.key === "Enter" || ev.key === " ") {
                            ev.preventDefault();
                            ev.stopPropagation();
                            void copyText(e.sql);
                          }
                        }}
                        className="grid h-4 w-4 place-items-center rounded opacity-0 hover:bg-accent hover:text-foreground group-hover:opacity-100"
                      >
                        <Clipboard className="h-2.5 w-2.5" />
                      </span>
                    </div>
                    <pre className="max-h-12 overflow-hidden whitespace-pre-wrap break-words font-mono text-[11.5px] leading-[1.35] text-foreground/85 line-clamp-2">
                      {e.sql.trim()}
                    </pre>
                    <div className="flex items-center justify-between text-[10.5px] text-muted-foreground">
                      <span>
                        {e.row_count != null
                          ? t("query.result.rows", { n: e.row_count })
                          : e.rows_affected != null
                          ? t("query.result.affected", { n: e.rows_affected })
                          : ""}
                      </span>
                      <span>{timeAgo(e.at, t)}</span>
                    </div>
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      <ConfirmDialog
        open={confirmOpen}
        title={t("sidebar.clear")}
        message={t("confirm.clear_history")}
        confirmLabel={t("sidebar.clear")}
        cancelLabel={t("common.cancel")}
        danger
        onConfirm={() => void doClear()}
        onClose={() => setConfirmOpen(false)}
      />
    </div>
  );
}

// With `t` the output is localized for display; without it (tab subtitles that
// get persisted as workspace data) it stays in compact English.
function timeAgo(
  rfc3339: string,
  t?: (key: string, params?: Record<string, string | number>) => string
) {
  const now = Date.now();
  const ts = Date.parse(rfc3339);
  if (isNaN(ts)) return rfc3339;
  const s = Math.max(0, Math.floor((now - ts) / 1000));
  if (s < 60) return t ? t("time.ago.seconds", { n: s }) : `${s}s ago`;
  if (s < 3600) {
    const m = Math.floor(s / 60);
    return t ? t("time.ago.minutes", { n: m }) : `${m}m ago`;
  }
  if (s < 86400) {
    const h = Math.floor(s / 3600);
    return t ? t("time.ago.hours", { n: h }) : `${h}h ago`;
  }
  const d = Math.floor(s / 86400);
  return t ? t("time.ago.days", { n: d }) : `${d}d ago`;
}
