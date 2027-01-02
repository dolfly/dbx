import { DatabaseSync } from "node:sqlite";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const apiMock = vi.hoisted(() => ({ executeQuery: vi.fn(), buildDuplicateTableStructureSql: vi.fn() }));
vi.mock("@/lib/backend/api", () => apiMock);

import { buildDuplicateTableStructurePlan } from "@/lib/database/dbAdminSql";

describe("cloning the structure of a SQLite table", () => {
  let db: DatabaseSync;
  const rows = (sql: string) => db.prepare(sql).all() as Record<string, unknown>[];
  const clone = (sourceName: string, schema?: string, databaseType: "sqlite" | "rqlite" | "turso" | "cloudflare-d1" = "sqlite") => buildDuplicateTableStructurePlan({ connectionId: "c", database: "main", databaseType, schema, sourceName, targetName: "it's a copy" });

  beforeEach(() => {
    db = new DatabaseSync(":memory:");
    apiMock.executeQuery.mockImplementation(async (_connection: string, _database: string, sql: string) => ({ rows: rows(sql).map((row) => Object.values(row)) }));
  });
  afterEach(() => db.close());

  it.each(["sqlite", "rqlite", "turso", "cloudflare-d1"] as const)("keeps keys, defaults, checks and indexes (%s)", async (databaseType) => {
    db.exec(`CREATE TABLE items (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        code TEXT NOT NULL UNIQUE DEFAULT 'a; b' COLLATE NOCASE,
        amount INTEGER DEFAULT 5 CHECK (amount > 0),
        parent INTEGER REFERENCES items (id),
        twice INTEGER GENERATED ALWAYS AS (amount * 2) STORED
      );
      CREATE UNIQUE INDEX items_upper ON items (upper(code)) WHERE amount > 1;
      CREATE INDEX items_amount ON items (amount DESC);
      CREATE TRIGGER items_log AFTER INSERT ON items BEGIN SELECT 1; END;`);
    const plan = await clone("items", undefined, databaseType);
    expect(plan.executeAsScript).toBe(true);
    db.exec(plan.sql);

    expect(rows(`PRAGMA table_xinfo("it's a copy")`)).toEqual(rows("PRAGMA table_xinfo(items)"));
    expect(rows(`PRAGMA foreign_key_list("it's a copy")`)[0]!.table).toBe("it's a copy");
    const shape = (table: string) =>
      rows(`PRAGMA index_list("${table}")`)
        .map(({ unique, origin, partial }) => `${origin}${unique}${partial}`)
        .sort();
    expect(shape("it's a copy")).toEqual(shape("items"));
    expect(rows("SELECT name FROM sqlite_master WHERE type = 'trigger'")).toHaveLength(1);
    expect(() => db.exec(`INSERT INTO "it's a copy" (amount) VALUES (-1)`)).toThrow(/CHECK/);
  });

  it("folds only ASCII in quoted self references and index targets", async () => {
    db.exec(`PRAGMA foreign_keys = ON;
      CREATE TABLE "äitems" (id INTEGER PRIMARY KEY);
      CREATE TABLE "Äitems" (id INTEGER PRIMARY KEY, parent REFERENCES "ÄItems"(id), other REFERENCES "äitems"(id));
      CREATE INDEX parents ON "ÄITEMS"(parent);`);
    const plan = await clone("Äitems");
    db.exec(plan.sql);

    expect(rows(`PRAGMA foreign_key_list("it's a copy")`)).toEqual(expect.arrayContaining([expect.objectContaining({ from: "parent", table: "it's a copy" }), expect.objectContaining({ from: "other", table: "äitems" })]));
    expect(rows(`PRAGMA index_list("it's a copy")`)).toHaveLength(1);

    // Disjoint keys make both missing enforcement and references back to the source visible.
    db.exec(`INSERT INTO "Äitems" (id) VALUES (1);
      INSERT INTO "äitems" (id) VALUES (2);
      INSERT INTO "it's a copy" (id) VALUES (3);
      INSERT INTO "it's a copy" (id, parent, other) VALUES (4, 3, 2);`);
    expect(() => db.exec(`INSERT INTO "it's a copy" (id, parent) VALUES (5, 1)`)).toThrow(/FOREIGN KEY/);
    expect(() => db.exec(`INSERT INTO "it's a copy" (id, other) VALUES (6, 3)`)).toThrow(/FOREIGN KEY/);
  });

  it("clones within an attached database and runs one statement when there is no index", async () => {
    db.exec(`ATTACH ':memory:' AS side; CREATE TABLE main.t (other); CREATE TABLE side.t (k TEXT PRIMARY KEY) WITHOUT ROWID, STRICT`);
    const plan = await clone("t", "side");
    expect(plan).toEqual({ sql: `CREATE TABLE "side"."it's a copy" (k TEXT PRIMARY KEY) WITHOUT ROWID, STRICT;`, sourceColumns: undefined, executeAsScript: false });
    db.exec(plan.sql);
    expect(rows("SELECT count(*) AS n FROM side.sqlite_master WHERE type = 'table'")).toEqual([{ n: 2 }]);
  });

  it("says so instead of cloning a virtual table as an ordinary one", async () => {
    db.exec("CREATE VIRTUAL TABLE words USING fts5(text)");
    await expect(clone("words")).rejects.toThrow("cannot clone the structure of words");
  });
});
