import { useCallback, useMemo, useRef, useState, useEffect } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import {
  ArrowDown,
  ArrowUp,
  ArrowUpDown,
  ArrowUpRight,
  Braces,
  Clipboard,
  CopyPlus,
  Eraser,
  FileText,
  Filter as FilterIcon,
  RotateCcw,
  Terminal,
  Trash2,
} from "lucide-react";
import { cn } from "@/lib/cn";
import { copyText } from "@/lib/clipboard";
import { toCSV } from "@/lib/csv";
import { toInsertSql, toJSONRows } from "@/lib/rowcopy";
import { binarySummary, isBinaryType } from "@/lib/binary";
import { ContextMenu, type MenuEntry } from "@/components/ui/ContextMenu";
import { useT } from "@/store/i18n";
import type { ColumnInfo, DriverKind, OrderBy } from "@/types";

export interface GridRow {
  key: string;
  values: unknown[];
  kind: "existing" | "insert";
  dirtyCols?: Set<number>;
  deleted?: boolean;
  originalValues?: unknown[];
  /** False only for duplicate no-PK rows: WHERE-on-all-columns is ambiguous. */
  editable?: boolean;
  /** Unique view-local key for form navigation; `key` can repeat for ambiguous no-PK rows. */
  formKey?: string;
}

interface Props {
  columns: ColumnInfo[];
  rows: GridRow[];
  order?: OrderBy;
  editable: boolean;
  /** Real table name for "Copy row as INSERT". */
  tableName?: string;
  /** Driver for identifier quoting in generated INSERTs. */
  driver?: DriverKind;
  /** Column names that are single-column FKs → jump affordance in the cell. */
  fkColumns?: Record<string, unknown>;
  onFkJump?: (colName: string, value: unknown) => void;
  onSortClick: (col: string) => void;
  onCellEdit: (rowKey: string, colIndex: number, value: unknown) => void;
  onRowRevert: (rowKey: string) => void;
  onRowDelete: (rowKey: string) => void;
  onQuickFilter?: (
    column: string,
    op: "eq" | "neq" | "is_null" | "not_null",
    value?: string
  ) => void;
  onDuplicateRow?: (values: unknown[]) => void;
  /** Binary cells cannot be typed into; double-click opens the row form. */
  onOpenForm?: (rowKey: string) => void;
}

/** Cell value as the same text the grid shows (NULL for null). */
function cellText(value: unknown): string {
  if (value === null || value === undefined) return "NULL";
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return String(value);
  return JSON.stringify(value);
}

const MIN_COL_WIDTH = 80;
const DEFAULT_COL_WIDTH = 160;
const ROW_HEIGHT = 28;

const INTEGER_TYPE = /\b(?:tinyint|smallint|mediumint|bigint|int|integer|int2|int4|int8)\b/i;
const NUMERIC_TYPE = /int|numeric|decimal|float|double|real/i;

export function parseGridCellInput(
  text: string,
  column: Pick<ColumnInfo, "data_type" | "nullable">
): unknown {
  if (text === "" && column.nullable) return null;
  if (text === "" || !NUMERIC_TYPE.test(column.data_type)) return text;

  const n = Number(text);
  if (Number.isNaN(n)) return text;
  // Large database integers arrive as strings so JSON/WebView transport does
  // not round them. Keep them as strings when the user commits an edit too.
  if (INTEGER_TYPE.test(column.data_type) && !Number.isSafeInteger(n)) {
    return text;
  }
  return n;
}

