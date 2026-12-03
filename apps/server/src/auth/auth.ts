import { createHash, randomBytes } from "node:crypto";
import {
  Preferences as PreferencesSchema,
  type CreatedInvite,
  type Device,
  type Invite,
  type Preferences,
  type Session,
  type User,
} from "@hyperplayer/schemas";
import type { Db } from "../db.ts";
import { tracksChanged } from "../library/dedupe.ts";
import { HttpError, notFound } from "../http/contract.ts";
import { DUMMY_HASH, hashPassword, verifyPassword } from "./passwords.ts";

type Row = Record<string, unknown>;

/** Who is calling: resolved from the bearer token or session cookie. */
export interface AuthContext {
  user: User;
  deviceId: string;
}

const now = () => new Date().toISOString();
const sha256 = (s: string) => createHash("sha256").update(s).digest("hex");
const newId = () => randomBytes(8).toString("hex");

/** Opaque bearer token: 256 random bits, prefixed so it's recognisable in logs and secret scanners. */
const newToken = () => `hp_${randomBytes(32).toString("base64url")}`;

/** An invite's code: 192 random bits, URL-safe. */
const newInviteCode = () => randomBytes(24).toString("base64url");

/** Failed sign-ins tolerated per key (IP or username) before backing off. */
const MAX_FAILURES = 5;
const FAILURE_WINDOW_MS = 15 * 60_000;

class FailureLimiter {
  readonly #failures = new Map<string, { count: number; first: number }>();

  /** Throws 429 while `key` is locked out. */
  check(key: string) {
    const f = this.#failures.get(key);
    if (!f) return;
    if (Date.now() - f.first > FAILURE_WINDOW_MS) {
      this.#failures.delete(key);
      return;
    }
    if (f.count >= MAX_FAILURES) {
      const retry = Math.ceil((f.first + FAILURE_WINDOW_MS - Date.now()) / 1000);
      throw new HttpError(429, "too_many_attempts", `Too many failed sign-ins; try again in ${retry} s`);
    }
  }

  fail(key: string) {
    const f = this.#failures.get(key);
    if (f && Date.now() - f.first <= FAILURE_WINDOW_MS) f.count++;
    else this.#failures.set(key, { count: 1, first: Date.now() });
  }

  clear(key: string) {
    this.#failures.delete(key);
  }
}

/** Updating last-seen on every request would write constantly; once a minute is plenty. */
const LAST_SEEN_RESOLUTION_MS = 60_000;

export const DEFAULT_ADMIN = "admin";
export const DEFAULT_PASSWORD = "hyperplayer";

export class Auth {
  readonly #db: Db;
  readonly #limiter = new FailureLimiter();
  readonly #defaultPassword: string;

  constructor(db: Db, defaultPassword = DEFAULT_PASSWORD) {
    this.#db = db;
    this.#defaultPassword = defaultPassword;
  }

