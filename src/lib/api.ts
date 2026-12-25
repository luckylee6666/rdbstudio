import type { ModelReversePreview, ModelSourceTable } from "./modelReverse";
import type { ModelRecord, ModelSummary, SaveModel } from "./offlineModel";
import type { AnalysisPreset, AnalysisPresetSummary, SaveAnalysisPreset } from "./analysisPresets";
import { invoke } from "@tauri-apps/api/core";
import type { QueryParameter } from "./queryParameters";
import type { ParameterPreset, ParameterPresetSummary, SaveParameterPreset } from "./parameterPresets";
import type {
  AlterPlan,
  ColumnInfo,
  ConnectionConfig,
  ConnectionSummary,
  CsvPreview,
  DataGenOptions,
  DataGenPreview,
  DataGenReport,
  DesignerChange,
  DictionaryFormat,
  DictionaryReport,
  EditBatch,
  EditResult,
  ExportOptions,
  ExportReport,
  ImportCsvOptions,
  ImportReport,
  McpAuthorization,
  McpStatus,
  MongoIndexInfo,
  NavicatImportPreview,
  ScanPage,
  ServerMonitorSnapshot,
  Snippet,
  TableDescription,
  TableQuery,
  TreeEntry,
} from "@/types";

export interface QueryColumn {
  name: string;
  data_type: string;
}

export interface QueryResult {
  columns: QueryColumn[];
  rows: unknown[][];
  rows_affected: number | null;
  elapsed_ms: number;
  /** SELECT produced more rows than the backend cap; the tail was dropped. */
  truncated: boolean;
}
export interface MongoFindResult {
  documents: string[];
  has_more: boolean;
  total_count?: number | null;
}

export interface ParameterSetSummary { index: number; first_result: number; result_count: number; statements: number; affected: number }
export type ParameterBatchOutcome = ScriptOutcome & { sets: ParameterSetSummary[]; failed_set: number | null };

/** Result of an atomic multi-statement run — mirrors Rust's ScriptOutcome. */
export type ScriptOutcome =
  | {
      status: "ok";
      result: QueryResult;
      results?: QueryResult[];
      total_affected: number;
      statements: number;
    }
  | {
      status: "failed";
      failed_index: number;
      statements: number;
      error: string;
      /**
       * What survived the failure. `partial`: MySQL commits DDL implicitly, so
       * an `ALTER TABLE` earlier in the script (including one run through
       * `PREPARE` / `EXECUTE`) is already applied. `self_managed`: the script
       * drives its own BEGIN/COMMIT, so rdbstudio rolled back nothing.
       */
      rollback: "complete" | "partial" | "self_managed";
    };

export interface DumpReport {
  path: string;
  bytes: number;
  elapsed_ms: number;
}

export interface RestoreReport {
  elapsed_ms: number;
}

export interface HistoryEntry {
  id: string;
  connection_id: string;
  sql: string;
  elapsed_ms: number;
  row_count: number | null;
  rows_affected: number | null;
  error: string | null;
  at: string;
}

