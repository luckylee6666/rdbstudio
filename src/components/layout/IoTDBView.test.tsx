import { StrictMode } from "react";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { IoTDBView } from "./IoTDBView";
import { useI18n } from "@/store/i18n";

const mocks = vi.hoisted(() => ({ iotdbQuery: vi.fn() }));
vi.mock("@/lib/api", () => ({ api: mocks }));
const tab = { id: "iotdb:test", kind: "iotdb" as const, title: "IoTDB", connectionId: "iot" };

describe("IoTDBView", () => {
  beforeEach(() => { vi.resetAllMocks(); useI18n.setState({ lang: "en" }); });

  it("runs the selected read-only browse query and marks truncated results", async () => {
    mocks.iotdbQuery.mockResolvedValue({ columns: [{ name: "Database", data_type: "TEXT" }], rows: [["root.sg"]], rows_affected: null, elapsed_ms: 3, truncated: true });
    render(<StrictMode><IoTDBView tab={tab} /></StrictMode>);
    fireEvent.click(screen.getByRole("button", { name: "Databases" }));
    await waitFor(() => expect(mocks.iotdbQuery).toHaveBeenCalledWith("iot", "SHOW DATABASES"));
    expect(await screen.findByText("Database")).toBeInTheDocument();
    expect(screen.getByText("Results were truncated by the server limit.")).toBeInTheDocument();
  });

  it("shows a safe error state without retaining old rows", async () => {
    mocks.iotdbQuery.mockRejectedValue(new Error("not connected"));
    render(<StrictMode><IoTDBView tab={tab} /></StrictMode>);
    fireEvent.click(screen.getByRole("button", { name: "Run query" }));
    expect(await screen.findByText("Query failed")).toBeInTheDocument();
    expect(screen.getByText("Error: not connected")).toBeInTheDocument();
  });
});