  /**
   * First start: creates `admin` with the default password, flagged so its sessions can do
   * nothing but set a real one. Also hands playlists without an owner (made before
   * accounts existed) to the first admin. Returns whether the admin was just created.
   */
  async ensureDefaultAdmin(): Promise<boolean> {
    let created = false;
    if (!this.#db.prepare("SELECT 1 FROM users LIMIT 1").get()) {
      const user = await this.createUser(DEFAULT_ADMIN, this.#defaultPassword, true);
      this.#db.prepare("UPDATE users SET must_change_password = 1 WHERE id = ?").run(user.id);
      created = true;
    }
    this.#db
      .prepare(
        `UPDATE playlists SET owner_id = (SELECT id FROM users WHERE admin = 1 ORDER BY created_at LIMIT 1)
         WHERE owner_id IS NULL`,
      )
      .run();
    return created;
  }

  /**
   * Embedded mode (a player's private library): signs the player in as the local account,
   * made on first start as an admin (it manages the music folders) without a usable
   * password. Every start issues a new token for the same device, so its queue carries on.
   */
  async signInLocal(username: string, deviceName: string, deviceId?: string): Promise<Session> {
    let row = this.#db.prepare("SELECT * FROM users WHERE admin = 1 ORDER BY created_at LIMIT 1").get() as
      | Row
      | undefined;
    if (!row) {
      // Nobody signs in with a password here: a random one nobody knows.
      const user = await this.createUser(username, randomBytes(32).toString("base64url"), true);
      row = this.#db.prepare("SELECT * FROM users WHERE id = ?").get(user.id) as Row;
    }
    return this.#issue(this.#user(row), deviceName, deviceId);
  }

  /** The default admin hasn't been claimed yet (its password is still the default). */
  get defaultAdminActive(): boolean {
    return Boolean(
      this.#db
        .prepare("SELECT 1 FROM users WHERE username = ? AND must_change_password = 1")
        .get(DEFAULT_ADMIN),
    );
  }

  async login(
    input: { username: string; password: string; deviceName: string; deviceId?: string },
    ip: string,
  ): Promise<Session> {
    const userKey = `user:${input.username.toLowerCase()}`;
    const ipKey = `ip:${ip}`;
    this.#limiter.check(ipKey);
    this.#limiter.check(userKey);
    const row = this.#db
      .prepare("SELECT * FROM users WHERE username = ? COLLATE NOCASE")
      .get(input.username) as Row | undefined;
    // Always run a full hash so unknown usernames take as long as wrong passwords.
    const ok = await verifyPassword(input.password, row ? String(row.password_hash) : DUMMY_HASH);
    if (!row || !ok) {
      this.#limiter.fail(ipKey);
      this.#limiter.fail(userKey);
      throw new HttpError(401, "bad_credentials", "Wrong username or password");
    }
    this.#limiter.clear(userKey);
    return this.#issue(this.#user(row), input.deviceName, input.deviceId);
  }

  /** Resolves a token to its user and device, or null when unknown or revoked. */
  authenticate(token: string): AuthContext | null {
    const row = this.#db
      .prepare(
        `SELECT d.id AS device_id, d.last_seen_at, u.* FROM devices d JOIN users u ON u.id = d.user_id
         WHERE d.token_hash = ?`,
      )
      .get(sha256(token)) as Row | undefined;
    if (!row) return null;
    if (Date.now() - Date.parse(String(row.last_seen_at)) > LAST_SEEN_RESOLUTION_MS) {
      this.#db
        .prepare("UPDATE devices SET last_seen_at = ? WHERE id = ?")
        .run(now(), row.device_id as string);
    }
    return { user: this.#user(row), deviceId: String(row.device_id) };
  }

  device(auth: AuthContext): Device {
    return this.devices(auth).find((d) => d.current)!;
  }

  devices(auth: AuthContext): Device[] {
    return (
      this.#db
        .prepare("SELECT * FROM devices WHERE user_id = ? ORDER BY last_seen_at DESC")
        .all(auth.user.id) as Row[]
    ).map((d) => ({
      id: String(d.id),
      name: String(d.name),
      createdAt: String(d.created_at),
      lastSeenAt: String(d.last_seen_at),
      current: d.id === auth.deviceId,
    }));
  }

  /** Signs a device out. Its queue is kept, so signing back in with the same id resumes it. */
  revoke(auth: AuthContext, deviceId: string) {
    const r = this.#db
      .prepare("DELETE FROM devices WHERE id = ? AND user_id = ?")
      .run(deviceId, auth.user.id);
    if (!r.changes) throw notFound("Device");
  }

  async changePassword(auth: AuthContext, current: string, next: string) {
    const row = this.#db.prepare("SELECT password_hash FROM users WHERE id = ?").get(auth.user.id) as Row;
    if (!(await verifyPassword(current, String(row.password_hash)))) {
      throw new HttpError(403, "bad_credentials", "Current password is wrong");
    }
    if (next === current || next === this.#defaultPassword) {
      throw new HttpError(400, "weak_password", "Choose a password different from the current one");
    }
    this.#db
      .prepare("UPDATE users SET password_hash = ?, must_change_password = 0 WHERE id = ?")
      .run(await hashPassword(next), auth.user.id);
    // Anyone who learned the old password may have signed in: keep only this device.
    this.#db.prepare("DELETE FROM devices WHERE user_id = ? AND id <> ?").run(auth.user.id, auth.deviceId);
  }

  users(): User[] {
    return (this.#db.prepare("SELECT * FROM users ORDER BY created_at").all() as Row[]).map((r) =>
      this.#user(r),
    );
  }

  async createUser(
    username: string,
    password: string,
    admin: boolean,
    fullName?: string,
    libraryAccess = true,
  ): Promise<User> {
    this.#ensureFree(username);
    const id = this.#insertUser(username, await hashPassword(password), admin, fullName, libraryAccess);
    return this.#userById(id);
  }

  #ensureFree(username: string) {
    if (this.#db.prepare("SELECT 1 FROM users WHERE username = ? COLLATE NOCASE").get(username)) {
      throw new HttpError(409, "username_taken", `“${username}” is already taken`);
    }
  }

  #insertUser(
    username: string,
    hash: string,
    admin: boolean,
    fullName: string | undefined,
    libraryAccess: boolean,
  ): string {
    const id = newId();
    this.#db
      .prepare(
        `INSERT INTO users (id, username, full_name, password_hash, admin, library_access, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)`,
      )
      .run(id, username, fullName?.trim() || null, hash, admin ? 1 : 0, libraryAccess ? 1 : 0, now());
    return id;
  }

