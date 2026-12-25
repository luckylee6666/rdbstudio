import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import {
  Braces,
  ChevronLeft,
  ChevronRight,
  KeyRound,
  Layers,
  Play,
  Plus,
  RefreshCw,
  Search,
  Table2,
  Trash2,
} from "lucide-react";
import { Button } from "@/components/ui/Button";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";
import { Input, Label } from "@/components/ui/Field";
import { Modal } from "@/components/ui/Modal";
import { PromptDialog } from "@/components/ui/PromptDialog";
import { api } from "@/lib/api";
import { cn } from "@/lib/cn";
import { useConnections } from "@/store/connections";
import { useT } from "@/store/i18n";
import type { MongoIndexInfo, WorkspaceTab } from "@/types";

const PAGE_SIZE = 50;
const jsonField =
  "w-full resize-y rounded-md border border-border bg-surface p-2 font-mono text-xs text-foreground outline-none focus:border-brand";

export function MongoDBView({ tab }: { tab: WorkspaceTab }) {
  const cfg = useConnections((s) =>
    s.list.find((c) => c.id === tab.connectionId)
  );
  const status = useConnections((s) =>
    tab.connectionId ? s.status[tab.connectionId] : undefined
  );
  const connect = useConnections((s) => s.connect);
  const t = useT();
  if (!cfg || cfg.driver !== "mongodb") {
    return (
      <p className="p-4 text-sm text-muted-foreground">{t("mongo.reconnect")}</p>
    );
  }
  if (status !== "connected") {
    return (
      <div className="flex items-center gap-3 p-4 text-sm text-muted-foreground">
        <span>{t("mongo.reconnect")}</span>
        <Button
          size="sm"
          variant="primary"
          disabled={status === "connecting"}
          onClick={() => void connect(cfg.id).catch(() => {})}
        >
          {status === "connecting" ? t("common.loading") : t("common.connect")}
        </Button>
      </div>
    );
  }
  return (
    <MongoNamespace
      key={cfg.id}
      connectionId={cfg.id}
      writable={!cfg.read_only}
    />
  );
}

