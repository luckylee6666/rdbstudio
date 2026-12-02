import { useCallback, useEffect, useRef, useState } from "react";
import { Database, Play, RefreshCw, TableProperties } from "lucide-react";
import type { WorkspaceTab } from "@/types";
import { api, type QueryResult } from "@/lib/api";
import { DataGrid } from "@/components/grid/DataGrid";
import { Button } from "@/components/ui/Button";
import { useT } from "@/store/i18n";

const BROWSE_QUERIES = [
  ["databases", "SHOW DATABASES", Database],
  ["devices", "SHOW DEVICES", TableProperties],
  ["timeseries", "SHOW TIMESERIES", RefreshCw],
] as const;

/** A deliberately small, read-only IoTDB workspace for the native RPC driver. */
export function IoTDBView({ tab }: { tab: WorkspaceTab }) {
  const t = useT();
  const [sql, setSql] = useState("SHOW DATABASES");
  const [result, setResult] = useState<QueryResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [running, setRunning] = useState(false);
  const generation = useRef(0);
  useEffect(() => {
    setResult(null);
    setError(null);
    setRunning(false);
    return () => { generation.current += 1; };
  }, [tab.connectionId]);

  const run = useCallback(async (next = sql) => {
    if (!tab.connectionId || !next.trim() || running) return;
    const request = ++generation.current;
    setRunning(true);
    setError(null);
    try {
      const response = await api.iotdbQuery(tab.connectionId, next);
      if (request === generation.current) setResult(response);
    } catch (cause) {
      if (request === generation.current) {
        setError(String(cause));
        setResult(null);
      }
    } finally {
      if (request === generation.current) setRunning(false);
    }
  }, [running, sql, tab.connectionId]);

  return <div className="flex h-full min-h-0 flex-col bg-background">
    <header className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border/70 bg-surface/30 px-3 py-2">
      <div className="mr-2 min-w-0"><h2 className="text-sm font-semibold">IoTDB</h2><p className="text-[11px] text-muted-foreground">{t("iotdb.read_only")}</p></div>
      {BROWSE_QUERIES.map(([key, statement, Icon]) => <Button key={key} size="sm" disabled={running} onClick={() => { setSql(statement); void run(statement); }}>
        <Icon className="h-3.5 w-3.5" />{t(`iotdb.browse.${key}`)}
      </Button>)}
    </header>
    <div className="shrink-0 border-b border-border/70 p-3">
      <label className="sr-only" htmlFor="iotdb-sql">{t("iotdb.sql")}</label>
      <textarea id="iotdb-sql" value={sql} spellCheck={false} onChange={event => setSql(event.target.value)} onKeyDown={event => {
        if ((event.metaKey || event.ctrlKey) && event.key === "Enter") { event.preventDefault(); void run(); }
      }} className="h-24 w-full resize-y rounded-md border border-border bg-surface p-2 font-mono text-xs outline-none focus:border-brand focus:ring-2 focus:ring-ring/30" />
      <div className="mt-2 flex items-center gap-2"><Button variant="primary" size="sm" disabled={running || !sql.trim()} onClick={() => void run()}><Play className="h-3.5 w-3.5" />{running ? t("common.running") : t("iotdb.run")}</Button><span className="text-[11px] text-muted-foreground">{t("iotdb.run_hint")}</span></div>
    </div>
    <main className="relative min-h-0 flex-1">
      {error ? <div role="alert" className="m-3 rounded-md border border-danger/40 bg-danger/10 p-3 text-sm text-danger"><p className="font-medium">{t("iotdb.error")}</p><p className="mt-1 break-words font-mono text-xs">{error}</p></div>
        : result ? result.columns.length ? <><DataGrid columns={result.columns} rows={result.rows} emptyMessage={t("iotdb.empty")} />{result.truncated && <p className="absolute bottom-3 right-3 rounded bg-warning/15 px-2 py-1 text-xs text-warning">{t("iotdb.truncated")}</p>}</>
          : <div className="flex h-full items-center justify-center text-sm text-muted-foreground">{t("iotdb.no_result")}</div>
        : <div className="flex h-full items-center justify-center text-center text-sm text-muted-foreground"><div><Database className="mx-auto mb-2 h-7 w-7 text-brand/70" /><p>{t("iotdb.empty_state")}</p></div></div>}
    </main>
  </div>;
}
