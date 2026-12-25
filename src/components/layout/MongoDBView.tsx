import { useEffect, useId, useRef, useState } from "react";
import { ChevronLeft, ChevronRight, Plus, Search } from "lucide-react";
import { Button } from "@/components/ui/Button";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";
import { Input } from "@/components/ui/Field";
import { Modal } from "@/components/ui/Modal";
import { api } from "@/lib/api";
import { useConnections } from "@/store/connections";
import { useT } from "@/store/i18n";
import type { WorkspaceTab } from "@/types";

const PAGE_SIZE = 50;
const jsonField = "w-full resize-y rounded-md border border-border bg-surface p-2 font-mono text-xs text-foreground outline-none focus:border-brand";

export function MongoDBView({ tab }: { tab: WorkspaceTab }) {
  const cfg = useConnections(s => s.list.find(c => c.id === tab.connectionId));
  const status = useConnections(s => tab.connectionId ? s.status[tab.connectionId] : undefined);
  const connect = useConnections(s => s.connect);
  const t = useT();
  if (!cfg || cfg.driver !== "mongodb") {
    return <p className="p-4 text-sm text-muted-foreground">{t("mongo.reconnect")}</p>;
  }
  if (status !== "connected") {
    return (
      <div className="flex items-center gap-3 p-4 text-sm text-muted-foreground">
        <span>{t("mongo.reconnect")}</span>
        <Button size="sm" variant="primary" disabled={status === "connecting"} onClick={() => void connect(cfg.id).catch(() => {})}>
          {status === "connecting" ? t("common.loading") : t("common.connect")}
        </Button>
      </div>
    );
  }
  return <MongoNamespace key={cfg.id} connectionId={cfg.id} writable={!cfg.read_only} />;
}