export function TableDataGrid({
  columns,
  rows,
  order,
  editable,
  tableName,
  driver,
  fkColumns,
  onFkJump,
  onSortClick,
  onCellEdit,
  onRowRevert,
  onRowDelete,
  onQuickFilter,
  onDuplicateRow,
  onOpenForm,
}: Props) {
  const parentRef = useRef<HTMLDivElement>(null);
  const [widths, setWidths] = useState<number[]>(() =>
    columns.map(() => DEFAULT_COL_WIDTH)
  );
  const [editing, setEditing] = useState<{ row: string; col: number } | null>(
    null
  );
  const [ctx, setCtx] = useState<{
    x: number;
    y: number;
    rowIndex: number;
    col: number;
  } | null>(null);
  const resizeCleanupRef = useRef<(() => void) | null>(null);
  const t = useT();

  useEffect(
    () => () => {
      resizeCleanupRef.current?.();
    },
    []
  );

  const copyMenu = (sel: { rowIndex: number; col: number }): MenuEntry[] => {
    const row = rows[sel.rowIndex];
    const values = row?.values ?? [];
    const col = columns[sel.col];
    const cellVal = values[sel.col];
    const isNull = cellVal === null || cellVal === undefined;
    const names = columns.map((c) => c.name);
    const rowCanEdit =
      !!row &&
      !row.deleted &&
      (row.kind === "insert" || (editable && row.editable !== false));
    const entries: MenuEntry[] = [
      {
        id: "copy-cell",
        label: t("grid.copy_cell"),
        icon: Clipboard,
        onClick: () => void copyText(cellText(cellVal)),
      },
    ];
    if (rowCanEdit && col && col.nullable && !isNull && !isBinaryType(col.data_type)) {
      entries.push({
        id: "set-null",
        label: t("grid.set_null"),
        icon: Eraser,
        onClick: () => onCellEdit(row.key, sel.col, null),
      });
    }
    if (onQuickFilter && col && !isBinaryType(col.data_type)) {
      entries.push({ id: "sep-filter", label: "", separator: true });
      if (isNull) {
        entries.push(
          {
            id: "filter-is-null",
            label: `${col.name} IS NULL`,
            icon: FilterIcon,
            onClick: () => onQuickFilter(col.name, "is_null"),
          },
          {
            id: "filter-not-null",
            label: `${col.name} IS NOT NULL`,
            icon: FilterIcon,
            onClick: () => onQuickFilter(col.name, "not_null"),
          }
        );
      } else {
        const raw = cellText(cellVal);
        const preview = raw.length > 24 ? raw.slice(0, 24) + "…" : raw;
        entries.push(
          {
            id: "filter-eq",
            label: `${t("grid.filter_eq")} ${preview}`,
            icon: FilterIcon,
            onClick: () => onQuickFilter(col.name, "eq", raw),
          },
          {
            id: "filter-neq",
            label: `${t("grid.filter_neq")} ${preview}`,
            icon: FilterIcon,
            onClick: () => onQuickFilter(col.name, "neq", raw),
          }
        );
      }
    }
    if (editable && onDuplicateRow && row) {
      entries.push(
        { id: "sep-row", label: "", separator: true },
        {
          id: "duplicate-row",
          label: t("grid.duplicate_row"),
          icon: CopyPlus,
          onClick: () => onDuplicateRow(values),
        }
      );
    }
    entries.push(
      { id: "sep", label: "", separator: true },
      {
        id: "copy-insert",
        label: t("grid.copy_insert"),
        icon: Terminal,
        onClick: () =>
          void copyText(
            toInsertSql(driver, tableName ?? "my_table", names, [values])
          ),
      },
      {
        id: "copy-csv",
        label: t("grid.copy_csv"),
        icon: FileText,
        onClick: () => void copyText(toCSV(names, [values])),
      },
      {
        id: "copy-json",
        label: t("grid.copy_json"),
        icon: Braces,
        onClick: () => void copyText(toJSONRows(names, [values])),
      }
    );
    return entries;
  };

  useEffect(() => {
    setWidths((prev) =>
      columns.map((_, i) => prev[i] ?? DEFAULT_COL_WIDTH)
    );
  }, [columns.length]);

  const totalWidth = useMemo(
    () => widths.reduce((a, b) => a + b, 0) + 96,
    [widths]
  );

  const rowVirtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => parentRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 12,
  });

  const moveEditByTab = useCallback(
    (rowIndex: number, colIndex: number, dir: 1 | -1) => {
      let r = rowIndex;
      let c = colIndex + dir;
      while (r >= 0 && r < rows.length) {
        const row = rows[r];
        const rowCanEdit =
          !row.deleted &&
          (row.kind === "insert" || (editable && row.editable !== false));
        if (rowCanEdit) {
          while (c >= 0 && c < columns.length) {
            if (!isBinaryType(columns[c].data_type)) {
              setEditing({ row: row.key, col: c });
              rowVirtualizer.scrollToIndex(r);
              return;
            }
            c += dir;
          }
        }
        r += dir;
        c = dir === 1 ? 0 : columns.length - 1;
      }
      setEditing(null);
    },
    [rows, columns, editable, rowVirtualizer]
  );

  const startResize = useCallback(
    (e: React.MouseEvent, index: number) => {
      e.preventDefault();
      e.stopPropagation();
      resizeCleanupRef.current?.();
      const startX = e.clientX;
      const startW = widths[index];
      let latestX = startX;
      let frame: number | null = null;
      const applyWidth = () => {
        frame = null;
        const next = Math.max(MIN_COL_WIDTH, startW + (latestX - startX));
        setWidths((w) => {
          const c = w.slice();
          c[index] = next;
          return c;
        });
      };
      const onMove = (ev: MouseEvent) => {
        latestX = ev.clientX;
        if (frame == null) frame = window.requestAnimationFrame(applyWidth);
      };
      const cleanup = () => {
        window.removeEventListener("mousemove", onMove);
        window.removeEventListener("mouseup", onUp);
        window.removeEventListener("blur", cleanup);
        if (frame != null) window.cancelAnimationFrame(frame);
        frame = null;
        if (resizeCleanupRef.current === cleanup) resizeCleanupRef.current = null;
      };
      const onUp = (ev: MouseEvent) => {
        latestX = ev.clientX;
        if (frame != null) window.cancelAnimationFrame(frame);
        applyWidth();
        cleanup();
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
      window.addEventListener("blur", cleanup);
      resizeCleanupRef.current = cleanup;
    },
    [widths]
  );

  return (
    <div
      ref={parentRef}
      className="h-full w-full overflow-auto bg-background text-[12.5px]"
    >
      <div style={{ width: totalWidth, minWidth: "100%" }}>
        {/* Header */}
        <div
          className="sticky top-0 z-20 flex h-8 items-stretch border-b border-border/80 bg-surface/95 backdrop-blur"
          style={{ width: totalWidth }}
        >
          <CornerCell />
          {columns.map((c, i) => (
            <HeaderCell
              key={c.name}
              col={c}
              width={widths[i]}
              order={order?.column === c.name ? order.direction : undefined}
              onClick={() => onSortClick(c.name)}
              onResizeStart={(e) => startResize(e, i)}
            />
          ))}
        </div>

        {rows.length === 0 ? (
          <div className="flex h-40 items-center justify-center text-[12px] text-muted-foreground">
            {t("table.grid.no_rows")}
          </div>
        ) : (
          <div
            style={{
              height: rowVirtualizer.getTotalSize(),
              position: "relative",
              width: totalWidth,
            }}
          >
            {rowVirtualizer.getVirtualItems().map((vr) => {
              const row = rows[vr.index];
              return (
                <div
                  key={vr.key}
                  className={cn(
                    "group absolute left-0 flex items-stretch border-b border-border/60",
                    row.kind === "insert" && "bg-emerald-500/5",
                    row.deleted && "bg-rose-500/10 opacity-60"
                  )}
                  style={{
                    top: vr.start,
                    height: ROW_HEIGHT,
                    width: totalWidth,
                  }}
                >
                  <RowNumberCell
                    index={vr.index}
                    row={row}
                    editable={editable && row.editable !== false}
                    onRevert={() => onRowRevert(row.key)}
                    onDelete={() => onRowDelete(row.key)}
                  />
                  {columns.map((c, i) => {
                    const cellEditable =
                      !row.deleted &&
                      (row.kind === "insert" || (editable && row.editable !== false));
                    return (
                      <EditableCell
                        key={c.name}
                        column={c}
                        width={widths[i]}
                        value={row.values[i]}
                        editing={
                          editing?.row === row.key && editing?.col === i
                        }
                        dirty={row.dirtyCols?.has(i) ?? false}
                        isInsert={row.kind === "insert"}
                        deleted={row.deleted}
                        readOnly={!cellEditable}
                        onStartEdit={() => {
                          if (isBinaryType(c.data_type)) {
                            onOpenForm?.(row.key);
                            return;
                          }
                          if (!cellEditable) return;
                          setEditing({ row: row.key, col: i });
                        }}
                        onStopEdit={() => setEditing(null)}
                        isFk={!!fkColumns?.[c.name]}
                        onFkJump={
                          onFkJump
                            ? () => onFkJump(c.name, row.values[i])
                            : undefined
                        }
                        onCommit={(v, tabDir) => {
                          onCellEdit(row.key, i, v);
                          if (tabDir) {
                            moveEditByTab(vr.index, i, tabDir);
                          } else {
                            setEditing(null);
                          }
                        }}
                        onContextMenu={(e) => {
                          e.preventDefault();
                          setCtx({
                            x: e.clientX,
                            y: e.clientY,
                            rowIndex: vr.index,
                            col: i,
                          });
                        }}
                      />
                    );
                  })}
                </div>
              );
            })}
          </div>
        )}
      </div>
      {ctx && (
        <ContextMenu
          x={ctx.x}
          y={ctx.y}
          items={copyMenu(ctx)}
          onClose={() => setCtx(null)}
        />
      )}
    </div>
  );
}

