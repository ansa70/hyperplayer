import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import {
  AlbumPage,
  CreatedInvite,
  InviteList,
  SearchResults,
  Session,
  SyncPage,
  TrackPage,
  User,
} from "@hyperplayer/schemas";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { buildApp } from "../src/app.ts";
import { authed, setupAdmin, testConfig, wav } from "./helpers.ts";

let dir: string;
let ctx: Awaited<ReturnType<typeof buildApp>>;
let admin: ReturnType<typeof authed>;

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), "hyperplayer-invites-"));
  const lib = join(dir, "music");
  mkdirSync(join(lib, "Band"), { recursive: true });
  writeFileSync(join(lib, "Band", "1.wav"), wav({ INAM: "Song", IART: "Band", IPRD: "Album", ITRK: "1" }));
  ctx = await buildApp(
    {
      ...testConfig(lib, join(dir, "data")),
      uploads: { dir: join(dir, "uploads"), maxFileBytes: 1_000_000, quotaBytes: null },
    },
    { logger: false },
  );
  await ctx.startScan();
  admin = authed(ctx.app, await setupAdmin(ctx.app));
});

afterAll(async () => {
  await ctx.app.close();
  rmSync(dir, { recursive: true, force: true });
});

const invite = async (payload: object = {}) =>
  CreatedInvite.parse((await admin({ method: "POST", url: "/api/invites", payload })).json());

const signUp = (code: string, username: string, extra: object = {}) =>
  ctx.app.inject({
    method: "POST",
    url: "/api/auth/signup",
    payload: { code, username, password: "a long password", deviceName: "tests", ...extra },
  });

const titles = async (as: ReturnType<typeof authed>) =>
  TrackPage.parse((await as("/api/tracks?limit=500")).json()).items.map((t) => t.title);

const upload = (as: ReturnType<typeof authed>, name: string, body: Buffer) =>
  as({
    method: "PUT",
    url: `/api/uploads/${encodeURIComponent(name)}`,
    headers: { "content-type": "audio/wav" },
    payload: body,
  });

let carol: ReturnType<typeof authed>;
let carolId: string;

test("only admins make invites", async () => {
  const created = await invite({ note: "for Carol", expiresInDays: 3 });
  expect(created.invite).toMatchObject({ note: "for Carol", usedAt: null, usedBy: null });
  const days = (Date.parse(created.invite.expiresAt) - Date.parse(created.invite.createdAt)) / 86_400_000;
  expect(days).toBeCloseTo(3);
  const anonymous = await ctx.app.inject({ method: "POST", url: "/api/invites", payload: {} });
  expect(anonymous.statusCode).toBe(401);
});

test("an invite makes one account, which sees only its own uploads", async () => {
  const { code, invite: made } = await invite({ note: "Carol" });
  const status = await ctx.app.inject(`/api/auth/invites/${code}`);
  expect(status.statusCode).toBe(200);
  expect(status.json()).toEqual({ expiresAt: made.expiresAt });

  const res = await signUp(code, "carol", { fullName: "Carol C", cookie: true });
  expect(res.statusCode).toBe(200);
  expect(res.headers["set-cookie"]).toMatch(/^hp_session=/);
  const session = Session.parse(res.json());
  expect(session.user).toMatchObject({
    username: "carol",
    fullName: "Carol C",
    admin: false,
    libraryAccess: false,
  });
  carol = authed(ctx.app, session.token);
  carolId = session.user.id;

  // Used up.
  expect((await ctx.app.inject(`/api/auth/invites/${code}`)).statusCode).toBe(404);
  expect((await signUp(code, "carol2")).statusCode).toBe(404);
  const list = InviteList.parse((await admin("/api/invites")).json());
  expect(list.find((i) => i.id === made.id)).toMatchObject({ usedBy: { id: carolId, username: "carol" } });

  // Nothing of the shared library...
  expect(await titles(carol)).toEqual([]);
  expect(AlbumPage.parse((await carol("/api/albums")).json()).total).toBe(0);
  expect(SearchResults.parse((await carol("/api/search?q=song")).json()).tracks).toHaveLength(0);
  expect(SyncPage.parse((await carol("/api/sync")).json()).tracks).toHaveLength(0);
  const shared = TrackPage.parse((await admin("/api/tracks")).json()).items[0]!;
  expect((await carol(`/api/stream/${shared.id}`)).statusCode).toBe(404);

  // ...but their own uploads, even one that's a copy of a shared track.
  expect((await upload(carol, "mine.wav", wav({ INAM: "Mine", IART: "Carol" }))).statusCode).toBe(200);
  const copy = await upload(carol, "copy.wav", wav({ INAM: "Song", IART: "Band", IPRD: "Album", ITRK: "1" }));
  expect(copy.statusCode).toBe(200);
  expect((await titles(carol)).sort()).toEqual(["Mine", "Song"]);
  const copyId = (copy.json() as { id: string }).id;
  expect(copyId).not.toBe(shared.id);
  expect((await carol(`/api/stream/${copyId}`)).statusCode).toBe(200);
  // Everyone else still has the shared one only.
  expect(await titles(admin)).toEqual(["Song"]);
});