  // ---------------------------------------------------------------- invites

  invites(): Invite[] {
    return (
      this.#db
        .prepare(
          `SELECT i.*, u.username AS used_by_name FROM invites i LEFT JOIN users u ON u.id = i.used_by
           ORDER BY i.used_at IS NOT NULL OR i.expires_at <= ?, i.created_at DESC`,
        )
        .all(now()) as Row[]
    ).map((r) => this.#invite(r));
  }

  createInvite(actor: AuthContext, input: { note?: string; expiresInDays: number }): CreatedInvite {
    const id = newId();
    const code = newInviteCode();
    const created = new Date();
    const expires = new Date(created.getTime() + input.expiresInDays * 86_400_000);
    this.#db
      .prepare(
        "INSERT INTO invites (id, code_hash, note, created_by, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?)",
      )
      .run(
        id,
        sha256(code),
        input.note?.trim() || null,
        actor.user.id,
        created.toISOString(),
        expires.toISOString(),
      );
    return {
      invite: this.#invite(this.#db.prepare("SELECT * FROM invites WHERE id = ?").get(id) as Row),
      code,
    };
  }

  deleteInvite(id: string) {
    if (!this.#db.prepare("DELETE FROM invites WHERE id = ?").run(id).changes) throw notFound("Invite");
  }

  /** An invite that can still be used; 404 otherwise. Wrong codes count as failed sign-ins. */
  inviteStatus(code: string, ip: string): { expiresAt: string } {
    const row = this.#usableInvite(code, ip);
    return { expiresAt: String(row.expires_at) };
  }

  /**
   * Creates an account from an invite, which is used up, and signs the device in. The
   * account sees only its own uploads until an admin grants it the shared library.
   */
  async signUp(
    input: {
      code: string;
      username: string;
      password: string;
      fullName?: string;
      deviceName: string;
      deviceId?: string;
    },
    ip: string,
  ): Promise<Session> {
    this.#usableInvite(input.code, ip);
    this.#ensureFree(input.username);
    const hash = await hashPassword(input.password);
    // Checked again now that hashing gave others time: the invite is claimed and the
    // account made together, or neither.
    const db = this.#db;
    let id: string;
    db.exec("BEGIN IMMEDIATE");
    try {
      const at = now();
      const claimed = db
        .prepare("UPDATE invites SET used_at = ? WHERE code_hash = ? AND used_at IS NULL AND expires_at > ?")
        .run(at, sha256(input.code), at);
      if (!claimed.changes)
        throw new HttpError(404, "invite_invalid", "This invite has been used or has expired");
      this.#ensureFree(input.username);
      id = this.#insertUser(input.username, hash, false, input.fullName, false);
      db.prepare("UPDATE invites SET used_by = ? WHERE code_hash = ?").run(id, sha256(input.code));
      db.exec("COMMIT");
    } catch (err) {
      db.exec("ROLLBACK");
      throw err;
    }
    return this.#issue(this.#userById(id), input.deviceName, input.deviceId);
  }

  #usableInvite(code: string, ip: string): Row {
    // Its own count, so guessing at codes doesn't lock the address out of signing in.
    const ipKey = `invite-ip:${ip}`;
    this.#limiter.check(ipKey);
    const row = this.#db
      .prepare("SELECT * FROM invites WHERE code_hash = ? AND used_at IS NULL AND expires_at > ?")
      .get(sha256(code), now()) as Row | undefined;
    if (!row) {
      this.#limiter.fail(ipKey);
      throw new HttpError(404, "invite_invalid", "This invite has been used or has expired");
    }
    return row;
  }

  #invite(r: Row): Invite {
    return {
      id: String(r.id),
      note: (r.note as string | null) ?? null,
      createdAt: String(r.created_at),
      expiresAt: String(r.expires_at),
      usedAt: (r.used_at as string | null) ?? null,
      usedBy: r.used_by
        ? { id: r.used_by as string, username: (r.used_by_name as string | null) ?? "" }
        : null,
    };
  }