function CornerCell() {
  return (
    <div className="sticky left-0 z-[21] w-24 shrink-0 border-r border-border/80 bg-surface/95" />
  );
}

function HeaderCell({
  col,
  width,
  order,
  onClick,
  onResizeStart,
}: {
  col: ColumnInfo;
  width: number;
  order?: "asc" | "desc";
  onClick: () => void;
  onResizeStart: (e: React.MouseEvent) => void;
}) {
  return (
    <div
      className="group relative flex items-center gap-1.5 border-r border-border/80 font-medium"
      style={{ width }}
    >
      <button
        onClick={onClick}
        title={`${col.name} · ${col.data_type}${col.nullable || col.is_primary_key ? "" : " · NOT NULL"}`}
        className="flex min-w-0 flex-1 items-center gap-1.5 px-2 py-1 text-left hover:bg-accent/40"
      >
        <span className="truncate">{col.name}</span>
        {col.is_primary_key && (
          <span className="rounded bg-brand/20 px-1 text-[9.5px] font-semibold uppercase text-brand">
            pk
          </span>
        )}
        {!col.nullable && !col.is_primary_key && (
          // Filled diamond = NOT NULL, same convention as the ER diagram.
          <span className="h-1.5 w-1.5 shrink-0 rotate-45 bg-muted-foreground/70" />
        )}
        <span className="min-w-0 truncate text-[10.5px] font-normal lowercase text-muted-foreground/70">
          {col.data_type}
        </span>
        <span className="ml-auto text-muted-foreground">
          {order === "asc" ? (
            <ArrowUp className="h-3 w-3 text-brand" />
          ) : order === "desc" ? (
            <ArrowDown className="h-3 w-3 text-brand" />
          ) : (
            <ArrowUpDown className="h-3 w-3 opacity-0 group-hover:opacity-60" />
          )}
        </span>
      </button>
      <div
        onMouseDown={onResizeStart}
        className="absolute right-0 top-0 h-full w-1.5 cursor-col-resize hover:bg-brand/40"
      />
    </div>
  );
}

