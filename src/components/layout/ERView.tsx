import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  ArrowDownUp,
  ArrowLeftRight,
  FileDown,
  Loader2,
  RefreshCw,
  RotateCcw,
  Search,
  X,
} from "lucide-react";
import type { TableDescription, WorkspaceTab } from "@/types";
import { api } from "@/lib/api";
import { saveTextFile } from "@/lib/csv";
import {
  buildErSvg,
  ERDiagram,
  saveErPositions,
  type ErPositions,
} from "@/components/er/ERDiagram";
import { useTheme } from "@/components/theme/ThemeProvider";
import { useWorkspace } from "@/store/workspace";
import { toast } from "@/store/toasts";
import { useT } from "@/store/i18n";

export function ERView({ tab }: { tab: WorkspaceTab }) {
  const connectionId = tab.connectionId!;
  const schema = tab.schema;
  const layoutKey = `${connectionId}:${schema ?? "main"}`;
  const [tables, setTables] = useState<TableDescription[]>([]);
  // Total tables in the schema, so a capped diagram can say what it left out.
  const [totalTables, setTotalTables] = useState<number | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [positions, setPositions] = useState<ErPositions>({});
  const [resetVersion, setResetVersion] = useState(0);
  const [direction, setDirection] = useState<"LR" | "TB">("LR");
  const [filterText, setFilterText] = useState("");
  const { theme } = useTheme();
  const openTab = useWorkspace((s) => s.openTab);
  const t = useT();
  const loadGeneration = useRef(0);

  const ER_LIMIT = 80;

  const load = useCallback(async () => {
    const generation = ++loadGeneration.current;
    setLoading(true);
    setError(null);
    try {
      const [entries, described] = await Promise.all([
        api.listTables(connectionId, schema),
        api.describeSchema(connectionId, schema, ER_LIMIT),
      ]);
      if (generation !== loadGeneration.current) return;
      setTotalTables(entries.filter((e) => e.kind === "table").length);
      setTables(described);
    } catch (e) {
      if (generation === loadGeneration.current) setError(String(e));
    } finally {
      if (generation === loadGeneration.current) setLoading(false);
    }
  }, [connectionId, schema]);

  useEffect(() => {
    void load();
    return () => { loadGeneration.current += 1; };
  }, [load]);

  const visibleTables = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    if (!q) return tables;
    return tables.filter(
      (tbl) =>
        tbl.name.toLowerCase().includes(q) ||
        tbl.columns.some((c) => c.name.toLowerCase().includes(q))
    );
  }, [tables, filterText]);

  const fkCount = visibleTables.reduce((n, t) => n + t.foreign_keys.length, 0);

  const resetLayout = () => {
    saveErPositions(layoutKey, {});
    setResetVersion((v) => v + 1);
  };

  const toggleDirection = () => {
    saveErPositions(layoutKey, {});
    setDirection((d) => (d === "LR" ? "TB" : "LR"));
    setResetVersion((v) => v + 1);
  };

  const handleOpenTable = useCallback(
    (tableName: string) => {
      openTab({
        id: `data:${connectionId}:${schema ?? ""}:${tableName}`,
        kind: "table-data",
        title: tableName,
        subtitle: schema,
        connectionId,
        schema,
        table: tableName,
      });
    },
    [connectionId, schema, openTab]
  );

  const exportSvg = async () => {
    try {
      const svg = buildErSvg(visibleTables, positions, theme, direction);
      const savedPath = await saveTextFile(
        `${schema ?? "schema"}-er.svg`,
        svg,
        "svg"
      );
      if (savedPath) {
        toast.success(t("er.export_svg_done"), savedPath);
      }
    } catch (e) {
      toast.error(t("er.err"), String(e));
    }
  };

  return (
    <div className="flex h-full flex-col">
      <div className="flex min-h-10 shrink-0 flex-wrap items-center gap-x-3 gap-y-1 border-b border-border/70 bg-surface/30 px-3 py-1.5 text-[11.5px] text-muted-foreground">
        <span className="min-w-0 basis-full truncate text-foreground/90" title={schema ? `${tab.title} · ${schema}` : tab.title}>
          {tab.title}
          {schema ? ` · ${schema}` : ""}
        </span>
        {loading && <Loader2 className="h-3 w-3 animate-spin" />}
        <span>·</span>
        <span>{t("er.tables", { n: visibleTables.length })}</span>
        {totalTables != null && totalTables > tables.length && (
          <span
            className="rounded bg-warning/20 px-1.5 py-0.5 text-[10.5px] text-warning"
            title={t("er.truncated.title", {
              shown: tables.length,
              total: totalTables,
            })}
          >
            {t("er.truncated", { shown: tables.length, total: totalTables })}
          </span>
        )}
        <span>·</span>
        <span>{t("er.relationships", { n: fkCount })}</span>
        <div className="flex-1" />
        <div className="flex h-7 w-40 items-center gap-1 rounded-md border border-border/70 bg-surface px-2">
          <Search className="h-3 w-3 shrink-0 text-muted-foreground" />
          <input
            value={filterText}
            onChange={(e) => setFilterText(e.target.value)}
            placeholder={t("er.filter.placeholder")}
            className="min-w-0 flex-1 border-0 bg-transparent text-[11.5px] text-foreground outline-none placeholder:text-muted-foreground/60"
          />
          {filterText && (
            <button
              type="button"
              onClick={() => setFilterText("")}
              className="grid h-4 w-4 shrink-0 place-items-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <X className="h-3 w-3" />
            </button>
          )}
        </div>
        <button
          onClick={toggleDirection}
          disabled={visibleTables.length === 0}
          title={t("er.direction")}
          className="flex h-7 shrink-0 items-center gap-1 whitespace-nowrap rounded px-1.5 hover:bg-accent hover:text-foreground disabled:opacity-40"
        >
          {direction === "LR" ? (
            <ArrowLeftRight className="h-3 w-3" />
          ) : (
            <ArrowDownUp className="h-3 w-3" />
          )}
          <span>{direction}</span>
        </button>
        <button
          onClick={resetLayout}
          disabled={visibleTables.length === 0}
          className="flex h-7 shrink-0 items-center gap-1 whitespace-nowrap rounded px-1.5 hover:bg-accent hover:text-foreground disabled:opacity-40"
        >
          <RotateCcw className="h-3 w-3" />
          {t("er.reset_layout")}
        </button>
        <button
          onClick={() => void exportSvg()}
          disabled={visibleTables.length === 0}
          className="flex h-7 shrink-0 items-center gap-1 whitespace-nowrap rounded px-1.5 hover:bg-accent hover:text-foreground disabled:opacity-40"
        >
          <FileDown className="h-3 w-3" />
          {t("er.export_svg")}
        </button>
        <button
          onClick={() => void load()}
          disabled={loading}
          className="flex h-7 shrink-0 items-center gap-1 whitespace-nowrap rounded px-1.5 hover:bg-accent hover:text-foreground disabled:opacity-40"
        >
          <RefreshCw className="h-3 w-3" />
          {t("common.refresh")}
        </button>
      </div>
      <div className="min-h-0 flex-1">
        {error ? (
          <div className="flex h-full items-start justify-center p-6">
            <div className="max-w-lg rounded-lg border border-danger/40 bg-danger/10 p-4 text-[12.5px]">
              <div className="mb-1 flex items-center gap-2 font-medium text-danger">
                <AlertTriangle className="h-4 w-4" />
                {t("er.err")}
              </div>
              <pre className="whitespace-pre-wrap break-words font-mono text-[12px] text-foreground/90">
                {error}
              </pre>
            </div>
          </div>
        ) : loading && tables.length === 0 ? (
          <div className="flex h-full items-center justify-center gap-2 text-[12.5px] text-muted-foreground">
            <Loader2 className="h-4 w-4 animate-spin" />
            {t("er.loading")}
          </div>
        ) : tables.length === 0 ? (
          <div className="flex h-full items-center justify-center text-[12.5px] text-muted-foreground">
            {t("er.empty")}
          </div>
        ) : (
          <ERDiagram
            tables={visibleTables}
            layoutKey={filterText.trim() ? undefined : layoutKey}
            layoutResetVersion={resetVersion}
            direction={direction}
            onPositionsChange={setPositions}
            onOpenTable={handleOpenTable}
          />
        )}
      </div>
    </div>
  );
}
