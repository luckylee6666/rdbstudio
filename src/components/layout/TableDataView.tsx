import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  Check,
  ChevronLeft,
  ChevronRight,
  FileText,
  Filter as FilterIcon,
  Plus,
  RefreshCw,
  Table2,
  Undo2,
} from "lucide-react";
import type {
  ColumnInfo,
  Edit,
  EditBatch,
  Filter,
  FilterLogic,
  OrderBy,
  TableQuery,
  WorkspaceTab,
} from "@/types";
import { ResultAnalysisButton } from "@/components/analysis/ResultAnalysisButton";
import { api } from "@/lib/api";
import {
  TableDataGrid,
  type GridRow,
} from "@/components/data/TableDataGrid";
import { RowFormEditor, isBinaryType } from "@/components/data/RowFormEditor";
import { FilterBuilder } from "@/components/data/FilterBuilder";
import { Modal } from "@/components/ui/Modal";
import { Button } from "@/components/ui/Button";
import { cn } from "@/lib/cn";
import { useConnections } from "@/store/connections";
import { useWorkspace } from "@/store/workspace";
import { useT } from "@/store/i18n";
import { toast } from "@/store/toasts";
import { usePrefs } from "@/store/prefs";


type Pending =
  | { kind: "update"; rowKey: string; pk: Record<string, unknown>; set: Record<string, unknown> }
  | { kind: "insert"; rowKey: string; values: Record<string, unknown> }
  | { kind: "delete"; rowKey: string; pk: Record<string, unknown> };

export function rowKeyOf(
  pkCols: ColumnInfo[],
  _rowIndex: number,
  values: unknown[],
  columns: ColumnInfo[]
) {
  // Content-based identity so sort/page/filter remaps don't pin pending
  // edits to the visual slot they were made in. Duplicate rows share a
  // key — the backend already rejects multi-row WHERE matches.
  if (pkCols.length === 0) {
    return `row:${values.map((v) => JSON.stringify(v ?? null)).join("|")}`;
  }
  return pkCols
    .map((pk) => {
      const idx = columns.findIndex((c) => c.name === pk.name);
      return `${pk.name}=${JSON.stringify(values[idx] ?? null)}`;
    })
    .join("|");
}