test("an admin grants the shared library", async () => {
  const res = await admin({
    method: "PATCH",
    url: `/api/users/${carolId}`,
    payload: { libraryAccess: true },
  });
  expect(User.parse(res.json()).libraryAccess).toBe(true);
  // Their copy is now shown as the shared track.
  expect((await titles(carol)).sort()).toEqual(["Mine", "Song"]);
  const shared = TrackPage.parse((await admin("/api/tracks")).json()).items[0]!;
  expect((await carol(`/api/stream/${shared.id}`)).statusCode).not.toBe(404);

  const back = await admin({
    method: "PATCH",
    url: `/api/users/${carolId}`,
    payload: { libraryAccess: false },
  });
  expect(User.parse(back.json()).libraryAccess).toBe(false);
  expect((await titles(carol)).sort()).toEqual(["Mine", "Song"]);
  expect((await carol(`/api/stream/${shared.id}`)).statusCode).toBe(404);
});

test("accounts made by an admin see the library by default", async () => {
  const res = await admin({
    method: "POST",
    url: "/api/users",
    payload: { username: "dave", password: "a long password" },
  });
  expect(User.parse(res.json()).libraryAccess).toBe(true);
});

test("expired, withdrawn and wrong codes don't work, and guessing is limited", async () => {
  const withdrawn = await invite();
  expect((await admin({ method: "DELETE", url: `/api/invites/${withdrawn.invite.id}` })).statusCode).toBe(
    200,
  );
  expect((await signUp(withdrawn.code, "erin")).statusCode).toBe(404);

  const expired = await invite();
  const db = new DatabaseSync(join(dir, "data", "library.db"));
  db.prepare("UPDATE invites SET expires_at = ? WHERE id = ?").run(
    "2000-01-01T00:00:00.000Z",
    expired.invite.id,
  );
  db.close();
  expect((await signUp(expired.code, "erin")).statusCode).toBe(404);

  const taken = await invite();
  const res = await signUp(taken.code, "Carol");
  expect(res.statusCode).toBe(409);
  // A failed sign-up leaves the invite usable.
  expect((await ctx.app.inject(`/api/auth/invites/${taken.code}`)).statusCode).toBe(200);

  for (let i = 0; i < 3; i++) {
    await ctx.app.inject(`/api/auth/invites/${"x".repeat(20 + i)}`);
  }
  expect((await ctx.app.inject(`/api/auth/invites/${taken.code}`)).statusCode).toBe(429);
  // Signing in isn't locked out by it.
  const login = await ctx.app.inject({
    method: "POST",
    url: "/api/auth/login",
    payload: { username: "carol", password: "a long password", deviceName: "tests" },
  });
  expect(login.statusCode).toBe(200);
});