function MongoNamespace({ connectionId, writable }: { connectionId: string; writable: boolean }) {
  const t = useT();
  const listId = useId();
  const [database, setDatabase] = useState("");
  const [collection, setCollection] = useState("");
  const [databases, setDatabases] = useState<string[]>([]);
  const [collections, setCollections] = useState<string[]>([]);
  const [dbError, setDbError] = useState("");
  const [collectionError, setCollectionError] = useState("");

  useEffect(() => {
    let active = true;
    api.listDatabases(connectionId).then(
      names => { if (active) setDatabases(names); },
      cause => { if (active) setDbError(String(cause)); },
    );
    return () => { active = false; };
  }, [connectionId]);

  useEffect(() => {
    if (!database) return;
    let active = true;
    // The field also accepts a new database name. Wait until typing pauses.
    const timer = window.setTimeout(() => {
      api.mongodbListCollections(connectionId, database).then(
        names => { if (active) setCollections(names); },
        cause => { if (active) setCollectionError(String(cause)); },
      );
    }, 180);
    return () => { active = false; window.clearTimeout(timer); };
  }, [connectionId, database]);

  function rememberNamespace() {
    setDatabases(names => names.includes(database) ? names : [...names, database].sort());
    setCollections(names => names.includes(collection) ? names : [...names, collection].sort());
  }

  return (
    <div className="flex h-full min-h-0 flex-col bg-background">
      <header className="flex flex-wrap items-end gap-3 border-b border-border bg-surface/40 px-4 py-3">
        <label className="min-w-32 flex-1 text-xs text-muted-foreground">
          {t("mongo.database")}
          <Input list={listId + "-db"} value={database} onChange={event => {
            setDatabase(event.target.value);
            setCollection("");
            setCollections([]);
            setCollectionError("");
          }} />
          <datalist id={listId + "-db"}>{databases.map(name => <option key={name} value={name} />)}</datalist>
        </label>
        <label className="min-w-32 flex-1 text-xs text-muted-foreground">
          {t("mongo.collection")}
          <Input list={listId + "-collections"} value={collection} disabled={!database}
            onChange={event => setCollection(event.target.value)} />
          <datalist id={listId + "-collections"}>{collections.map(name => <option key={name} value={name} />)}</datalist>
        </label>
      </header>
      {(dbError || collectionError) && <p role="alert" className="px-4 pt-2 text-xs text-danger">{dbError || collectionError}</p>}
      {database && collection ? (
        <DocumentList key={JSON.stringify([database, collection, writable])}
          connectionId={connectionId} database={database} collection={collection}
          writable={writable} onInsert={rememberNamespace} />
      ) : <p className="p-4 text-sm text-muted-foreground">{t("mongo.pick")}</p>}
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

function DocumentList({ connectionId, database, collection, writable, onInsert }: DocumentsProps) {
  const t = useT();
  const [filter, setFilter] = useState("{}");
  const [previousOffsets, setPreviousOffsets] = useState<number[]>([]);
  const [page, setPage] = useState<{ filter: string; skip: number; documents: string[]; more: boolean } | null>(null);
  const [editor, setEditor] = useState<{ original: string | null; draft: string } | null>(null);
  const [deleting, setDeleting] = useState<string | null>(null);
  const [error, setError] = useState("");
  const [editError, setEditError] = useState("");
  const [busy, setBusy] = useState(false);
  const running = useRef(false);
  const generation = useRef(0);
  useEffect(() => () => { generation.current++; }, []);

  async function readPage(query: string, skip: number, request: number, history: number[]) {
    const result = await api.mongodbFind(connectionId, database, collection, query, skip, PAGE_SIZE);
    if (request !== generation.current) return;
    if (!result.documents.length && skip > 0) {
      // The last document on the last page may just have been deleted.
      await readPage(query, 0, request, []);
      return;
    }
    setPreviousOffsets(history);
    setPage({ filter: query, skip, documents: result.documents, more: result.has_more });
  }

  async function perform(operation: (request: number) => Promise<void>, onError = setError) {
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

  function search(query: string, skip: number, history: number[] = []) {
    void perform(request => readPage(query, skip, request, history));
  }

  async function refreshAfterWrite(request: number) {
    if (request !== generation.current) return;
    // A failed refresh after a successful write must never replay that write.
    setPage(null);
    try {
      await readPage(page?.filter ?? "{}", page?.skip ?? 0, request, previousOffsets);
    } catch (cause) {
      if (request === generation.current) setError(String(cause));
    }
  }

  function save() {
    if (!writable || !editor) return;
    void perform(async request => {
      if (editor.original === null) {
        await api.mongodbInsert(connectionId, database, collection, editor.draft);
        if (request === generation.current) onInsert();
      } else {
        await api.mongodbReplace(connectionId, database, collection, editor.original, editor.draft);
      }
      if (request === generation.current) setEditor(null);
      await refreshAfterWrite(request);
    }, setEditError);
  }

  function remove() {
    if (!writable || deleting === null) return;
    const original = deleting;
    setDeleting(null);
    void perform(async request => {
      await api.mongodbDelete(connectionId, database, collection, original);
      await refreshAfterWrite(request);
    });
  }

  function openEditor(original: string | null) {
    setEditError("");
    setEditor({ original, draft: original ?? "{}" });
  }

  return (
    <section className="flex min-h-0 flex-1 flex-col">
      <form className="flex items-end gap-2 border-b border-border p-3" onSubmit={event => {
        event.preventDefault();
        search(filter.trim() || "{}", 0);
      }}>
        <label className="flex min-w-0 flex-1 flex-col gap-1 text-xs text-muted-foreground">
          {t("mongo.filter")}
          <textarea className={jsonField} rows={2} value={filter} onChange={event => setFilter(event.target.value)} />
        </label>
        <Button type="submit" size="sm" variant="primary" disabled={busy}><Search size={14} />{t("mongo.find")}</Button>
        {writable && <Button type="button" size="sm" disabled={busy} onClick={() => openEditor(null)}>
          <Plus size={14} />{t("mongo.new")}
        </Button>}
      </form>
      {error && <p role="alert" className="break-words px-3 pt-2 text-sm text-danger">{error}</p>}
      <div className="min-h-0 flex-1 space-y-2 overflow-auto p-3" aria-busy={busy}>
        {!page?.documents.length && <p className="text-sm text-muted-foreground">
          {busy ? t("common.loading") : page ? t("mongo.empty") : t("mongo.ready")}
        </p>}
        {page?.documents.map((doc, index) => (
          <article key={page.skip + index} className="rounded-md border border-border bg-surface p-3">
            <pre className="max-h-72 overflow-auto whitespace-pre-wrap break-all font-mono text-xs">{doc}</pre>
            {writable && <div className="mt-2 flex gap-2">
              <Button size="sm" disabled={busy} onClick={() => openEditor(doc)}>{t("common.edit")}</Button>
              <Button size="sm" variant="ghost" disabled={busy} onClick={() => setDeleting(doc)}>{t("common.delete")}</Button>
            </div>}
          </article>
        ))}
      </div>
      {page && <footer className="flex items-center justify-end gap-2 border-t border-border px-3 py-1.5">
        <span className="mr-auto text-xs text-muted-foreground">{page.documents.length ? page.skip + 1 : 0}–{page.skip + page.documents.length}</span>
        <Button size="sm" disabled={busy || !previousOffsets.length} onClick={() => search(page.filter, previousOffsets.at(-1) ?? 0, previousOffsets.slice(0, -1))}>
          <ChevronLeft size={14} />{t("common.prev")}
        </Button>
        <Button size="sm" disabled={busy || !page.more} onClick={() => search(page.filter, page.skip + page.documents.length, [...previousOffsets, page.skip])}>
          {t("common.next")}<ChevronRight size={14} />
        </Button>
      </footer>}
      <Modal open={!!editor} title={editor?.original ? t("common.edit") : t("mongo.new")} closeDisabled={busy}
        onClose={() => setEditor(null)} footer={<div className="flex justify-end gap-2">
          <Button disabled={busy} onClick={() => setEditor(null)}>{t("common.cancel")}</Button>
          <Button variant="primary" disabled={busy || !editor?.draft.trim()} onClick={save}>{t("common.save")}</Button>
        </div>}>
        <textarea aria-label={t("mongo.document")} className={jsonField} rows={12} spellCheck={false}
          value={editor?.draft ?? ""} onChange={event => setEditor(prev => prev && { ...prev, draft: event.target.value })} />
        {editError && <p role="alert" className="mt-2 break-words text-sm text-danger">{editError}</p>}
      </Modal>
      <ConfirmDialog open={deleting !== null} onClose={() => setDeleting(null)} onConfirm={remove} danger
        title={t("mongo.delete_title")} message={t("mongo.delete_message") + " " + database + "." + collection}
        confirmLabel={t("common.delete")} cancelLabel={t("common.cancel")} />
    </section>
  );
}
