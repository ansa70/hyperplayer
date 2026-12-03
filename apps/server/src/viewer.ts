import { AsyncLocalStorage } from "node:async_hooks";

/**
 * Whose library a database query sees: uploads are private to their owner, so the
 * `tracks` view (see db.ts) shows the shared tracks plus the requesting user's own
 * uploads, and users without access to the shared library (made from an invite) only
 * their uploads. Each API request runs as its caller (`asViewer`); work outside
 * requests, and background work a request sets off (`inBackground`), sees every track.
 */
const store = new AsyncLocalStorage<{ id: string; library: boolean }>();

/** Seen by background work: every track, whoever owns it. */
export const EVERYONE = "*";

/** The user whose library queries see now (a user id, "" for anonymous requests, or EVERYONE). */
export function viewer(): string {
  return store.getStore()?.id ?? EVERYONE;
}

/** Whether a track owned by `owner` (null: the shared library) is seen now. */
export function canSee(owner: string | null): boolean {
  const v = store.getStore();
  if (!v) return true;
  return owner === null ? v.library : owner === v.id;
}

/**
 * Runs `f`, and everything it sets off, as `userId` ("" for anonymous: shared tracks
 * only); `library` false hides the shared library, leaving the user's own uploads.
 */
export function asViewer<T>(userId: string, f: () => T, library = true): T {
  return store.run({ id: userId, library }, f);
}

/** Runs `f` (a scan, a sync, a queue's worker) as background work: seeing every track. */
export function inBackground<T>(f: () => T): T {
  return store.exit(f);
}
