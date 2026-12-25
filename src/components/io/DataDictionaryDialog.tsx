import { useEffect, useRef, useState } from "react";
import { save as saveDialog } from "@tauri-apps/plugin-dialog";
import {
  AlertTriangle,
  BookOpen,
  CheckCircle2,
  FolderOpen,
  Loader2,
} from "lucide-react";
import { Modal } from "@/components/ui/Modal";
import { Button } from "@/components/ui/Button";
import { Input, Label, Select } from "@/components/ui/Field";
import { api } from "@/lib/api";
import type { DictionaryFormat, DictionaryReport } from "@/types";
import { useT } from "@/store/i18n";

interface Props {
  open: boolean;
  connectionId: string;
  database: string;
  schema?: string;
  onClose: () => void;
}

export function DataDictionaryDialog({
  open,
  connectionId,
  database,
  schema,
  onClose,
}: Props) {
  const t = useT();
  const [format, setFormat] = useState<DictionaryFormat>("markdown");
  const [path, setPath] = useState("");
  const [running, setRunning] = useState(false);
  const [report, setReport] = useState<DictionaryReport | null>(null);
  const [error, setError] = useState<string | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (!open) return;
    setPath("");
    setReport(null);
    setError(null);
  }, [open, connectionId, database, schema]);

  const pickPath = async () => {
    const ext = format === "markdown" ? "md" : "html";
    const safeName = (database || "schema").replace(/[^\w.-]+/g, "_");
    const picked = await saveDialog({
      defaultPath: `${safeName}-dictionary.${ext}`,
      filters: [
        {
          name: format === "markdown" ? "Markdown" : "HTML",
          extensions: [ext],
        },
      ],
    });
    if (typeof picked === "string" && mountedRef.current) setPath(picked);
  };

  const run = async () => {
    if (!path.trim()) {
      setError(t("export.err.path"));
      return;
    }
    setRunning(true);
    setError(null);
    setReport(null);
    try {
      const rep = await api.exportDataDictionary(
        connectionId,
        format,
        path.trim(),
        schema
      );
      if (mountedRef.current) setReport(rep);
    } catch (e) {
      if (mountedRef.current) setError(String(e));
    } finally {
      if (mountedRef.current) setRunning(false);
    }
  };

  return (
    <Modal
      open={open}
      onClose={onClose}
      closeDisabled={running}
      title={t("dict.title", { target: database })}
      width={500}
      footer={
        <>
          <div className="mr-auto flex items-center gap-2 text-[12px]">
            {running && (
              <span className="flex items-center gap-1.5 text-muted-foreground">
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
                {t("common.exporting")}
              </span>
            )}
            {report && (
              <span className="flex items-center gap-1.5 text-success">
                <CheckCircle2 className="h-3.5 w-3.5 shrink-0" />
                {t("dict.done", {
                  tables: report.tables_documented,
                  views: report.views_documented,
                  bytes: formatBytes(report.bytes),
                })}
              </span>
            )}
            {error && (
              <span className="flex items-center gap-1.5 text-danger">
                <AlertTriangle className="h-3.5 w-3.5 shrink-0" />
                <span className="max-w-[260px] truncate">{error}</span>
              </span>
            )}
          </div>
          <Button variant="ghost" onClick={onClose} disabled={running}>
            {report ? t("common.done") : t("common.cancel")}
          </Button>
          <Button variant="primary" onClick={() => void run()} disabled={running}>
            <BookOpen className="h-3.5 w-3.5" />
            {t("export.btn.export")}
          </Button>
        </>
      }
    >
      <div className="grid grid-cols-[150px_1fr] items-end gap-3">
        <div>
          <Label>{t("export.format")}</Label>
          <Select
            value={format}
            disabled={running}
            onChange={(e) => setFormat(e.target.value as DictionaryFormat)}
          >
            <option value="markdown">Markdown (.md)</option>
            <option value="html">HTML (.html)</option>
          </Select>
        </div>
        <div>
          <Label required>{t("export.destination")}</Label>
          <div className="flex gap-2">
            <Input
              value={path}
              disabled={running}
              onChange={(e) => setPath(e.target.value)}
              placeholder={`/path/to/${database || "schema"}-dictionary.${format === "markdown" ? "md" : "html"}`}
            />
            <Button onClick={() => void pickPath()} disabled={running}>
              <FolderOpen className="h-3.5 w-3.5" />
              {t("common.browse")}
            </Button>
          </div>
        </div>
      </div>
    </Modal>
  );
}

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB"];
  let v = n / 1024;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u++;
  }
  return `${v.toFixed(v < 10 ? 1 : 0)} ${units[u]}`;
}