/** Duplicate no-PK rows cannot be addressed safely by the backend's all-column WHERE. */
export function duplicateNoPkRowKeys(rows: unknown[][]): Set<string> {
  const counts = new Map<string, number>();
  for (const values of rows) {
    const key = rowKeyOf([], 0, values, []);
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  return new Set([...counts].filter(([, count]) => count > 1).map(([key]) => key));
}

export function TableDataView({ tab }: { tab: WorkspaceTab }) {
  const identity = `${tab.connectionId ?? ""}\u0000${tab.schema ?? ""}\u0000${
    tab.table ?? tab.title
  }`;
  return <TableDataViewContent key={identity} tab={tab} />;
}

function TableDataViewContent({ tab }: { tab: WorkspaceTab }) {
  const connectionId = tab.connectionId!;
  const schema = tab.schema;
  const table = tab.table ?? tab.title;
  const connection = useConnections((s) =>
    s.list.find((c) => c.id === connectionId)
  );
  const driver = connection?.driver;
  const branchTables = useConnections((s) => {
    const b = s.branches[connectionId];
    if (!b?.tables) return undefined;
    const key = schema ?? (driver === "sqlite" ? "main" : undefined);
    return key ? b.tables[key] : Object.values(b.tables).flat();
  });
  const isView =
    tab.subtitle === "View" ||
    branchTables?.some((e) => e.name === table && e.kind === "view") === true;
  const readOnly = !!connection?.read_only;

  const [columns, setColumns] = useState<ColumnInfo[]>([]);
  const [rows, setRows] = useState<unknown[][]>([]);
  const [rowCount, setRowCount] = useState<number | null>(null);
  const [countRevision, setCountRevision] = useState(0);
  const [page, setPage] = useState(0);
  const [order, setOrder] = useState<OrderBy | undefined>();
  const [filters, setFilters] = useState<Filter[]>(tab.initialFilters ?? []);
  const [filterLogic, setFilterLogic] = useState<FilterLogic>("and");
  const [whereRaw, setWhereRaw] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [elapsed, setElapsed] = useState<number | null>(null);

  const [formView, setFormView] = useState(false);
  const pageSize = usePrefs((s) => s.gridPageSize);
  const [formRowKey, setFormRowKey] = useState<string | null>(null);
  const [pending, setPending] = useState<Map<string, Pending>>(new Map());
  const [showFilter, setShowFilter] = useState(false);
  const [preview, setPreview] = useState<string[] | null>(null);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [applying, setApplying] = useState(false);
  const [applyError, setApplyError] = useState<string | null>(null);
  const t = useT();

  const pkCols = useMemo(() => columns.filter((c) => c.is_primary_key), [columns]);
  const openTab = useWorkspace((s) => s.openTab);
  const loadGen = useRef(0);
  const viewIdentity = `${connectionId}\u0000${schema ?? ""}\u0000${table}`;
  const mountedViewRef = useRef(viewIdentity);
  const loadedColumnsForRef = useRef<string | null>(null);

  // The workspace normally remounts on tab changes. Keep a second boundary
  // here so any future reuse cannot carry filters or pending edits to a
  // different table before its new metadata arrives.
  useEffect(() => {
    if (mountedViewRef.current === viewIdentity) return;
    mountedViewRef.current = viewIdentity;
    loadedColumnsForRef.current = null;
    loadGen.current += 1;
    setColumns([]);
    setRows([]);
    setRowCount(null);
    setPage(0);
    setOrder(undefined);
    setFilters(tab.initialFilters ?? []);
    setFilterLogic("and");
    setWhereRaw("");
    setPending(new Map());
    setPreview(null);
    setPreviewOpen(false);
    setApplyError(null);
  }, [viewIdentity, tab.initialFilters]);

  // Single-column foreign keys, keyed by local column name — powers the
  // "jump to referenced row" affordance in the grid. Best-effort metadata.
  const [fkByCol, setFkByCol] = useState<
    Record<string, { table: string; schema?: string | null; column: string }>
  >({});
  useEffect(() => {
    let cancelled = false;
    setFkByCol({});
    api
      .describeTable(connectionId, table, schema)
      .then((d) => {
        if (cancelled) return;
        const map: Record<
          string,
          { table: string; schema?: string | null; column: string }
        > = {};
        for (const fk of d.foreign_keys) {
          if (fk.columns.length === 1 && fk.referenced_columns.length === 1) {
            map[fk.columns[0]] = {
              table: fk.referenced_table,
              schema: fk.referenced_schema,
              column: fk.referenced_columns[0],
            };
          }
        }
        setFkByCol(map);
      })
      .catch(() => {
        /* FK jump is an extra affordance, not a load requirement */
      });
    return () => {
      cancelled = true;
    };
  }, [connectionId, schema, table]);

  const onFkJump = useCallback(
    (colName: string, value: unknown) => {
      const fk = fkByCol[colName];
      if (!fk || value == null) return;
      const refSchema = fk.schema ?? schema;
      const val = String(value);
      openTab({
        id: `data:${connectionId}:${refSchema ?? ""}:${fk.table}:fk:${fk.column}=${val}`,
        kind: "table-data",
        title: fk.table,
        subtitle: `${fk.column} = ${val}`,
        connectionId,
        schema: refSchema ?? undefined,
        table: fk.table,
        initialFilters: [{ column: fk.column, op: "eq", value: val }],
      });
    },
    [fkByCol, connectionId, schema, openTab]
  );
  // Row identity columns: PK if present, else fall back to every column.
  const identCols = pkCols.length > 0 ? pkCols : columns;
  const editable = columns.length > 0 && !readOnly && !isView;
  const hasPk = pkCols.length > 0;

  useEffect(() => {
    useWorkspace.getState().setTabDirty(tab.id, pending.size > 0);
    return () => {
      useWorkspace.getState().setTabDirty(tab.id, false);
    };
  }, [tab.id, pending.size]);

  const makeQuery = useCallback(
    (offset: number): TableQuery => ({
      schema,
      table,
      limit: pageSize,
      offset,
      order_by: order,
      filters,
      ...(filterLogic === "or" ? { filter_logic: "or" } : {}),
      where_raw: whereRaw || undefined,
    }),
    [schema, table, order, filters, filterLogic, whereRaw, pageSize]
  );

  const load = useCallback(
    async (nextPage: number, forceCols = false) => {
      const gen = ++loadGen.current;
      setLoading(true);
      setError(null);
      try {
        const needCols =
          forceCols ||
          columns.length === 0 ||
          loadedColumnsForRef.current !== viewIdentity;
        const [pkInfo, result] = await Promise.all([
          needCols
            ? api
                .listColumns(connectionId, table, schema)
                .catch((e) => {
                  // Column metadata is non-fatal — the grid still works with
                  // just what the SELECT returned, but warn the user that
                  // PK/nullable hints are missing.
                  toast.error(
                    t("table.err.columns_meta"),
                    String(e)
                  );
                  return [] as ColumnInfo[];
                })
            : Promise.resolve([] as ColumnInfo[]),
          api.fetchTableData(connectionId, makeQuery(nextPage * pageSize)),
        ]);
        if (loadGen.current !== gen) return;
        // The grid MUST use the columns that came back with SELECT * so the
        // positional mapping of row values stays in sync. Enrich with PK / nullable
        // metadata from list_columns where names match.
        const shapeChanged =
          columns.length !== result.columns.length ||
          result.columns.some((column, index) => column.name !== columns[index]?.name);
        if (needCols || shapeChanged) {
          const metadata = needCols ? pkInfo : columns;
          const merged: ColumnInfo[] = result.columns.map((rc) => {
            const meta = metadata.find((p) => p.name === rc.name);
            return {
              name: rc.name,
              data_type: meta?.data_type ?? rc.data_type,
              nullable: meta?.nullable ?? true,
              is_primary_key: meta?.is_primary_key ?? false,
              default_value: meta?.default_value ?? null,
            };
          });
          setColumns(merged);
          loadedColumnsForRef.current = viewIdentity;
        }
        setRows(result.rows);
        setElapsed(result.elapsed_ms);
        setPage(nextPage);
      } catch (e) {
        if (loadGen.current !== gen) return;
        setError(String(e));
      } finally {
        if (loadGen.current === gen) setLoading(false);
      }
    },
    [connectionId, table, schema, columns, makeQuery, viewIdentity, pageSize]
  );

  const hardRefresh = useCallback(() => {
    setCountRevision((revision) => revision + 1);
    void load(page, true);
  }, [load, page]);

  // Counting may scan the entire table. Keep it independent from page loading
  // and reuse it across page/sort changes; filters, explicit refresh and writes
  // invalidate it. Ignore results from superseded filters or unmounted views.
  const filterKey = JSON.stringify(filters);
  useEffect(() => {
    let current = true;
    setRowCount(null);
    void api.countTableRows(connectionId, {
      schema, table, filters: JSON.parse(filterKey) as Filter[],
      ...(filterLogic === "or" ? { filter_logic: "or" } : {}),
      where_raw: whereRaw || undefined, limit: 1, offset: 0,
    }).then((total) => {
      if (current) setRowCount(total);
    }).catch((e) => {
      if (current) toast.error(t("table.err.count"), String(e));
    });
    return () => { current = false; };
    // The translated toast does not change the database count identity.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connectionId, schema, table, filterKey, filterLogic, whereRaw, countRevision]);

  useEffect(() => {
    void load(0);
    return () => { loadGen.current += 1; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connectionId, table, schema, order, filterKey, filterLogic, whereRaw, pageSize]);

  const gridRows: GridRow[] = useMemo(() => {
    const ambiguousNoPk = pkCols.length === 0 ? duplicateNoPkRowKeys(rows) : new Set<string>();
    const base: GridRow[] = rows.map((vals, idx) => {
      const key = rowKeyOf(pkCols, idx, vals, columns);
      const rowEditable = !ambiguousNoPk.has(key);
      const formKey = rowEditable ? key : `${key}#${idx}`;
      const pend = pending.get(key);
      if (pend?.kind === "delete") {
        return {
          key,
          values: vals,
          kind: "existing",
          deleted: true,
          originalValues: vals,
          editable: rowEditable,
          formKey,
        };
      }
      if (pend?.kind === "update") {
        const edited = vals.slice();
        const dirty = new Set<number>();
        for (const [col, v] of Object.entries(pend.set)) {
          const i = columns.findIndex((c) => c.name === col);
          if (i >= 0) {
            edited[i] = v;
            dirty.add(i);
          }
        }
        return {
          key,
          values: edited,
          kind: "existing",
          dirtyCols: dirty,
          originalValues: vals,
          editable: rowEditable,
          formKey,
        };
      }
      return { key, formKey, values: vals, kind: "existing", originalValues: vals, editable: rowEditable };
    });

    // Prepend inserts so they're visible without scrolling
    const inserts: GridRow[] = [];
    for (const p of pending.values()) {
      if (p.kind !== "insert") continue;
      const vals = columns.map((c) => (p.values[c.name] ?? null) as unknown);
      inserts.push({
        key: p.rowKey,
        values: vals,
        kind: "insert",
        dirtyCols: new Set(columns.map((_, i) => i)),
        formKey: p.rowKey,
      });
    }
    return [...inserts, ...base];
  }, [rows, columns, pending, pkCols]);

  const onSortClick = (col: string) => {
    setOrder((o) => {
      if (!o || o.column !== col) return { column: col, direction: "asc" };
      if (o.direction === "asc") return { column: col, direction: "desc" };
      return undefined;
    });
  };

  const applyFilter = (next: Filter[], nextRaw: string, nextLogic?: FilterLogic) => {
    setFilters(next);
    setWhereRaw(nextRaw);
    if (nextLogic) setFilterLogic(nextLogic);
  };

  const onQuickFilter = (
    column: string,
    op: "eq" | "neq" | "is_null" | "not_null",
    value?: string
  ) => {
    setWhereRaw("");
    setFilters((prev) => [...prev, { column, op, value }]);
    setShowFilter(true);
  };

  const onDuplicateRow = (values: unknown[]) => {
    if (!editable) return;
    const key = `insert:${crypto.randomUUID()}`;
    const singleIntPk =
      pkCols.length === 1 && /int|serial/i.test(pkCols[0].data_type)
        ? pkCols[0].name
        : null;
    const cloned: Record<string, unknown> = {};
    columns.forEach((col, idx) => {
      if (singleIntPk && col.name === singleIntPk) return;
      const v = values[idx];
      if (v !== undefined) {
        cloned[col.name] =
          isBinaryType(col.data_type) && typeof v === "string"
            ? { $binary: v }
            : v;
      }
    });
    setPending((prev) => {
      const next = new Map(prev);
      next.set(key, { kind: "insert", rowKey: key, values: cloned });
      return next;
    });
  };

  const onCellEdit = (rowKey: string, colIndex: number, value: unknown) => {
    const col = columns[colIndex];
    if (!col) return;
    if (isBinaryType(col.data_type) && typeof value === "string") value = { $binary: value };
    setPending((prev) => {
      const next = new Map(prev);
      const existing = next.get(rowKey);
      if (existing?.kind === "insert") {
        next.set(rowKey, {
          ...existing,
          values: { ...existing.values, [col.name]: value },
        });
        return next;
      }
      // Build PK map from rows
      const idx = gridRows.findIndex((r) => r.key === rowKey);
      if (idx < 0) return prev;
      const origVals = gridRows[idx].originalValues ?? gridRows[idx].values;
      const pk: Record<string, unknown> = {};
      for (const p of identCols) {
        const i = columns.findIndex((c) => c.name === p.name);
        pk[p.name] = isBinaryType(p.data_type) && typeof origVals[i] === "string" ? { $binary: origVals[i] } : origVals[i];
      }
      // If value matches original, drop the change from the set
      const origIdx = columns.findIndex((c) => c.name === col.name);
      const originalValue = origVals[origIdx];
      const set: Record<string, unknown> = {
        ...(existing?.kind === "update" ? existing.set : {}),
      };
      if (deepEq(value, originalValue)) {
        delete set[col.name];
      } else {
        set[col.name] = value;
      }
      if (Object.keys(set).length === 0) {
        next.delete(rowKey);
      } else {
        next.set(rowKey, { kind: "update", rowKey, pk, set });
      }
      return next;
    });
  };

  const onRowRevert = (rowKey: string) => {
    setPending((prev) => {
      const next = new Map(prev);
      next.delete(rowKey);
      return next;
    });
  };

  const onRowDelete = (rowKey: string) => {
    setPending((prev) => {
      const next = new Map(prev);
      const existing = next.get(rowKey);
      if (existing?.kind === "insert") {
        next.delete(rowKey);
        return next;
      }
      if (existing?.kind === "delete") {
        next.delete(rowKey);
        return next;
      }
      const idx = gridRows.findIndex((r) => r.key === rowKey);
      if (idx < 0) return prev;
      const origVals = gridRows[idx].originalValues ?? gridRows[idx].values;
      const pk: Record<string, unknown> = {};
      for (const p of identCols) {
        const i = columns.findIndex((c) => c.name === p.name);
        pk[p.name] = isBinaryType(p.data_type) && typeof origVals[i] === "string" ? { $binary: origVals[i] } : origVals[i];
      }
      next.set(rowKey, { kind: "delete", rowKey, pk });
      return next;
    });
  };

  const onAddRow = () => {
    const key = `insert:${crypto.randomUUID()}`;
    setPending((prev) => {
      const next = new Map(prev);
      next.set(key, { kind: "insert", rowKey: key, values: {} });
      return next;
    });
  };

  const buildBatch = (): EditBatch => ({
    schema,
    table,
    edits: Array.from(pending.values()).map<Edit>((p) => {
      if (p.kind === "update")
        return {
          kind: "update",
          pk: Object.entries(p.pk),
          set: Object.entries(p.set),
        };
      if (p.kind === "insert")
        return {
          kind: "insert",
          values: Object.entries(p.values),
        };
      return {
        kind: "delete",
        pk: Object.entries(p.pk),
      };
    }),
  });

  const openPreview = async () => {
    const batch = buildBatch();
    if (batch.edits.length === 0) return;
    try {
      const sql = await api.previewEdits(connectionId, batch);
      setPreview(sql);
      setPreviewOpen(true);
    } catch (e) {
      setApplyError(String(e));
    }
  };

  const apply = async () => {
    if (applying) return;
    const batch = buildBatch();
    if (batch.edits.length === 0) return;
    setApplying(true);
    setApplyError(null);
    try {
      const r = await api.applyEdits(connectionId, batch);
      if (!r.ok) {
        setApplyError(
          r.error ?? t("table.err.apply_at", { n: (r.failed_at ?? 0) + 1 })
        );
        return;
      }
      setPending(new Map());
      setPreviewOpen(false);
      setCountRevision((revision) => revision + 1);
      await load(page);
    } catch (e) {
      setApplyError(String(e));
    } finally {
      setApplying(false);
    }
  };

  const pendingCount = pending.size;
  const totalPages = rowCount != null ? Math.max(1, Math.ceil(rowCount / pageSize)) : null;

  return (
    <div
      className="flex h-full flex-col outline-none"
      tabIndex={-1}
      onKeyDown={(e) => {
        if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "s") {
          if (pendingCount > 0 && !applying) {
            e.preventDefault();
            void apply();
          }
        } else if (
          ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "r") ||
          e.key === "F5"
        ) {
          const el = document.activeElement as HTMLElement | null;
          if (!el?.closest("input, textarea, select")) {
            e.preventDefault();
            hardRefresh();
          }
        }
      }}
    >
      <div className="flex min-h-10 shrink-0 flex-wrap items-center gap-1 border-b border-border/70 bg-surface/30 px-3 py-1">
        <ToolbarBtn onClick={hardRefresh} icon={RefreshCw} label={t("table.toolbar.refresh")} />
        <ToolbarBtn
          onClick={() => setShowFilter((v) => !v)}
          icon={FilterIcon}
          label={t("table.toolbar.filter")}
          active={showFilter || filters.length > 0 || !!whereRaw}
        />
        <div className="mx-2 h-4 w-px bg-border" />
        <ToolbarBtn
          onClick={onAddRow}
          icon={Plus}
          label={t("table.toolbar.add_row")}
          disabled={!editable || applying}
        />
        {readOnly && (
          <span className="ml-1 rounded bg-warning/15 px-1.5 py-0.5 text-[10.5px] font-medium text-warning">
            {t("objects.read_only")}
          </span>
        )}
        {!readOnly && isView && (
          <span className="ml-1 rounded bg-surface-muted px-1.5 py-0.5 text-[10.5px] font-medium uppercase tracking-wider text-muted-foreground">
            VIEW
          </span>
        )}
        {!readOnly && !isView && !hasPk && columns.length > 0 && (
          <span
            className="ml-1 rounded bg-warning/20 px-1.5 py-0.5 text-[10.5px] uppercase tracking-wider text-warning"
            title={t("table.toolbar.no_pk_title")}
          >
            {t("table.toolbar.no_pk")}
          </span>
        )}
        <ResultAnalysisButton columns={columns} rows={rows} scope="page" label={tab.title} disabled={loading || applying || !!error} />
        <div className="flex-1" />
        <div className="mr-2 flex items-center gap-0.5 rounded-lg border border-border/60 bg-background/40 p-0.5">
          {([
            [false, Table2, t("table.view.grid")],
            [true, FileText, t("table.view.form")],
          ] as const).map(([value, Icon, label]) => (
            <button
              key={label}
              type="button"
              aria-pressed={formView === value}
              disabled={applying}
              onClick={() => setFormView(value)}
              className={cn(
                "flex h-6 items-center gap-1.5 rounded-md px-2 text-[11.5px] transition-colors disabled:opacity-50",
                formView === value ? "bg-surface-elevated text-foreground shadow-soft" : "text-muted-foreground hover:text-foreground"
              )}
            >
              <Icon className="h-3.5 w-3.5" />
              {label}
            </button>
          ))}
        </div>
        <div className="min-w-0 truncate text-[12px] text-muted-foreground" title={tab.title}>
          {tab.title}
          {order && (
            <>
              {" · "}{t("table.footer.sort")}{" "}
              <span className="text-foreground/70">
                {order.column} {order.direction}
              </span>
            </>
          )}
          {elapsed != null && <> · {elapsed}ms</>}
        </div>
      </div>

      {showFilter && (
        <FilterBuilder
          columns={columns}
          filters={filters}
          filterLogic={filterLogic}
          whereRaw={whereRaw}
          onApply={applyFilter}
          onClose={() => setShowFilter(false)}
        />
      )}

      <div className="min-h-0 flex-1">
        {error ? (
          <ErrorBanner message={error} />
        ) : loading && rows.length === 0 ? (
          <LoadingState />
        ) : formView ? (
          <RowFormEditor
            columns={columns}
            rows={gridRows}
            editable={editable && !applying}
            onCellEdit={onCellEdit}
            onRowRevert={onRowRevert}
            onRowDelete={onRowDelete}
            selectedKey={formRowKey}
            onSelect={setFormRowKey}
          />
        ) : (
          <TableDataGrid
            key={viewIdentity}
            columns={columns}
            rows={gridRows}
            order={order}
            editable={editable && !applying}
            tableName={table}
            driver={driver}
            fkColumns={fkByCol}
            onFkJump={onFkJump}
            onSortClick={onSortClick}
            onCellEdit={onCellEdit}
            onRowRevert={onRowRevert}
            onRowDelete={onRowDelete}
            onQuickFilter={onQuickFilter}
            onDuplicateRow={onDuplicateRow}
            onOpenForm={(rowKey) => {
              setFormRowKey(rowKey);
              setFormView(true);
            }}
          />
        )}
      </div>

      <footer className="flex min-h-9 shrink-0 flex-wrap items-center gap-x-3 gap-y-1 border-t border-border/70 bg-surface/50 px-3 py-1 text-[11.5px] text-muted-foreground">
        <Pager
          pageSize={pageSize}
          page={page}
          totalPages={totalPages}
          rowCount={rowCount}
          loadedRows={rows.length}
          loading={loading}
          onPrev={() => page > 0 && void load(page - 1)}
          onNext={() => (totalPages == null || page < totalPages - 1) && void load(page + 1)}
        />
        <div className="flex-1" />
        {applyError && (
          <button
            onClick={() => {
              if (preview && preview.length > 0) setPreviewOpen(true);
              else void openPreview();
            }}
            title={applyError}
            className="flex min-w-0 items-center gap-1.5 text-danger hover:underline"
          >
            <AlertTriangle className="h-3 w-3 shrink-0" />
            <span className="min-w-0 truncate">{applyError}</span>
          </button>
        )}
        {pendingCount > 0 && (
          <>
            <span className="shrink-0 rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-600 dark:text-amber-400">
              {t("table.footer.pending", { n: pendingCount })}
            </span>
            <button
              onClick={() => setPending(new Map())}
              disabled={applying}
              className="flex h-6 shrink-0 items-center gap-1 rounded px-1.5 text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
            >
              <Undo2 className="h-3 w-3" />
              {t("common.revert")}
            </button>
            <button
              onClick={openPreview}
              disabled={applying}
              className="flex h-6 shrink-0 items-center gap-1 rounded border border-border px-2 hover:bg-accent disabled:opacity-50"
            >
              {t("common.preview")}
            </button>
            <button
              onClick={apply}
              disabled={applying}
              className="flex h-6 shrink-0 items-center gap-1 rounded bg-brand px-2 font-medium text-brand-foreground hover:bg-brand/90 disabled:opacity-60"
            >
              <Check className="h-3 w-3" />
              {applying ? t("common.applying") : t("common.apply")}
            </button>
          </>
        )}
      </footer>

      <Modal
        open={previewOpen}
        onClose={() => setPreviewOpen(false)}
        closeDisabled={applying}
        title={t("table.preview.title")}
        width={720}
        footer={
          <>
            <div className="mr-auto text-[12px] text-muted-foreground">
              {t("table.preview.summary", { n: pendingCount })}
            </div>
            <Button
              variant="ghost"
              onClick={() => setPreviewOpen(false)}
              disabled={applying}
            >
              {t("common.close")}
            </Button>
            <Button variant="primary" onClick={apply} disabled={applying}>
              {applying ? t("common.applying") : t("common.apply")}
            </Button>
          </>
        }
      >
        <div className="space-y-2 font-mono text-[12.5px]">
          {preview?.map((s, i) => (
            <pre
              key={i}
              className="overflow-auto rounded-md border border-border/70 bg-surface-muted/40 p-3 text-foreground/90"
            >
              {s};
            </pre>
          ))}
          {applyError && (
            <div className="rounded-md border border-danger/40 bg-danger/10 p-3 text-danger">
              {applyError}
            </div>
          )}
        </div>
      </Modal>
    </div>
  );
}

function ToolbarBtn({
  icon: Icon,
  label,
  onClick,
  disabled,
  title,
  active,
}: {
  icon: React.ElementType;
  label: string;
  onClick?: () => void;
  disabled?: boolean;
  title?: string;
  active?: boolean;
}) {
  return (
    <button
      onClick={onClick}
      disabled={disabled}
      title={title}
      className={cn(
        "flex h-7 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-md px-2 text-[12px]",
        disabled
          ? "text-muted-foreground/40"
          : active
          ? "bg-accent text-foreground"
          : "text-muted-foreground hover:bg-accent hover:text-foreground"
      )}
    >
      <Icon className="h-3.5 w-3.5" />
      {label}
    </button>
  );
}

function Pager({
  page,
  totalPages,
  rowCount,
  pageSize,
  loadedRows,
  loading,
  onPrev,
  onNext,
}: {
  page: number;
  pageSize: number;
  totalPages: number | null;
  rowCount: number | null;
  loadedRows: number;
  loading: boolean;
  onPrev: () => void;
  onNext: () => void;
}) {
  const t = useT();
  const start = page * pageSize + 1;
  const end = page * pageSize + loadedRows;
  return (
    <div className="flex items-center gap-2">
      <button
        onClick={onPrev}
        disabled={page === 0 || loading}
        aria-label={t("common.prev")}
        className="grid h-6 w-6 place-items-center rounded hover:bg-accent disabled:opacity-40"
      >
        <ChevronLeft className="h-3.5 w-3.5" />
      </button>
      <span>
        {loadedRows > 0 ? (
          <span className="tabular-nums">
            {t("table.pager.range", {
              start,
              end,
              total: rowCount?.toLocaleString() ?? "…",
            })}
          </span>
        ) : (
          "—"
        )}
      </span>
      <button
        onClick={onNext}
        disabled={loading || (totalPages != null ? page >= totalPages - 1 : loadedRows < pageSize)}
        aria-label={t("common.next")}
        className="grid h-6 w-6 place-items-center rounded hover:bg-accent disabled:opacity-40"
      >
        <ChevronRight className="h-3.5 w-3.5" />
      </button>
      {totalPages != null && (
        <span className="text-muted-foreground/70">
          {t("table.pager.page", { n: page + 1, total: totalPages })}
        </span>
      )}
    </div>
  );
}

function ErrorBanner({ message }: { message: string }) {
  return (
    <div className="flex h-full items-start justify-center p-6">
      <div className="max-w-lg rounded-lg border border-danger/40 bg-danger/10 p-4 text-[12.5px]">
        <div className="mb-1 flex items-center gap-2 font-medium text-danger">
          <AlertTriangle className="h-4 w-4" />
          {useT()("table.err.load")}
        </div>
        <pre className="whitespace-pre-wrap break-words font-mono text-[12px] text-foreground/90">
          {message}
        </pre>
      </div>
    </div>
  );
}

function LoadingState() {
  return (
    <div className="space-y-1 p-3">
      {Array.from({ length: 12 }).map((_, i) => (
        <div
          key={i}
          className="h-6 animate-pulse rounded bg-surface-muted/50"
          style={{ opacity: 1 - i * 0.06 }}
        />
      ))}
    </div>
  );
}

function deepEq(a: unknown, b: unknown) {
  if (a === b) return true;
  if (a == null || b == null) return a === b;
  if (typeof a !== typeof b) {
    return String(a) === String(b);
  }
  return JSON.stringify(a) === JSON.stringify(b);
}
