import { StrictMode } from "react";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { MongoDBView } from "./MongoDBView";
import { useConnections } from "@/store/connections";
import { useI18n } from "@/store/i18n";

const mocks = vi.hoisted(() => ({
  listDatabases: vi.fn(), mongodbListCollections: vi.fn(), mongodbFind: vi.fn(),
  mongodbInsert: vi.fn(), mongodbReplace: vi.fn(), mongodbDelete: vi.fn(),
}));
vi.mock("@/lib/api", () => ({ api: mocks }));

const profile = { id: "test", name: "Local", driver: "mongodb" as const };
const tab = { id: "mongo", kind: "mongodb" as const, title: "MongoDB", connectionId: profile.id };
const original = '{"_id":{"$oid":"64e91a86fd728109e431b4b8"},"count":{"$numberLong":"9007199254740993"}}';

beforeEach(() => {
  vi.resetAllMocks();
  useI18n.setState({ lang: "en" });
  useConnections.setState({ list: [profile], status: { test: "connected" } });
  mocks.listDatabases.mockResolvedValue(["app"]);
  mocks.mongodbListCollections.mockResolvedValue(["items"]);
  mocks.mongodbFind.mockResolvedValue({ documents: [original], has_more: false });
});

function browse() {
  render(<StrictMode><MongoDBView tab={tab} /></StrictMode>);
  fireEvent.change(screen.getByLabelText("Database"), { target: { value: "app" } });
  fireEvent.change(screen.getByLabelText("Collection"), { target: { value: "items" } });
}
const click = (name: string) => fireEvent.click(screen.getByRole("button", { name }));

describe("MongoDB document browser", () => {
  it("uses returned page lengths and the applied filter when navigating", async () => {
    mocks.mongodbFind.mockResolvedValueOnce({ documents: [original], has_more: true });
    browse();
    click("Find");
    await screen.findByText(original);
    fireEvent.change(screen.getByLabelText("Extended JSON filter"), { target: { value: '{"other":1}' } });
    click("Next page");
    await waitFor(() => expect(mocks.mongodbFind).toHaveBeenLastCalledWith("test", "app", "items", "{}", 1, 50));
    click("Previous page");
    await waitFor(() => expect(mocks.mongodbFind).toHaveBeenLastCalledWith("test", "app", "items", "{}", 0, 50));
  });

  it("inserts the first document into a typed namespace and refreshes the result", async () => {
    browse();
    click("New document");
    fireEvent.change(screen.getByLabelText("Document JSON"), { target: { value: original } });
    click("Save");
    await screen.findByText(original);
    expect(mocks.mongodbInsert).toHaveBeenCalledWith("test", "app", "items", original);
  });

  it("retains the original document for edits and requires confirmation to delete", async () => {
    browse();
    click("Find");
    await screen.findByText(original);
    click("Edit");
    mocks.mongodbReplace.mockRejectedValueOnce(new Error("Document changed"));
    click("Save");
    expect(await screen.findByRole("alert")).toHaveTextContent("Document changed");
    expect(mocks.mongodbReplace).toHaveBeenCalledWith("test", "app", "items", original, original);
    click("Cancel");
    click("Delete");
    expect(mocks.mongodbDelete).not.toHaveBeenCalled();
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(mocks.mongodbDelete).toHaveBeenCalledWith("test", "app", "items", original));
  });

  it("keeps a read-only connection browseable without offering mutations", async () => {
    useConnections.setState({ list: [{ ...profile, read_only: true }] });
    browse();
    click("Find");
    await screen.findByText(original);
    for (const name of ["New document", "Edit", "Delete"]) {
      expect(screen.queryByRole("button", { name })).not.toBeInTheDocument();
    }
  });
});