function RowNumberCell({
  index,
  row,
  editable,
  onRevert,
  onDelete,
}: {
  index: number;
  row: GridRow;
  editable: boolean;
  onRevert: () => void;
  onDelete: () => void;
}) {
  const t = useT();
  const dirty = (row.dirtyCols?.size ?? 0) > 0 || row.kind === "insert";
  return (
    <div
      className={cn(
        "sticky left-0 z-[1] flex w-24 shrink-0 items-center gap-1 border-r border-border/60 bg-background px-1.5 text-[11px] text-muted-foreground",
        dirty && "bg-amber-500/5"
      )}
      style={{ height: ROW_HEIGHT }}
    >
      <span className="w-8 text-right tabular-nums">
        {row.kind === "insert" ? "+" : index + 1}
      </span>
      {dirty && <span className="h-1.5 w-1.5 rounded-full bg-amber-400" />}
      {editable && (
        <div className="ml-auto flex items-center opacity-0 group-hover:opacity-100 hover:opacity-100">
          {(row.dirtyCols?.size ?? 0) > 0 || row.deleted ? (
            <button
              onClick={onRevert}
              title={t("common.revert")}
              className="grid h-4 w-4 place-items-center rounded hover:bg-accent"
            >
              <RotateCcw className="h-3 w-3" />
            </button>
          ) : null}
          <button
            onClick={onDelete}
            title={row.deleted ? t("table.row.undo_delete") : t("table.row.delete")}
            className="grid h-4 w-4 place-items-center rounded hover:bg-accent"
          >
            <Trash2 className="h-3 w-3" />
          </button>
        </div>
      )}
    </div>
  );
}