function MongoNamespace({
  connectionId,
  writable,
}: {
  connectionId: string;
  writable: boolean;
}) {
  const t = useT();
  const listId = useId();
  const [database, setDatabase] = useState("");
  const [collection, setCollection] = useState("");
  const [databases, setDatabases] = useState<string[]>([]);
  const [collections, setCollections] = useState<string[]>([]);
  const [dbError, setDbError] = useState("");
  const [collectionError, setCollectionError] = useState("");
  const [createCollOpen, setCreateCollOpen] = useState(false);
  const [dropCollOpen, setDropCollOpen] = useState(false);
  const [collBusy, setCollBusy] = useState(false);

  useEffect(() => {
    let active = true;
    api.listDatabases(connectionId).then(
      (names) => {
        if (active) setDatabases(names);
      },
      (cause) => {
        if (active) setDbError(String(cause));
      }
    );
    return () => {
      active = false;
    };
  }, [connectionId]);

  const reloadCollections = useCallback(
    async (dbName: string) => {
      if (!dbName) return;
      try {
        const names = await api.mongodbListCollections(connectionId, dbName);
        setCollections(names);
        setCollectionError("");
      } catch (cause) {
        setCollectionError(String(cause));
      }
    },
    [connectionId]
  );

  useEffect(() => {
    if (!database) return;
    let active = true;
    // The field also accepts a new database name. Wait until typing pauses.
    const timer = window.setTimeout(() => {
      api.mongodbListCollections(connectionId, database).then(
        (names) => {
          if (active) setCollections(names);
        },
        (cause) => {
          if (active) setCollectionError(String(cause));
        }
      );
    }, 180);
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [connectionId, database]);

  function rememberNamespace() {
    setDatabases((names) =>
      names.includes(database) ? names : [...names, database].sort()
    );
    setCollections((names) =>
      names.includes(collection) ? names : [...names, collection].sort()
    );
  }

  const createCollection = async (name: string) => {
    const trimmed = name.trim();
    if (!trimmed || !database) return;
    setCollBusy(true);
    setCollectionError("");
    try {
      await api.mongodbCreateCollection(connectionId, database, trimmed);
      setCollection(trimmed);
      await reloadCollections(database);
      setDatabases((names) =>
        names.includes(database) ? names : [...names, database].sort()
      );
    } finally {
      setCollBusy(false);
    }
  };

  const dropCollection = async () => {
    if (!database || !collection) return;
    setDropCollOpen(false);
    setCollBusy(true);
    setCollectionError("");
    try {
      await api.mongodbDropCollection(connectionId, database, collection);
      setCollection("");
      await reloadCollections(database);
    } catch (cause) {
      setCollectionError(String(cause));
    } finally {
      setCollBusy(false);
    }
  };

  return (
    <div className="flex h-full min-h-0 flex-col bg-background">
      <header className="flex flex-wrap items-end gap-3 border-b border-border bg-surface/40 px-4 py-3">
        <label className="min-w-32 flex-1 text-xs text-muted-foreground">
          {t("mongo.database")}
          <Input
            list={listId + "-db"}
            value={database}
            onChange={(event) => {
              setDatabase(event.target.value);
              setCollection("");
              setCollections([]);
              setCollectionError("");
            }}
          />
          <datalist id={listId + "-db"}>
            {databases.map((name) => (
              <option key={name} value={name} />
            ))}
          </datalist>
        </label>
        <label className="min-w-32 flex-1 text-xs text-muted-foreground">
          {t("mongo.collection")}
          <Input
            list={listId + "-collections"}
            value={collection}
            disabled={!database}
            onChange={(event) => setCollection(event.target.value)}
          />
          <datalist id={listId + "-collections"}>
            {collections.map((name) => (
              <option key={name} value={name} />
            ))}
          </datalist>
        </label>
        {writable && database && (
          <div className="flex items-center gap-1.5">
            <Button
              size="sm"
              variant="ghost"
              disabled={collBusy}
              onClick={() => setCreateCollOpen(true)}
              title={t("mongo.create_collection")}
            >
              <Plus size={14} />
              {t("mongo.create_collection")}
            </Button>
            {collection && (
              <Button
                size="sm"
                variant="ghost"
                disabled={collBusy}
                onClick={() => setDropCollOpen(true)}
                title={t("mongo.drop_collection")}
                className="text-danger hover:text-danger"
              >
                <Trash2 size={14} />
              </Button>
            )}
          </div>
        )}
      </header>
      {(dbError || collectionError) && (
        <p role="alert" className="px-4 pt-2 text-xs text-danger">
          {dbError || collectionError}
        </p>
      )}
      {database && collection ? (
        <CollectionWorkbench
          key={JSON.stringify([database, collection, writable])}
          connectionId={connectionId}
          database={database}
          collection={collection}
          writable={writable}
          onInsert={rememberNamespace}
        />
      ) : (
        <p className="p-4 text-sm text-muted-foreground">{t("mongo.pick")}</p>
      )}
      <PromptDialog
        open={createCollOpen}
        title={t("mongo.create_collection")}
        label={t("mongo.collection")}
        placeholder="orders"
        submitLabel={t("common.create")}
        cancelLabel={t("common.cancel")}
        onSubmit={createCollection}
        onClose={() => setCreateCollOpen(false)}
      />
      <ConfirmDialog
        open={dropCollOpen}
        onClose={() => setDropCollOpen(false)}
        onConfirm={() => void dropCollection()}
        danger
        title={t("mongo.drop_collection")}
        message={`${database}.${collection}`}
        confirmLabel={t("common.delete")}
        cancelLabel={t("common.cancel")}
      />
    </div>
  );
}

interface DocumentsProps {
  connectionId: string;
  database: string;
  collection: string;
  writable: boolean;
  onInsert: () => void;
}

type WorkbenchMode = "find" | "aggregate" | "indexes";
type DisplayMode = "json" | "table";

function parseDocsForTable(docs: string[]): {
  columns: string[];
  rows: Array<Record<string, unknown>>;
} {
  const colSet = new Set<string>();
  const rows: Array<Record<string, unknown>> = [];
  for (const raw of docs) {
    try {
      const obj = JSON.parse(raw);
      if (obj && typeof obj === "object" && !Array.isArray(obj)) {
        const rec = obj as Record<string, unknown>;
        for (const k of Object.keys(rec)) colSet.add(k);
        rows.push(rec);
      } else {
        colSet.add("value");
        rows.push({ value: obj });
      }
    } catch {
      colSet.add("raw");
      rows.push({ raw });
    }
  }
  const cols = Array.from(colSet).sort((a, b) => {
    if (a === "_id") return -1;
    if (b === "_id") return 1;
    return a.localeCompare(b);
  });
  return { columns: cols, rows };
}

function formatCellValue(v: unknown): string {
  if (v === undefined) return "";
  if (v === null) return "null";
  if (typeof v === "string") return v;
  if (typeof v === "number" || typeof v === "boolean") return String(v);
  if (typeof v === "object") {
    const rec = v as Record<string, unknown>;
    if ("$oid" in rec && typeof rec.$oid === "string") return rec.$oid;
    if ("$numberLong" in rec && typeof rec.$numberLong === "string")
      return rec.$numberLong;
    if ("$numberInt" in rec && typeof rec.$numberInt === "string")
      return rec.$numberInt;
    if ("$numberDouble" in rec && typeof rec.$numberDouble === "string")
      return rec.$numberDouble;
    if ("$date" in rec) {
      const d = rec.$date;
      if (typeof d === "string") return d;
      if (d && typeof d === "object" && "$numberLong" in (d as Record<string, unknown>)) {
        const ms = Number((d as Record<string, unknown>).$numberLong);
        if (Number.isFinite(ms)) return new Date(ms).toISOString();
      }
    }
    return JSON.stringify(v);
  }
  return String(v);
}

function CollectionWorkbench({
  connectionId,
  database,
  collection,
  writable,
  onInsert,
}: DocumentsProps) {
  const t = useT();
  const [mode, setMode] = useState<WorkbenchMode>("find");
  const [display, setDisplay] = useState<DisplayMode>("json");

  // Find state
  const [filter, setFilter] = useState("{}");
  const [sortSpec, setSortSpec] = useState("");
  const [projectionSpec, setProjectionSpec] = useState("");
  const [previousOffsets, setPreviousOffsets] = useState<number[]>([]);
  const [page, setPage] = useState<{
    filter: string;
    sort: string;
    projection: string;
    skip: number;
    documents: string[];
    more: boolean;
    totalCount?: number | null;
  } | null>(null);
  const [editor, setEditor] = useState<{
    original: string | null;
    draft: string;
  } | null>(null);
  const [deleting, setDeleting] = useState<string | null>(null);
  const [error, setError] = useState("");
  const [editError, setEditError] = useState("");
  const [busy, setBusy] = useState(false);
  const running = useRef(false);
  const generation = useRef(0);
  useEffect(() => () => {
    generation.current++;
  }, []);

  // Aggregate state
  const [pipeline, setPipeline] = useState('[\n  { "$limit": 20 }\n]');
  const [aggDocs, setAggDocs] = useState<string[] | null>(null);
  const [aggMore, setAggMore] = useState(false);

  // Indexes state
  const [indexes, setIndexes] = useState<MongoIndexInfo[]>([]);
  const [indexesLoaded, setIndexesLoaded] = useState(false);
  const [createIdxOpen, setCreateIdxOpen] = useState(false);
  const [idxKeys, setIdxKeys] = useState('{ "field": 1 }');
  const [idxName, setIdxName] = useState("");
  const [idxUnique, setIdxUnique] = useState(false);
  const [idxSparse, setIdxSparse] = useState(false);
  const [idxError, setIdxError] = useState("");
  const [dropIdxTarget, setDropIdxTarget] = useState<string | null>(null);

  async function readPage(
    query: string,
    skip: number,
    request: number,
    history: number[],
    sort = "",
    projection = ""
  ) {
    const trimmedSort = sort.trim();
    const trimmedProj = projection.trim();
    const result =
      trimmedSort || trimmedProj
        ? await api.mongodbFind(
            connectionId,
            database,
            collection,
            query,
            skip,
            PAGE_SIZE,
            {
              sort: trimmedSort || undefined,
              projection: trimmedProj || undefined,
            }
          )
        : await api.mongodbFind(
            connectionId,
            database,
            collection,
            query,
            skip,
            PAGE_SIZE
          );
    if (request !== generation.current) return;
    if (!result.documents.length && skip > 0) {
      // The last document on the last page may just have been deleted.
      await readPage(query, 0, request, [], trimmedSort, trimmedProj);
      return;
    }
    setPreviousOffsets(history);
    setPage({
      filter: query,
      sort: trimmedSort,
      projection: trimmedProj,
      skip,
      documents: result.documents,
      more: result.has_more,
      totalCount: result.total_count,
    });
  }

  async function perform(
    operation: (request: number) => Promise<void>,
    onError = setError
  ) {
    if (running.current) return;
    const request = ++generation.current;
    running.current = true;
    setBusy(true);
    setError("");
    setEditError("");
    try {
      await operation(request);
    } catch (cause) {
      if (request === generation.current) onError(String(cause));
    } finally {
      if (request === generation.current) {
        running.current = false;
        setBusy(false);
      }
    }
  }

  function search(
    query: string,
    skip: number,
    history: number[] = [],
    sort = page?.sort ?? "",
    projection = page?.projection ?? ""
  ) {
    void perform((request) =>
      readPage(query, skip, request, history, sort, projection)
    );
  }

  async function refreshAfterWrite(request: number) {
    if (request !== generation.current) return;
    // A failed refresh after a successful write must never replay that write.
    setPage(null);
    try {
      await readPage(
        page?.filter ?? "{}",
        page?.skip ?? 0,
        request,
        previousOffsets,
        page?.sort ?? "",
        page?.projection ?? ""
      );
    } catch (cause) {
      if (request === generation.current) setError(String(cause));
    }
  }

  function save() {
    if (!writable || !editor) return;
    void perform(async (request) => {
      if (editor.original === null) {
        await api.mongodbInsert(connectionId, database, collection, editor.draft);
        if (request === generation.current) onInsert();
      } else {
        await api.mongodbReplace(
          connectionId,
          database,
          collection,
          editor.original,
          editor.draft
        );
      }
      if (request === generation.current) setEditor(null);
      await refreshAfterWrite(request);
    }, setEditError);
  }

  function remove() {
    if (!writable || deleting === null) return;
    const original = deleting;
    setDeleting(null);
    void perform(async (request) => {
      await api.mongodbDelete(connectionId, database, collection, original);
      await refreshAfterWrite(request);
    });
  }

  function openEditor(original: string | null) {
    setEditError("");
    setEditor({ original, draft: original ?? "{}" });
  }

  function runAggregate() {
    void perform(async (request) => {
      const result = await api.mongodbAggregate(
        connectionId,
        database,
        collection,
        pipeline.trim() || "[]"
      );
      if (request !== generation.current) return;
      setAggDocs(result.documents);
      setAggMore(result.has_more);
    });
  }

  const loadIndexes = useCallback(() => {
    void perform(async (request) => {
      const list = await api.mongodbListIndexes(
        connectionId,
        database,
        collection
      );
      if (request !== generation.current) return;
      setIndexes(list);
      setIndexesLoaded(true);
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connectionId, database, collection]);

  useEffect(() => {
    if (mode === "indexes" && !indexesLoaded) {
      loadIndexes();
    }
  }, [mode, indexesLoaded, loadIndexes]);

  function submitCreateIndex() {
    if (!writable) return;
    setIdxError("");
    void perform(async (request) => {
      await api.mongodbCreateIndex(connectionId, database, collection, idxKeys, {
        name: idxName.trim() || undefined,
        unique: idxUnique,
        sparse: idxSparse,
      });
      if (request !== generation.current) return;
      setCreateIdxOpen(false);
      setIdxName("");
      setIdxUnique(false);
      setIdxSparse(false);
      const list = await api.mongodbListIndexes(
        connectionId,
        database,
        collection
      );
      if (request === generation.current) {
        setIndexes(list);
        setIndexesLoaded(true);
      }
    }, setIdxError);
  }

  function confirmDropIndex() {
    if (!writable || !dropIdxTarget) return;
    const target = dropIdxTarget;
    setDropIdxTarget(null);
    void perform(async (request) => {
      await api.mongodbDropIndex(connectionId, database, collection, target);
      const list = await api.mongodbListIndexes(
        connectionId,
        database,
        collection
      );
      if (request === generation.current) {
        setIndexes(list);
        setIndexesLoaded(true);
      }
    });
  }

  const findTable = useMemo(
    () => (display === "table" && page ? parseDocsForTable(page.documents) : null),
    [display, page]
  );
  const aggTable = useMemo(
    () => (display === "table" && aggDocs ? parseDocsForTable(aggDocs) : null),
    [display, aggDocs]
  );

  return (
    <section className="flex min-h-0 flex-1 flex-col">
      <div className="flex items-center gap-2 border-b border-border/70 bg-surface/20 px-3 py-1.5 text-xs">
        <div role="tablist" className="flex items-center gap-0.5 rounded-md bg-surface-muted p-0.5">
          {(
            [
              ["find", Search, t("mongo.tab.find")],
              ["aggregate", Layers, t("mongo.tab.aggregate")],
              ["indexes", KeyRound, t("mongo.tab.indexes")],
            ] as const
          ).map(([id, Icon, label]) => (
            <button
              key={id}
              type="button"
              role="tab"
              aria-selected={mode === id}
              onClick={() => {
                setError("");
                setMode(id);
              }}
              className={cn(
                "flex h-6 items-center gap-1.5 rounded px-2 text-[11.5px] transition-colors",
                mode === id
                  ? "bg-surface font-medium text-foreground shadow-soft"
                  : "text-muted-foreground hover:text-foreground"
              )}
            >
              <Icon size={12} />
              {label}
            </button>
          ))}
        </div>
        {mode !== "indexes" && (
          <div className="ml-auto flex items-center gap-0.5 rounded-md bg-surface-muted p-0.5">
            {(
              [
                ["json", Braces, "JSON"],
                ["table", Table2, t("mongo.view.table")],
              ] as const
            ).map(([id, Icon, label]) => (
              <button
                key={id}
                type="button"
                onClick={() => setDisplay(id)}
                className={cn(
                  "flex h-6 items-center gap-1 rounded px-2 text-[11.5px] transition-colors",
                  display === id
                    ? "bg-surface font-medium text-foreground shadow-soft"
                    : "text-muted-foreground hover:text-foreground"
                )}
              >
                <Icon size={12} />
                {label}
              </button>
            ))}
          </div>
        )}
      </div>

      {mode === "find" && (
        <>
          <form
            className="space-y-2 border-b border-border p-3"
            onSubmit={(event) => {
              event.preventDefault();
              search(filter.trim() || "{}", 0, [], sortSpec, projectionSpec);
            }}
          >
            <div className="flex items-end gap-2">
              <label className="flex min-w-0 flex-1 flex-col gap-1 text-xs text-muted-foreground">
                {t("mongo.filter")}
                <textarea
                  className={jsonField}
                  rows={2}
                  value={filter}
                  onChange={(event) => setFilter(event.target.value)}
                />
              </label>
              <Button
                type="submit"
                size="sm"
                variant="primary"
                disabled={busy}
              >
                <Search size={14} />
                {t("mongo.find")}
              </Button>
              {writable && (
                <Button
                  type="button"
                  size="sm"
                  disabled={busy}
                  onClick={() => openEditor(null)}
                >
                  <Plus size={14} />
                  {t("mongo.new")}
                </Button>
              )}
            </div>
            <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
              <label className="flex items-center gap-2 text-xs text-muted-foreground">
                <span className="shrink-0">{t("mongo.sort")}</span>
                <Input
                  value={sortSpec}
                  placeholder='{ "_id": -1 }'
                  className="h-7 font-mono text-xs"
                  onChange={(e) => setSortSpec(e.target.value)}
                />
              </label>
              <label className="flex items-center gap-2 text-xs text-muted-foreground">
                <span className="shrink-0">{t("mongo.projection")}</span>
                <Input
                  value={projectionSpec}
                  placeholder='{ "name": 1 }'
                  className="h-7 font-mono text-xs"
                  onChange={(e) => setProjectionSpec(e.target.value)}
                />
              </label>
            </div>
          </form>
          {error && (
            <p role="alert" className="break-words px-3 pt-2 text-sm text-danger">
              {error}
            </p>
          )}
          <div
            className="min-h-0 flex-1 space-y-2 overflow-auto p-3"
            aria-busy={busy}
          >
            {!page?.documents.length && (
              <p className="text-sm text-muted-foreground">
                {busy
                  ? t("common.loading")
                  : page
                  ? t("mongo.empty")
                  : t("mongo.ready")}
              </p>
            )}
            {display === "json" &&
              page?.documents.map((doc, index) => (
                <article
                  key={page.skip + index}
                  className="rounded-md border border-border bg-surface p-3"
                >
                  <pre className="max-h-72 overflow-auto whitespace-pre-wrap break-all font-mono text-xs">
                    {doc}
                  </pre>
                  {writable && (
                    <div className="mt-2 flex gap-2">
                      <Button
                        size="sm"
                        disabled={busy}
                        onClick={() => openEditor(doc)}
                      >
                        {t("common.edit")}
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        onClick={() => setDeleting(doc)}
                      >
                        {t("common.delete")}
                      </Button>
                    </div>
                  )}
                </article>
              ))}
            {display === "table" && findTable && page && page.documents.length > 0 && (
              <MongoDocumentTable
                columns={findTable.columns}
                rows={findTable.rows}
                rawDocs={page.documents}
                writable={writable}
                busy={busy}
                onEdit={openEditor}
                onDelete={setDeleting}
              />
            )}
          </div>
          {page && (
            <footer className="flex items-center justify-end gap-2 border-t border-border px-3 py-1.5">
              <span className="mr-auto text-xs text-muted-foreground">
                {page.documents.length ? page.skip + 1 : 0}–
                {page.skip + page.documents.length}
                {page.totalCount != null &&
                  ` / ${page.totalCount.toLocaleString()}`}
              </span>
              <Button
                size="sm"
                disabled={busy || !previousOffsets.length}
                onClick={() =>
                  search(
                    page.filter,
                    previousOffsets.at(-1) ?? 0,
                    previousOffsets.slice(0, -1),
                    page.sort,
                    page.projection
                  )
                }
              >
                <ChevronLeft size={14} />
                {t("common.prev")}
              </Button>
              <Button
                size="sm"
                disabled={busy || !page.more}
                onClick={() =>
                  search(
                    page.filter,
                    page.skip + page.documents.length,
                    [...previousOffsets, page.skip],
                    page.sort,
                    page.projection
                  )
                }
              >
                {t("common.next")}
                <ChevronRight size={14} />
              </Button>
            </footer>
          )}
        </>
      )}

      {mode === "aggregate" && (
        <>
          <form
            className="flex items-end gap-2 border-b border-border p-3"
            onSubmit={(event) => {
              event.preventDefault();
              runAggregate();
            }}
          >
            <label className="flex min-w-0 flex-1 flex-col gap-1 text-xs text-muted-foreground">
              {t("mongo.pipeline")}
              <textarea
                aria-label={t("mongo.pipeline")}
                className={jsonField}
                rows={4}
                spellCheck={false}
                value={pipeline}
                onChange={(e) => setPipeline(e.target.value)}
              />
            </label>
            <Button type="submit" size="sm" variant="primary" disabled={busy}>
              <Play size={14} />
              {t("mongo.run_pipeline")}
            </Button>
          </form>
          {error && (
            <p role="alert" className="break-words px-3 pt-2 text-sm text-danger">
              {error}
            </p>
          )}
          <div
            className="min-h-0 flex-1 space-y-2 overflow-auto p-3"
            aria-busy={busy}
          >
            {!aggDocs?.length && (
              <p className="text-sm text-muted-foreground">
                {busy
                  ? t("common.loading")
                  : aggDocs
                  ? t("mongo.empty")
                  : t("mongo.pipeline_ready")}
              </p>
            )}
            {display === "json" &&
              aggDocs?.map((doc, idx) => (
                <article
                  key={idx}
                  className="rounded-md border border-border bg-surface p-3"
                >
                  <pre className="max-h-72 overflow-auto whitespace-pre-wrap break-all font-mono text-xs">
                    {doc}
                  </pre>
                </article>
              ))}
            {display === "table" && aggTable && aggDocs && aggDocs.length > 0 && (
              <MongoDocumentTable
                columns={aggTable.columns}
                rows={aggTable.rows}
                rawDocs={aggDocs}
                writable={false}
                busy={busy}
              />
            )}
          </div>
          {aggDocs && (
            <footer className="flex items-center justify-between border-t border-border px-3 py-1.5 text-xs text-muted-foreground">
              <span>
                {aggDocs.length}
                {aggMore ? "+" : ""}
              </span>
            </footer>
          )}
        </>
      )}

      {mode === "indexes" && (
        <div className="flex min-h-0 flex-1 flex-col">
          <div className="flex items-center gap-2 border-b border-border px-3 py-2">
            <Button size="sm" variant="ghost" disabled={busy} onClick={loadIndexes}>
              <RefreshCw size={13} />
              {t("common.refresh")}
            </Button>
            {writable && (
              <Button
                size="sm"
                variant="primary"
                disabled={busy}
                onClick={() => {
                  setIdxError("");
                  setCreateIdxOpen(true);
                }}
              >
                <Plus size={13} />
                {t("mongo.new_index")}
              </Button>
            )}
          </div>
          {error && (
            <p role="alert" className="break-words px-3 pt-2 text-sm text-danger">
              {error}
            </p>
          )}
          <div className="min-h-0 flex-1 overflow-auto p-3">
            <table className="w-full border-collapse text-left text-xs">
              <thead>
                <tr className="border-b border-border text-[11px] uppercase tracking-wider text-muted-foreground">
                  <th className="px-2.5 py-2">{t("mongo.index.name")}</th>
                  <th className="px-2.5 py-2">{t("mongo.index.keys")}</th>
                  <th className="px-2.5 py-2">{t("mongo.index.flags")}</th>
                  {writable && <th className="px-2.5 py-2 text-right" />}
                </tr>
              </thead>
              <tbody className="divide-y divide-border/60">
                {indexes.map((ix) => (
                  <tr key={ix.name} className="hover:bg-accent/30">
                    <td className="px-2.5 py-2 font-mono font-medium">
                      {ix.name}
                    </td>
                    <td className="px-2.5 py-2 font-mono text-muted-foreground">
                      {ix.keys}
                    </td>
                    <td className="px-2.5 py-2">
                      <div className="flex flex-wrap gap-1">
                        {ix.name === "_id_" && (
                          <span className="rounded bg-brand/15 px-1.5 py-0.5 text-[10px] font-semibold text-brand">
                            PK
                          </span>
                        )}
                        {ix.unique && (
                          <span className="rounded bg-emerald-500/15 px-1.5 py-0.5 text-[10px] font-semibold text-emerald-600 dark:text-emerald-400">
                            UNIQUE
                          </span>
                        )}
                        {ix.sparse && (
                          <span className="rounded bg-surface-muted px-1.5 py-0.5 text-[10px] text-muted-foreground">
                            SPARSE
                          </span>
                        )}
                        {ix.ttl_seconds != null && (
                          <span className="rounded bg-warning/15 px-1.5 py-0.5 text-[10px] text-warning">
                            TTL {ix.ttl_seconds}s
                          </span>
                        )}
                      </div>
                    </td>
                    {writable && (
                      <td className="px-2.5 py-2 text-right">
                        {ix.name !== "_id_" && (
                          <Button
                            size="sm"
                            variant="ghost"
                            disabled={busy}
                            onClick={() => setDropIdxTarget(ix.name)}
                            className="text-danger hover:text-danger"
                          >
                            {t("common.delete")}
                          </Button>
                        )}
                      </td>
                    )}
                  </tr>
                ))}
                {indexesLoaded && indexes.length === 0 && (
                  <tr>
                    <td
                      colSpan={writable ? 4 : 3}
                      className="px-3 py-6 text-center text-muted-foreground"
                    >
                      {t("mongo.empty")}
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
        </div>
      )}

      <Modal
        open={!!editor}
        title={editor?.original ? t("common.edit") : t("mongo.new")}
        closeDisabled={busy}
        onClose={() => setEditor(null)}
        footer={
          <div className="flex justify-end gap-2">
            <Button disabled={busy} onClick={() => setEditor(null)}>
              {t("common.cancel")}
            </Button>
            <Button
              variant="primary"
              disabled={busy || !editor?.draft.trim()}
              onClick={save}
            >
              {t("common.save")}
            </Button>
          </div>
        }
      >
        <textarea
          aria-label={t("mongo.document")}
          className={jsonField}
          rows={12}
          spellCheck={false}
          value={editor?.draft ?? ""}
          onChange={(event) =>
            setEditor((prev) => prev && { ...prev, draft: event.target.value })
          }
        />
        {editError && (
          <p role="alert" className="mt-2 break-words text-sm text-danger">
            {editError}
          </p>
        )}
      </Modal>

      <Modal
        open={createIdxOpen}
        title={t("mongo.new_index")}
        closeDisabled={busy}
        onClose={() => setCreateIdxOpen(false)}
        width={460}
        footer={
          <div className="flex justify-end gap-2">
            <Button disabled={busy} onClick={() => setCreateIdxOpen(false)}>
              {t("common.cancel")}
            </Button>
            <Button
              variant="primary"
              disabled={busy || !idxKeys.trim()}
              onClick={submitCreateIndex}
            >
              {t("common.create")}
            </Button>
          </div>
        }
      >
        <div className="space-y-3">
          <div>
            <Label required>{t("mongo.index.keys")}</Label>
            <Input
              value={idxKeys}
              onChange={(e) => setIdxKeys(e.target.value)}
              placeholder='{ "email": 1 }'
              className="font-mono text-xs"
            />
          </div>
          <div>
            <Label>{t("mongo.index.name")}</Label>
            <Input
              value={idxName}
              onChange={(e) => setIdxName(e.target.value)}
              placeholder="idx_email_1"
            />
          </div>
          <div className="flex items-center gap-4 text-xs">
            <label className="flex cursor-pointer items-center gap-1.5">
              <input
                type="checkbox"
                checked={idxUnique}
                onChange={(e) => setIdxUnique(e.target.checked)}
                className="h-3.5 w-3.5 accent-brand"
              />
              UNIQUE
            </label>
            <label className="flex cursor-pointer items-center gap-1.5">
              <input
                type="checkbox"
                checked={idxSparse}
                onChange={(e) => setIdxSparse(e.target.checked)}
                className="h-3.5 w-3.5 accent-brand"
              />
              SPARSE
            </label>
          </div>
          {idxError && (
            <p role="alert" className="break-words text-xs text-danger">
              {idxError}
            </p>
          )}
        </div>
      </Modal>

      <ConfirmDialog
        open={deleting !== null}
        onClose={() => setDeleting(null)}
        onConfirm={remove}
        danger
        title={t("mongo.delete_title")}
        message={t("mongo.delete_message") + " " + database + "." + collection}
        confirmLabel={t("common.delete")}
        cancelLabel={t("common.cancel")}
      />

      <ConfirmDialog
        open={dropIdxTarget !== null}
        onClose={() => setDropIdxTarget(null)}
        onConfirm={confirmDropIndex}
        danger
        title={t("mongo.drop_index")}
        message={dropIdxTarget ?? ""}
        confirmLabel={t("common.delete")}
        cancelLabel={t("common.cancel")}
      />
    </section>
  );
}

function MongoDocumentTable({
  columns,
  rows,
  rawDocs,
  writable,
  busy,
  onEdit,
  onDelete,
}: {
  columns: string[];
  rows: Array<Record<string, unknown>>;
  rawDocs: string[];
  writable: boolean;
  busy: boolean;
  onEdit?: (doc: string) => void;
  onDelete?: (doc: string) => void;
}) {
  const t = useT();
  return (
    <div className="overflow-auto rounded-md border border-border">
      <table className="w-full border-collapse text-left font-mono text-xs">
        <thead className="sticky top-0 bg-surface text-[11px] text-muted-foreground">
          <tr className="border-b border-border">
            {columns.map((c) => (
              <th key={c} className="whitespace-nowrap px-2.5 py-1.5 font-medium">
                {c}
              </th>
            ))}
            {writable && <th className="px-2.5 py-1.5" />}
          </tr>
        </thead>
        <tbody className="divide-y divide-border/60">
          {rows.map((rec, idx) => (
            <tr key={idx} className="hover:bg-accent/30">
              {columns.map((c) => {
                const formatted = formatCellValue(rec[c]);
                return (
                  <td
                    key={c}
                    title={formatted}
                    className="max-w-[260px] truncate px-2.5 py-1.5"
                  >
                    {rec[c] === null ? (
                      <span className="italic text-muted-foreground/60">null</span>
                    ) : (
                      formatted
                    )}
                  </td>
                );
              })}
              {writable && onEdit && onDelete && (
                <td className="whitespace-nowrap px-2 py-1 text-right">
                  <div className="inline-flex gap-1">
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy}
                      onClick={() => onEdit(rawDocs[idx])}
                    >
                      {t("common.edit")}
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy}
                      onClick={() => onDelete(rawDocs[idx])}
                    >
                      {t("common.delete")}
                    </Button>
                  </div>
                </td>
              )}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