  #userById(id: string): User {
    const r = this.#db.prepare("SELECT * FROM users WHERE id = ?").get(id) as Row | undefined;
    if (!r) throw notFound("User");
    return this.#user(r);
  }

  #otherAdmins(id: string): number {
    return Number(
      (this.#db.prepare("SELECT COUNT(*) AS n FROM users WHERE admin = 1 AND id <> ?").get(id) as Row).n,
    );
  }

  updateMe(userId: string, changes: { fullName?: string | null }): User {
    if (changes.fullName !== undefined) {
      this.#db
        .prepare("UPDATE users SET full_name = ? WHERE id = ?")
        .run(changes.fullName?.trim() || null, userId);
    }
    return this.#userById(userId);
  }

  /** An admin changing another account (or their own name and rights). */
  async updateUser(
    actor: AuthContext,
    id: string,
    changes: { fullName?: string | null; admin?: boolean; libraryAccess?: boolean; password?: string },
  ): Promise<User> {
    const user = this.#userById(id);
    if (changes.admin === false && user.admin && this.#otherAdmins(id) === 0) {
      throw new HttpError(409, "last_admin", "The server needs at least one admin");
    }
    if (changes.password !== undefined && id === actor.user.id) {
      throw new HttpError(400, "own_password", "Change your own password from your account instead");
    }
    const db = this.#db;
    const hash = changes.password === undefined ? null : await hashPassword(changes.password);
    db.exec("BEGIN");
    try {
      if (changes.fullName !== undefined) {
        db.prepare("UPDATE users SET full_name = ? WHERE id = ?").run(changes.fullName?.trim() || null, id);
      }
      if (changes.admin !== undefined)
        db.prepare("UPDATE users SET admin = ? WHERE id = ?").run(changes.admin ? 1 : 0, id);
      if (changes.libraryAccess !== undefined)
        db.prepare("UPDATE users SET library_access = ? WHERE id = ?").run(changes.libraryAccess ? 1 : 0, id);
      if (hash) {
        // A temporary password: it only lets them choose their own, and every session using the old one ends.
        db.prepare("UPDATE users SET password_hash = ?, must_change_password = 1 WHERE id = ?").run(hash, id);
        db.prepare("DELETE FROM devices WHERE user_id = ?").run(id);
      }
      db.exec("COMMIT");
    } catch (err) {
      db.exec("ROLLBACK");
      throw err;
    }
    // Their uploads are shown as shared copies, or no longer (see `dedupe`).
    if (changes.libraryAccess !== undefined && changes.libraryAccess !== user.libraryAccess)
      tracksChanged(db);
    return this.#userById(id);
  }

  /** Deletes an account and everything it owns. */
  deleteUser(actor: AuthContext, id: string) {
    const user = this.#userById(id);
    if (id === actor.user.id)
      throw new HttpError(409, "self", "You can't delete the account you're signed in with");
    if (user.admin && this.#otherAdmins(id) === 0) {
      throw new HttpError(409, "last_admin", "The server needs at least one admin");
    }
    const db = this.#db;
    db.exec("BEGIN");
    try {
      // Playlists and queues reference their owner without a foreign key; the rest cascades.
      db.prepare("DELETE FROM playlists WHERE owner_id = ?").run(id);
      db.prepare("DELETE FROM queues WHERE user_id = ?").run(id);
      db.prepare("DELETE FROM users WHERE id = ?").run(id);
      db.exec("COMMIT");
    } catch (err) {
      db.exec("ROLLBACK");
      throw err;
    }
    return { ok: true as const };
  }

  /**
   * First run, from the admin's session: registers the person who'll actually listen, and
   * hands them this device (keeping its queue) and the playlists made so far. The admin
   * account stays, for managing the server, but is signed out of this device.
   */
  async onboard(
    auth: AuthContext,
    input: { username: string; password: string; fullName?: string },
  ): Promise<Session> {
    const users = Number((this.#db.prepare("SELECT COUNT(*) AS n FROM users").get() as Row).n);
    if (users !== 1) {
      throw new HttpError(
        409,
        "already_onboarded",
        "This server already has its users; an admin can add more",
      );
    }
    const user = await this.createUser(input.username, input.password, false, input.fullName);
    const token = newToken();
    const db = this.#db;
    db.exec("BEGIN");
    try {
      db.prepare("UPDATE playlists SET owner_id = ? WHERE owner_id = ?").run(user.id, auth.user.id);
      db.prepare("UPDATE devices SET user_id = ?, token_hash = ?, last_seen_at = ? WHERE id = ?").run(
        user.id,
        sha256(token),
        now(),
        auth.deviceId,
      );
      db.prepare("UPDATE queues SET user_id = ? WHERE device_id = ?").run(user.id, auth.deviceId);
      db.exec("COMMIT");
    } catch (err) {
      db.exec("ROLLBACK");
      throw err;
    }
    return { token, user, device: this.device({ user, deviceId: auth.deviceId }) };
  }

  preferences(userId: string): Preferences {
    const row = this.#db.prepare("SELECT data FROM user_preferences WHERE user_id = ?").get(userId) as
      | Row
      | undefined;
    // Parsing through the schema fills in defaults for preferences added since they were saved.
    return PreferencesSchema.parse(row ? JSON.parse(String(row.data)) : {});
  }

  updatePreferences(userId: string, changes: Partial<Preferences>): Preferences {
    const next = PreferencesSchema.parse({
      ...this.preferences(userId),
      ...Object.fromEntries(Object.entries(changes).filter(([, v]) => v !== undefined)),
    });
    this.#db
      .prepare(
        `INSERT INTO user_preferences (user_id, data) VALUES (?, ?)
         ON CONFLICT(user_id) DO UPDATE SET data = excluded.data`,
      )
      .run(userId, JSON.stringify(next));
    return next;
  }

  #user(r: Row): User {
    return {
      id: String(r.id),
      username: String(r.username),
      fullName: (r.full_name as string | null) ?? null,
      admin: Boolean(r.admin),
      mustChangePassword: Boolean(r.must_change_password),
      libraryAccess: r.library_access === undefined ? true : Boolean(r.library_access),
      createdAt: String(r.created_at),
    };
  }

  /** Creates (or re-keys) a device and returns its new token, shown only this once. */
  #issue(user: User, name: string, requestedId?: string): Session {
    const existing = requestedId
      ? (this.#db.prepare("SELECT user_id FROM devices WHERE id = ?").get(requestedId) as Row | undefined)
      : undefined;
    // A device id signed in by another account can't be taken over (it would expose that queue).
    const owned = !existing || existing.user_id === user.id;
    const takenByQueue = requestedId && !existing && this.#queueOwnedByOther(requestedId, user.id);
    const deviceId =
      requestedId && owned && !takenByQueue ? requestedId : `dev-${randomBytes(12).toString("hex")}`;
    const token = newToken();
    const at = now();
    this.#db
      .prepare(
        `INSERT INTO devices (id, user_id, name, token_hash, created_at, last_seen_at) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, token_hash = excluded.token_hash, last_seen_at = excluded.last_seen_at`,
      )
      .run(deviceId, user.id, name, sha256(token), at, at);
    this.#db
      .prepare("UPDATE queues SET user_id = ? WHERE device_id = ? AND user_id IS NULL")
      .run(user.id, deviceId);
    return { token, user, device: this.device({ user, deviceId }) };
  }

  #queueOwnedByOther(deviceId: string, userId: string): boolean {
    const q = this.#db.prepare("SELECT user_id FROM queues WHERE device_id = ?").get(deviceId) as
      | Row
      | undefined;
    return Boolean(q?.user_id && q.user_id !== userId);
  }
}
