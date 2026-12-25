import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RedisStreamTools } from "./RedisStreamTools";
import { CommandPalette } from "./CommandPalette";
import { DesignerView } from "./DesignerView";
import { SyncView } from "./SyncView";
import { MongoDBView } from "./MongoDBView";
import { ThemeProvider } from "@/components/theme/ThemeProvider";
import { useConnections } from "@/store/connections";
import { useI18n } from "@/store/i18n";
import { useLayout } from "@/store/layout";
import { useWorkspace } from "@/store/workspace";
import type { ConnectionConfig } from "@/types";

describe("Phase 2 frontend bug-fix regressions", () => {
  beforeEach(() => {
    clearMocks();
    useI18n.setState({ lang: "en" });
    Object.defineProperty(Element.prototype, "scrollIntoView", {
      configurable: true,
      value: vi.fn(),
    });
  });

  afterEach(() => clearMocks());

  it("RedisStreamTools fetches consumer groups once on open (no infinite IPC loop)", async () => {
    let calls = 0;
    mockIPC((command) => {
      if (command === "redis_xinfo_groups") {
        calls += 1;
        return [{ name: "g1", consumers: 1, pending: 0, last_delivered_id: "0-0" }];
      }
      return undefined;
    });

    render(
      <RedisStreamTools
        connectionId="r1"
        redisKey="events"
        onChanged={async () => {}}
      />
    );
    fireEvent.click(screen.getByRole("button", { name: "Consumer groups" }));
    expect(await screen.findByText("g1")).toBeInTheDocument();
    await new Promise((r) => setTimeout(r, 60));
    expect(calls).toBe(1);
  });

  it("CommandPalette ArrowDown follows visual grouped order across groups", async () => {
    const pg: ConnectionConfig = {
      id: "c1",
      name: "Alpha PG",
      driver: "postgres",
      host: "localhost",
      username: "u",
    };
    useConnections.setState({
      list: [pg],
      status: { c1: "connected" },
      branches: {
        c1: {
          databases: ["public"],
          tables: { public: [{ name: "alpha_items", kind: "table" }] },
        },
      },
    });
    useLayout.setState({ paletteOpen: true });

    render(
      <ThemeProvider>
        <CommandPalette />
      </ThemeProvider>
    );
    const input = screen.getByPlaceholderText(/Search connections/i);
    // Filter matches Connection ("Connect to Alpha PG"), Query ("New query on Alpha PG"),
    // and Table ("alpha_items") — visually ordered Connections -> Queries -> Tables.
    fireEvent.change(input, { target: { value: "alpha" } });

    const buttons = document.querySelectorAll<HTMLButtonElement>("[data-palette-idx]");
    expect(buttons.length).toBeGreaterThanOrEqual(3);
    expect(buttons[0].getAttribute("data-palette-idx")).toBe("0");
    expect(buttons[1].getAttribute("data-palette-idx")).toBe("1");
    expect(buttons[2].getAttribute("data-palette-idx")).toBe("2");

    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(buttons[1].className).toContain("bg-accent");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(buttons[2].className).toContain("bg-accent");
  });

  it("DesignerView surfaces generateAlterDdl errors and respects read_only + sqlite warning", async () => {
    const sqliteRo: ConnectionConfig = {
      id: "ro",
      name: "RO SQLite",
      driver: "sqlite",
      file_path: "/tmp/a.db",
      read_only: true,
    };
    const sqliteRw: ConnectionConfig = {
      id: "rw",
      name: "RW SQLite",
      driver: "sqlite",
      file_path: "/tmp/b.db",
      read_only: false,
    };
    useConnections.setState({ list: [sqliteRo, sqliteRw], status: { ro: "connected", rw: "connected" } });
    mockIPC((command) => {
      if (command === "describe_table") {
        return {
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
        };
      }
      if (command === "show_ddl") return 'CREATE TABLE "users" (id INTEGER PRIMARY KEY)';
      if (command === "generate_alter_ddl") return Promise.reject(new Error("column dropped concurrently"));
      return undefined;
    });

    const view = render(
      <DesignerView tab={{ id: "d1", kind: "designer", title: "users", connectionId: "ro", table: "users" }} />
    );
    await screen.findByText("users");
    expect(screen.getByRole("button", { name: "Edit" })).toBeDisabled();
    view.unmount();

    render(
      <DesignerView tab={{ id: "d2", kind: "designer", title: "users", connectionId: "rw", table: "users" }} />
    );
    await screen.findByText("users");
    fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    // SQLite warning should appear because connection.driver === "sqlite"
    expect(screen.getByText(/SQLite/i)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Generate ALTER/i }));
    expect(await screen.findByRole("alert")).toHaveTextContent("column dropped concurrently");
  });

  it("SyncView keeps structure apply confirmation and unlocks data sync after creating target table", async () => {
    const src: ConnectionConfig = { id: "s", name: "Src", driver: "sqlite", file_path: "/tmp/s.db" };
    const dst: ConnectionConfig = { id: "d", name: "Dst", driver: "sqlite", file_path: "/tmp/d.db" };
    useConnections.setState({ list: [src, dst], status: { s: "connected", d: "connected" } });

    let created = false;
    mockIPC((command) => {
      if (command === "list_tables") {
        return created
          ? [{ name: "users", kind: "table" }, { name: "users_copy", kind: "table" }]
          : [{ name: "users", kind: "table" }];
      }
      if (command === "preview_sync") {
        return {
          token: created ? "t2" : "t1",
          source_driver: "sqlite",
          target_driver: "sqlite",
          structure: {
            source_table: "users",
            target_table: "users_copy",
            target_exists: created,
            changes: created ? [] : [{ name: "id", source_type: "INTEGER", target_type: "INTEGER", kind: "create_column", supported: true }],
            statements: created ? [] : ['CREATE TABLE "users_copy" ("id" INTEGER PRIMARY KEY)'],
            supported: true,
            ddl_transactional: true,
          },
          data_supported: true,
          data_reason: null,
          counts: { inserts: 1, updates: 0, deletes: 0, unchanged: 0, sample_conflict_keys: [] },
          rows_examined: 1,
          bytes_examined: 32,
        };
      }
      if (command === "apply_structure_sync") {
        created = true;
        return { inserted: 0, updated: 0, deleted: 0, structure_statements: 1, structure_applied_before_data: false, transactional: true };
      }
      return undefined;
    });

    render(<SyncView />);
    await waitFor(() => expect(screen.getAllByRole("option", { name: "users" }).length).toBeGreaterThan(0));
    fireEvent.change(screen.getByLabelText("Source table"), { target: { value: "users" } });
    fireEvent.change(screen.getByLabelText("Target table"), { target: { value: "\u0000custom" } });
    fireEvent.change(screen.getByLabelText("New target table name"), { target: { value: "users_copy" } });
    fireEvent.click(screen.getByRole("button", { name: "Preview differences" }));

    await screen.findByRole("button", { name: "Apply structure changes" });
    fireEvent.click(screen.getByRole("button", { name: "Apply structure changes" }));

    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Confirm and apply data sync" })).toBeEnabled()
    );
    expect(screen.getByRole("status")).toHaveTextContent(/1/);
  });

  it("MongoDBView does not query when a restored tab has undefined connection status", () => {
    const mongo: ConnectionConfig = { id: "m1", name: "Mongo", driver: "mongodb", host: "localhost" };
    useConnections.setState({ list: [mongo], status: {} });
    const listDb = vi.fn();
    mockIPC((command) => {
      if (command === "list_databases") listDb();
      return undefined;
    });

    render(<MongoDBView tab={{ id: "m", kind: "mongodb", title: "Mongo", connectionId: "m1" }} />);
    expect(screen.getByRole("button", { name: "Connect" })).toBeInTheDocument();
    expect(listDb).not.toHaveBeenCalled();
    act(() => useWorkspace.setState({ tabs: [], activeTabId: null }));
  });
});