function EditableCell({
  column,
  width,
  value,
  editing,
  dirty,
  isInsert,
  deleted,
  readOnly,
  isFk,
  onFkJump,
  onStartEdit,
  onStopEdit,
  onCommit,
  onContextMenu,
}: {
  column: ColumnInfo;
  width: number;
  value: unknown;
  editing: boolean;
  dirty: boolean;
  isInsert: boolean;
  deleted?: boolean;
  readOnly: boolean;
  isFk?: boolean;
  onFkJump?: () => void;
  onStartEdit: () => void;
  onStopEdit: () => void;
  onCommit: (v: unknown, tabDir?: 1 | -1) => void;
  onContextMenu?: (e: React.MouseEvent) => void;
}) {
  const t = useT();
  const isNull = value === null || value === undefined;
  const isNumeric = NUMERIC_TYPE.test(column.data_type);
  const binary = !isNull && isBinaryType(column.data_type) ? binarySummary(value) : null;
  const display = isNull
    ? "NULL"
    : binary
    ? binary
    : typeof value === "string"
    ? value
    : typeof value === "boolean"
    ? String(value)
    : JSON.stringify(value);

  if (editing) {
    return (
      <CellInput
        initial={isNull ? "" : display}
        width={width}
        onCommit={(text, tabDir) => onCommit(parseGridCellInput(text, column), tabDir)}
        onCancel={onStopEdit}
      />
    );
  }

  return (
    <div
      onDoubleClick={onStartEdit}
      onContextMenu={onContextMenu}
      className={cn(
        "group/cell flex items-center overflow-hidden border-r border-border/60 px-2 font-mono",
        isNumeric && "justify-end tabular-nums",
        isNull && "italic text-muted-foreground/50",
        dirty && "bg-amber-500/10",
        isInsert && !dirty && "text-emerald-700 dark:text-emerald-300",
        deleted && "line-through",
        !readOnly && "cursor-cell"
      )}
      style={{ width, height: ROW_HEIGHT }}
      title={isNull ? "NULL" : binary ? undefined : display}
    >
      {binary ? (
        <span className="flex min-w-0 items-center gap-1.5 text-muted-foreground" title={t("grid.binary_hint")}>
          <FileText className="h-3 w-3 shrink-0" />
          <span className="truncate">{display}</span>
        </span>
      ) : (
        <span className="truncate">{display}</span>
      )}
      {isFk && !isNull && onFkJump && (
        <button
          onClick={(e) => {
            e.stopPropagation();
            onFkJump();
          }}
          onDoubleClick={(e) => e.stopPropagation()}
          title={t("grid.fk_jump")}
          className="ml-auto hidden h-4 w-4 shrink-0 place-items-center rounded text-brand hover:bg-brand/20 group-hover/cell:grid"
        >
          <ArrowUpRight className="h-3 w-3" />
        </button>
      )}
    </div>
  );
}

function CellInput({
  initial,
  width,
  onCommit,
  onCancel,
}: {
  initial: string;
  width: number;
  onCommit: (v: string, tabDir?: 1 | -1) => void;
  onCancel: () => void;
}) {
  const [val, setVal] = useState(initial);
  const ref = useRef<HTMLInputElement>(null);
  // Virtualized rows unmount when scrolled out of view, and a removed focused
  // input fires no blur — flush the draft on unmount instead of losing it.
  const focusedRef = useRef(false);
  const committedRef = useRef(false);
  const valRef = useRef(val);
  valRef.current = val;
  const commitRef = useRef(onCommit);
  commitRef.current = onCommit;
  useEffect(() => {
    const input = ref.current;
    input?.focus();
    input?.select();
    return () => {
      // StrictMode re-runs effects on an input that is still attached; only
      // a real removal (row scrolled out) should flush the draft.
      if (input?.isConnected) return;
      if (focusedRef.current && !committedRef.current) {
        committedRef.current = true;
        commitRef.current(valRef.current);
      }
    };
  }, []);
  return (
    <div
      className="flex items-stretch border-r border-border/60 bg-surface-elevated"
      style={{ width, height: ROW_HEIGHT }}
    >
      <input
        ref={ref}
        value={val}
        onChange={(e) => setVal(e.target.value)}
        onFocus={() => {
          focusedRef.current = true;
        }}
        onBlur={() => {
          focusedRef.current = false;
          if (!committedRef.current) {
            committedRef.current = true;
            commitRef.current(val);
          }
        }}
        onKeyDown={(e) => {
          if (e.nativeEvent.isComposing) return;
          if (e.key === "Tab") {
            e.preventDefault();
            if (!committedRef.current) {
              committedRef.current = true;
              commitRef.current(val, e.shiftKey ? -1 : 1);
            }
          } else if (e.key === "Enter") {
            e.preventDefault();
            if (!committedRef.current) {
              committedRef.current = true;
              commitRef.current(val);
            }
          } else if (e.key === "Escape") {
            e.preventDefault();
            committedRef.current = true;
            onCancel();
          }
        }}
        className="w-full border-0 bg-transparent px-2 font-mono text-[12.5px] outline-none ring-1 ring-brand/60"
      />
    </div>
  );
}