export const api = {
  previewReverseModel: (id: string, tables: ModelSourceTable[]) => invoke<ModelReversePreview>("preview_reverse_model", { id, tables }),
  listOfflineModels: () => invoke<ModelSummary[]>("list_offline_models"),
  getOfflineModel: (id: string) => invoke<ModelRecord>("get_offline_model", { id }),
  saveOfflineModel: (request: SaveModel) => invoke<ModelRecord>("save_offline_model", { request }),
  renameOfflineModel: (id: string, revision: string, name: string) => invoke<ModelRecord>("rename_offline_model", { id, revision, name }),
  deleteOfflineModel: (id: string, revision: string) => invoke<void>("delete_offline_model", { id, revision }),

  appVersion: () => invoke<string>("app_version"),

  listConnections: () => invoke<ConnectionConfig[]>("list_connections"),
  saveConnection: (config: ConnectionConfig) =>
    invoke<ConnectionConfig>("save_connection", { config }),
  previewNavicatConnections: (path: string) =>
    invoke<NavicatImportPreview>("preview_navicat_connections", { path }),
  deleteConnection: (id: string) =>
    invoke<boolean>("delete_connection", { id }),
  testConnection: (config: ConnectionConfig) =>
    invoke<string>("test_connection", { config }),

  connect: (id: string) => invoke<ConnectionSummary>("connect", { id }),
  disconnect: (id: string) => invoke<void>("disconnect", { id }),
  connectionStatus: (id: string) =>
    invoke<ConnectionSummary>("connection_status", { id }),

  mcpStatus: () => invoke<McpStatus>("mcp_status"),
  startMcp: () => invoke<McpStatus>("start_mcp"),
  stopMcp: () => invoke<McpStatus>("stop_mcp"),
  revokeMcpAuthorizations: () =>
    invoke<McpStatus>("revoke_mcp_authorizations"),
  createMcpAuthorization: (id: string, ttlMinutes = 60) =>
    invoke<McpAuthorization>("create_mcp_authorization", { id, ttlMinutes }),

  listDatabases: (id: string) => invoke<string[]>("list_databases", { id }),
  listSchemas: (id: string, database?: string) =>
    invoke<string[]>("list_schemas", { id, database: database ?? null }),
  listTables: (id: string, schema?: string) =>
    invoke<TreeEntry[]>("list_tables", { id, schema: schema ?? null }),
  queryBuilderStarWidth: (id: string, table: string, schema?: string) =>
    invoke<number | null>("query_builder_star_width", { id, table, schema: schema ?? null }),
  listColumns: (id: string, table: string, schema?: string) =>
    invoke<ColumnInfo[]>("list_columns", { id, table, schema: schema ?? null }),
  scanRedisKeys: (id: string, cursor: number, limit?: number) =>
    invoke<ScanPage>("scan_redis_keys", {
      id,
      cursor,
      limit: limit ?? null,
    }),

  executeQuery: (
    id: string,
    sql: string,
    queryId?: string,
    sessionId?: string,
    opts?: { recordHistory?: boolean }
  ) =>
    invoke<QueryResult>("execute_query", {
      id,
      sql,
      queryId: queryId ?? null,
      ...(sessionId ? { sessionId } : {}),
      ...(opts?.recordHistory === false ? { recordHistory: false } : {}),
    }),
  /** IoTDB's native RPC endpoint is deliberately read-only in the desktop UI. */
  iotdbQuery: (id: string, sql: string) =>
    invoke<QueryResult>("iotdb_query", { connectionId: id, sql }),
  mongodbListCollections: (id: string, database: string) => invoke<string[]>("mongodb_list_collections", { id, database }),
  mongodbFind: (
    id: string,
    database: string,
    collection: string,
    filter: string,
    skip: number,
    limit: number,
    opts?: { sort?: string; projection?: string }
  ) =>
    invoke<MongoFindResult>("mongodb_find", {
      id,
      database,
      collection,
      filter,
      skip,
      limit,
      ...(opts?.sort ? { sort: opts.sort } : {}),
      ...(opts?.projection ? { projection: opts.projection } : {}),
    }),
  mongodbAggregate: (id: string, database: string, collection: string, pipeline: string) =>
    invoke<MongoFindResult>("mongodb_aggregate", { id, database, collection, pipeline }),
  mongodbListIndexes: (id: string, database: string, collection: string) =>
    invoke<MongoIndexInfo[]>("mongodb_list_indexes", { id, database, collection }),
  mongodbCreateIndex: (
    id: string,
    database: string,
    collection: string,
    keys: string,
    opts?: { name?: string; unique?: boolean; sparse?: boolean }
  ) =>
    invoke<void>("mongodb_create_index", {
      id,
      database,
      collection,
      keys,
      name: opts?.name || null,
      unique: opts?.unique ?? false,
      sparse: opts?.sparse ?? false,
    }),
  mongodbDropIndex: (id: string, database: string, collection: string, name: string) =>
    invoke<void>("mongodb_drop_index", { id, database, collection, name }),
  mongodbCreateCollection: (id: string, database: string, collection: string) =>
    invoke<void>("mongodb_create_collection", { id, database, collection }),
  mongodbDropCollection: (id: string, database: string, collection: string) =>
    invoke<void>("mongodb_drop_collection", { id, database, collection }),
  mongodbInsert: (id: string, database: string, collection: string, document: string) => invoke<void>("mongodb_insert", { id, database, collection, document }),
  mongodbReplace: (id: string, database: string, collection: string, original: string, document: string) => invoke<void>("mongodb_replace", { id, database, collection, original, document }),
  mongodbDelete: (id: string, database: string, collection: string, original: string) => invoke<void>("mongodb_delete", { id, database, collection, original }),
  queryParameterNames: (id: string, sqls: string[], sessionId: string, queryId: string, sourceScript = false, futureSets = false) =>
    invoke<{ names: string[]; generation: number }>("query_parameter_names", { id, sqls, sessionId, queryId, ...(sourceScript ? { sourceScript: true } : {}), ...(futureSets ? { futureSets: true } : {}) }),
  executeParameterBatch: (id: string, request: { source: string; sets: QueryParameter[][]; sessionId: string; queryId: string; atomic: boolean; generation?: number }) =>
    invoke<ParameterBatchOutcome>("execute_parameter_batch", { id, request }),
  executeParameterQuery: (id: string, request: { sqls: string[]; parameters: QueryParameter[]; sessionId: string; queryId: string; atomic: boolean; generation?: number; sourceScript?: boolean }) =>
    invoke<ScriptOutcome>("execute_parameter_query", { id, request }),
  /**
   * Runs every statement on one connection. `atomic` wraps them in a
   * transaction; pass false when the script has its own BEGIN/COMMIT.
   */
  executeScript: (
    id: string,
    sqls: string[],
    queryId?: string,
    atomic = true,
    sessionId?: string,
    sourceScript = false
  ) =>
    invoke<ScriptOutcome>("execute_script", {
      id,
      sqls,
      queryId: queryId ?? null,
      atomic,
      ...(sourceScript ? { sourceScript: true } : {}),
      ...(sessionId ? { sessionId } : {}),
    }),
  closeEditorSession: (sessionId: string) => invoke<void>("close_editor_session", { sessionId }),
  attachEditorPlan: (id: string, sourceSessionId: string, planSessionId: string, sourceIdentity: string) => invoke<void>("attach_editor_plan", { id, sourceSessionId, planSessionId, sourceIdentity }),
  editorSessionIdentity: (id: string, sessionId: string) => invoke<string>("editor_session_identity", { id, sessionId }),
  editorSessionStatus: (sessionId: string) => invoke<{ connected: boolean; in_transaction: boolean; needs_reset?: boolean }>("editor_session_status", { sessionId }),
  redisRenameMember: (
    id: string,
    key: string,
    kind: "hash" | "set" | "zset",
    oldName: string,
    newName: string
  ) =>
    invoke<void>("redis_rename_member", { id, key, kind, oldName, newName }),
  redisCreateKey: (
    id: string,
    key: string,
    kind: "string" | "hash" | "list" | "set" | "zset",
    value: string,
    options?: { field?: string; score?: number; ttlSecs?: number }
  ) =>
    invoke<void>("redis_create_key", {
      id,
      key,
      kind,
      value,
      field: options?.field ?? null,
      score: options?.score ?? null,
      ttlSecs: options?.ttlSecs ?? null,
    }),
  redisRenameKey: (id: string, key: string, newKey: string) =>
    invoke<void>("redis_rename_key", { id, key, newKey }),
  redisSetTtl: (id: string, key: string, ttlSecs: number | null) =>
    invoke<boolean>("redis_set_ttl", { id, key, ttlSecs }),
  redisDeleteMember: (
    id: string,
    key: string,
    kind: "hash" | "set" | "zset",
    member: string
  ) => invoke<number>("redis_delete_member", { id, key, kind, member }),
  redisDeleteKey: (id: string, key: string) =>
    invoke<number>("redis_delete_key", { id, key }),
  cancelQuery: (queryId: string) => invoke<boolean>("cancel_query", { queryId }),
  tableOp: (
    id: string,
    op: "rename" | "truncate" | "copy_structure",
    name: string,
    schema?: string,
    newName?: string
  ) =>
    invoke<void>("table_op", {
      id,
      op,
      name,
      schema: schema ?? null,
      newName: newName ?? null,
    }),
  listHistory: (limit?: number) =>
    invoke<HistoryEntry[]>("list_history", { limit: limit ?? null }),
  clearHistory: () => invoke<void>("clear_history"),

  fetchTableData: (id: string, query: TableQuery) =>
    invoke<QueryResult>("fetch_table_data", { id, query }),
  countTableRows: (id: string, query: TableQuery) =>
    invoke<number>("count_table_rows", { id, query }),
  applyEdits: (id: string, batch: EditBatch) =>
    invoke<EditResult>("apply_edits", { id, batch }),
  previewEdits: (id: string, batch: EditBatch) =>
    invoke<string[]>("preview_edits", { id, batch }),

  describeTable: (id: string, table: string, schema?: string) =>
    invoke<TableDescription>("describe_table", {
      id,
      table,
      schema: schema ?? null,
    }),
  showDdl: (id: string, table: string, schema?: string) =>
    invoke<string>("show_ddl", { id, table, schema: schema ?? null }),
  generateAlterDdl: (
    id: string,
    table: string,
    change: DesignerChange,
    schema?: string
  ) =>
    invoke<AlterPlan>("generate_alter_ddl", {
      id,
      table,
      change,
      schema: schema ?? null,
    }),
  applyAlterDdl: (id: string, statements: string[]) =>
    invoke<string[]>("apply_alter_ddl", { id, statements }),
  dropObject: (id: string, name: string, schema?: string, view = false) =>
    invoke<void>("drop_object", { id, name, schema: schema ?? null, view }),
  getViewDefinition: (id: string, view: string, schema?: string) =>
    invoke<string>("get_view_definition", {
      id,
      view,
      schema: schema ?? null,
    }),
  saveViewDefinition: (
    id: string,
    name: string,
    selectSql: string,
    schema?: string,
    originalName?: string
  ) =>
    invoke<string[]>("save_view_definition", {
      id,
      name,
      selectSql,
      schema: schema ?? null,
      originalName: originalName ?? null,
    }),
  previewGeneratedData: (options: DataGenOptions, limit = 5) =>
    invoke<DataGenPreview>("preview_generated_data", { options, limit }),
  generateTableData: (id: string, options: DataGenOptions) =>
    invoke<DataGenReport>("generate_table_data", { id, options }),
  serverMonitorSnapshot: (id: string) =>
    invoke<ServerMonitorSnapshot>("server_monitor_snapshot", { id }),
  killServerProcess: (id: string, processId: string, cancelOnly = false) =>
    invoke<void>("kill_server_process", { id, processId, cancelOnly }),
  describeSchema: (id: string, schema?: string, limit?: number) =>
    invoke<TableDescription[]>("describe_schema", {
      id,
      schema: schema ?? null,
      limit: limit ?? null,
    }),
  exportDataDictionary: (
    id: string,
    format: DictionaryFormat,
    path: string,
    schema?: string
  ) =>
    invoke<DictionaryReport>("export_data_dictionary", {
      id,
      format,
      path,
      schema: schema ?? null,
    }),

  exportTable: (
    id: string,
    table: string,
    options: ExportOptions,
    schema?: string
  ) =>
    invoke<ExportReport>("export_table", {
      id,
      table,
      options,
      schema: schema ?? null,
    }),
  exportResultXlsx: (
    path: string,
    columns: string[],
    rows: unknown[][],
    sheetName?: string
  ) =>
    invoke<ExportReport>("export_result_xlsx", {
      path,
      sheetName: sheetName ?? null,
      columns,
      rows,
    }),
  importCsv: (id: string, options: ImportCsvOptions) =>
    invoke<ImportReport>("import_csv", { id, options }),
  dumpDatabase: (
    id: string,
    destPath: string,
    database?: string,
    schemaOnly = false,
    operationId?: string
  ) =>
    invoke<DumpReport>("dump_database", {
      id,
      destPath,
      database: database ?? null,
      schemaOnly,
      ...(operationId ? { operationId } : {}),
    }),
  restoreDatabase: (id: string, srcPath: string) =>
    invoke<RestoreReport>("restore_database", { id, srcPath }),
  previewImportFile: (path: string, sheet: string | null, hasHeader: boolean) => invoke<CsvPreview & { sheets: string[] }>("preview_import_file", { path, sheet, hasHeader }),
  importFile: (id: string, options: ImportCsvOptions & { sheet?: string | null }) => invoke<ImportReport>("import_file", { id, options }),
  previewCsv: (path: string, delimiter: string, hasHeader: boolean, limit = 5) =>
    invoke<CsvPreview>("preview_csv", {
      path,
      delimiter,
      hasHeader,
      limit,
    }),
  writeTextFile: (path: string, contents: string) =>
    invoke<void>("write_text_file", { path, contents }),

  listSnippets: () => invoke<Snippet[]>("list_snippets"),
  listAnalysisPresets: () => invoke<AnalysisPresetSummary[]>("list_analysis_presets"),
  getAnalysisPreset: (id: string) => invoke<AnalysisPreset>("get_analysis_preset", { id }),
  saveAnalysisPreset: (request: SaveAnalysisPreset) => invoke<AnalysisPreset>("save_analysis_preset", { request }),
  renameAnalysisPreset: (id: string, revision: string, name: string) => invoke<AnalysisPreset>("rename_analysis_preset", { id, revision, name }),
  deleteAnalysisPreset: (id: string, revision: string) => invoke<void>("delete_analysis_preset", { id, revision }),
  listParameterPresets: () => invoke<ParameterPresetSummary[]>("list_parameter_presets"),
  getParameterPreset: (id: string) => invoke<ParameterPreset>("get_parameter_preset", { id }),
  saveParameterPreset: (request: SaveParameterPreset) => invoke<ParameterPreset>("save_parameter_preset", { request }),
  renameParameterPreset: (id: string, revision: string, name: string) => invoke<ParameterPreset>("rename_parameter_preset", { id, revision, name }),
  deleteParameterPreset: (id: string, revision: string) => invoke<void>("delete_parameter_preset", { id, revision }),
  saveSnippet: (snippet: Snippet) =>
    invoke<Snippet>("save_snippet", { snippet }),
  deleteSnippet: (id: string) =>
    invoke<boolean>("delete_snippet", { id }),
};
