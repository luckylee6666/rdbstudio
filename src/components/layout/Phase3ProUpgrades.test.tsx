import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { minifySql } from "@/lib/sql";
import {
  parseConnectionsJson,
  serializeConnectionsJson,
} from "@/lib/connectionPortability";
import { FilterBuilder } from "@/components/data/FilterBuilder";
import { buildErSvg } from "@/components/er/ERDiagram";
import { ExportDialog } from "@/components/io/ExportDialog";
import { DataDictionaryDialog } from "@/components/io/DataDictionaryDialog";
import { DataGrid } from "@/components/grid/DataGrid";
import { MongoDBView } from "@/components/layout/MongoDBView";
import { api } from "@/lib/api";
import { useConnections } from "@/store/connections";
import { useI18n } from "@/store/i18n";
import type { ConnectionConfig, TableDescription } from "@/types";

vi.mock("@tanstack/react-virtual", () => ({
  useVirtualizer: ({ count }: { count: number }) => ({
    getTotalSize: () => count * 26,
    getVirtualItems: () =>
      Array.from({ length: count }, (_, index) => ({
        key: index,
        index,
        start: index * 26,
      })),
    scrollToIndex: vi.fn(),
  }),
}));

describe("Phase 3 Navicat Pro upgrades", () => {
  beforeEach(() => {
    clearMocks();
    useI18n.setState({ lang: "en" });
  });

  afterEach(() => {
    clearMocks();
    vi.restoreAllMocks();
  });

  it("minifySql strips line/nested block comments while preserving string literals and dollar quotes", () => {
    const raw = `
      -- leading comment
      SELECT   id,  'hello   -- not a comment',
        /* outer /* nested */ comment */
        $fn$BEGIN
          RETURN 'kept  spaces';
        END;$fn$
      FROM   "my  table"
      WHERE  a = 1;
    `;
    const min = minifySql(raw);
    expect(min).toContain("'hello   -- not a comment'");
    expect(min).toContain("$fn$BEGIN\n          RETURN 'kept  spaces';\n        END;$fn$");
    expect(min).toContain('"my  table"');
    expect(min).not.toContain("leading comment");
    expect(min).not.toContain("nested");
    expect(min).toMatch(/^SELECT id,/);
  });

  it("connection portability strips database and SSH secrets and validates drivers", () => {
    const sample: ConnectionConfig[] = [
      {
        id: "c1",
        name: "Prod PG",
        driver: "postgres",
        host: "db.example.com",
        port: 5432,
        database: "app",
        username: "readonly",
        password: "super-secret-password",
        group: "Prod",
        color: "#0ea5e9",
        read_only: true,
        ssl_mode: "require",
        ssh: {
          host: "bastion.example.com",
          port: 2222,
          username: "ops",
          auth: "key",
          key_path: "~/.ssh/id_ed25519",
          password: "ssh-passphrase-secret",
        },
      },
    ];
    const json = serializeConnectionsJson(sample);
    expect(json).not.toContain("super-secret-password");
    expect(json).not.toContain("ssh-passphrase-secret");

    const preview = parseConnectionsJson(json);
    expect(preview.connections).toHaveLength(1);
    expect(preview.connections[0]).toMatchObject({
      name: "Prod PG",
      driver: "postgres",
      group: "Prod",
      read_only: true,
      password: null,
      ssh: {
        host: "bastion.example.com",
        port: 2222,
        username: "ops",
        auth: "key",
        key_path: "~/.ssh/id_ed25519",
        password: null,
      },
    });

    const withBad = parseConnectionsJson(
      JSON.stringify([
        { name: "Valid", driver: "mongodb", host: "127.0.0.1" },
        { name: "Bad", driver: "oracle", host: "127.0.0.1" },
      ])
    );
    expect(withBad.connections).toHaveLength(1);
    expect(withBad.unsupported_types).toEqual(["oracle"]);
    expect(() => parseConnectionsJson("{bad json")).toThrow();
  });

  it("FilterBuilder supports IN, NOT LIKE, and OR logic", () => {
    const onApply = vi.fn();
    render(
      <FilterBuilder
        columns={[
          { name: "status", data_type: "TEXT", nullable: false, is_primary_key: false },
          { name: "note", data_type: "TEXT", nullable: true, is_primary_key: false },
        ]}
        filters={[]}
        whereRaw=""
        onApply={onApply}
        onClose={vi.fn()}
      />
    );

    const selects = screen.getAllByRole("combobox");
    fireEvent.change(selects[1], { target: { value: "in" } });
    fireEvent.change(screen.getByPlaceholderText("a, b, c"), {
      target: { value: "open, pending" },
    });

    fireEvent.click(screen.getByRole("button", { name: /add condition/i }));
    const selects2 = screen.getAllByRole("combobox");
    fireEvent.change(selects2[2], { target: { value: "note" } });
    fireEvent.change(selects2[3], { target: { value: "not_contains" } });
    const inputs = screen.getAllByRole("textbox");
    fireEvent.change(inputs[1], { target: { value: "spam" } });

    fireEvent.click(screen.getByRole("button", { name: /^or$/i }));
    fireEvent.click(screen.getByRole("button", { name: /apply/i }));

    expect(onApply).toHaveBeenCalledWith(
      [
        { column: "status", op: "in", value: "open, pending" },
        { column: "note", op: "not_contains", value: "spam" },
      ],
      "",
      "or"
    );
  });

  it("buildErSvg adapts palette to light/dark theme and TB/LR direction", () => {
    const tables: TableDescription[] = [
      {
        name: "users",
        columns: [
          {
            name: "id",
            data_type: "INTEGER",
            nullable: false,
            ordinal_position: 1,
            is_primary_key: true,
            is_auto_increment: true,
          },
        ],
        primary_key: ["id"],
        foreign_keys: [],
        indexes: [],
      },
      {
        name: "orders",
        columns: [
          {
            name: "id",
            data_type: "INTEGER",
            nullable: false,
            ordinal_position: 1,
            is_primary_key: true,
            is_auto_increment: true,
          },
          {
            name: "user_id",
            data_type: "INTEGER",
            nullable: false,
            ordinal_position: 2,
            is_primary_key: false,
            is_auto_increment: false,
          },
        ],
        primary_key: ["id"],
        foreign_keys: [
          {
            name: "fk_orders_user",
            columns: ["user_id"],
            referenced_table: "users",
            referenced_columns: ["id"],
          },
        ],
        indexes: [],
      },
    ];

    const darkSvg = buildErSvg(tables, undefined, "dark", "LR");
    const lightSvg = buildErSvg(tables, undefined, "light", "TB");
    expect(darkSvg).toContain('fill="#0f172a"');
    expect(lightSvg).toContain('fill="#f8fafc"');
    expect(lightSvg).toContain('fill="#ffffff"');
  });

  it("DataGrid supports client-side column sorting and keyboard navigation to viewer", () => {
    render(
      <DataGrid
        columns={[
          { name: "id", data_type: "INTEGER" },
          { name: "name", data_type: "TEXT" },
        ]}
        rows={[
          [20, "Bravo"],
          [10, "Alpha"],
        ]}
      />
    );

    const grid = screen.getByText("Bravo").closest("[tabindex='0']")!;
    // Click "name" header to sort ascending: Alpha first, Bravo second.
    fireEvent.click(screen.getByText("name"));
    const alpha = screen.getByText("Alpha");
    const bravo = screen.getByText("Bravo");
    expect(alpha.compareDocumentPosition(bravo) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

    // Select first cell, arrow right to "Alpha", press Enter to open CellViewer.
    fireEvent.click(screen.getByText("10"));
    fireEvent.keyDown(grid, { key: "ArrowRight" });
    fireEvent.keyDown(grid, { key: "Enter" });
    expect(screen.getByRole("button", { name: /copy/i })).toBeInTheDocument();
  });

  it("ExportDialog submits Excel (.xlsx) format and DataDictionaryDialog invokes export_data_dictionary", async () => {
    const calls: Array<{ cmd: string; payload: Record<string, unknown> }> = [];
    mockIPC((cmd, payload) => {
      calls.push({ cmd, payload: payload as Record<string, unknown> });
      if (cmd === "list_columns") {
        return [{ name: "id", data_type: "INTEGER", nullable: false, is_primary_key: true }];
      }
      if (cmd === "export_table") {
        return { rows_written: 10, bytes: 2048, elapsed_ms: 5 };
      }
      if (cmd === "export_data_dictionary") {
        return {
          tables_documented: 4,
          views_documented: 1,
          objects_documented: 0,
          bytes: 4096,
          elapsed_ms: 12,
        };
      }
      return undefined;
    });

    const { unmount } = render(
      <ExportDialog open connectionId="c1" table="orders" onClose={vi.fn()} />
    );
    const exportDialog = screen.getByRole("dialog");
    fireEvent.change(within(exportDialog).getByDisplayValue("CSV"), {
      target: { value: "xlsx" },
    });
    fireEvent.change(
      within(exportDialog).getByPlaceholderText("/path/to/export.csv"),
      { target: { value: "/tmp/orders.xlsx" } }
    );
    fireEvent.click(within(exportDialog).getByRole("button", { name: "Export" }));
    await waitFor(() =>
      expect(calls.some((c) => c.cmd === "export_table")).toBe(true)
    );
    const expCall = calls.find((c) => c.cmd === "export_table")!;
    expect((expCall.payload.options as Record<string, unknown>).format).toBe("xlsx");
    unmount();

    render(
      <DataDictionaryDialog
        open
        connectionId="c1"
        database="public"
        schema="public"
        onClose={vi.fn()}
      />
    );
    const dictDialog = screen.getByRole("dialog");
    fireEvent.change(within(dictDialog).getByDisplayValue("Markdown (.md)"), {
      target: { value: "html" },
    });
    fireEvent.change(within(dictDialog).getByRole("textbox"), {
      target: { value: "/tmp/public-dict.html" },
    });
    fireEvent.click(within(dictDialog).getByRole("button", { name: "Export" }));
    await waitFor(() =>
      expect(calls.some((c) => c.cmd === "export_data_dictionary")).toBe(true)
    );
    const dictCall = calls.find((c) => c.cmd === "export_data_dictionary")!;
    expect(dictCall.payload.format).toBe("html");
    expect(await within(dictDialog).findByText(/4 tables/)).toBeInTheDocument();
  });

  it("MongoDBView runs aggregation pipelines, switches to Table view, and manages indexes", async () => {
    useConnections.setState({
      list: [{ id: "m1", name: "Mongo", driver: "mongodb" }],
      status: { m1: "connected" },
    });
    vi.spyOn(api, "listDatabases").mockResolvedValue(["shop"]);
    vi.spyOn(api, "mongodbListCollections").mockResolvedValue(["orders"]);
    const aggSpy = vi.spyOn(api, "mongodbAggregate").mockResolvedValue({
      documents: ['{"_id":"paid","total":{"$numberInt":"42"}}'],
      has_more: false,
    });
    const listIdxSpy = vi.spyOn(api, "mongodbListIndexes").mockResolvedValue([
      { name: "_id_", keys: '{"_id":1}', unique: false, sparse: false, ttl_seconds: null },
      { name: "idx_status", keys: '{"status":1}', unique: true, sparse: false, ttl_seconds: null },
    ]);
    const dropIdxSpy = vi.spyOn(api, "mongodbDropIndex").mockResolvedValue(undefined);

    render(
      <MongoDBView
        tab={{ id: "mongo:m1", kind: "mongodb", title: "MongoDB", connectionId: "m1" }}
      />
    );
    fireEvent.change(screen.getByLabelText("Database"), { target: { value: "shop" } });
    fireEvent.change(screen.getByLabelText("Collection"), { target: { value: "orders" } });

    // Switch to Aggregate tab and run pipeline
    fireEvent.click(screen.getByRole("tab", { name: "Aggregate" }));
    fireEvent.click(screen.getByRole("button", { name: "Run" }));
    await waitFor(() => expect(aggSpy).toHaveBeenCalledTimes(1));

    // Switch to Table view
    fireEvent.click(screen.getByRole("button", { name: "Table" }));
    expect(await screen.findByText("paid")).toBeInTheDocument();
    expect(screen.getByText("42")).toBeInTheDocument();

    // Switch to Indexes tab and drop custom index
    fireEvent.click(screen.getByRole("tab", { name: "Indexes" }));
    await waitFor(() => expect(listIdxSpy).toHaveBeenCalledTimes(1));
    expect(await screen.findByText("idx_status")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));
    await waitFor(() =>
      expect(dropIdxSpy).toHaveBeenCalledWith("m1", "shop", "orders", "idx_status")
    );
  });
});
