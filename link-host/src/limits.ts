// How many requests a caller may make in a window of time.
//
// Counts are kept in this process, so with several processes behind one address each allows its own
// share. The count of keys is bounded, so a caller who makes a new key for every request (a new
// address each time) cannot make the memory grow. What happens when it is full is the limiter's
// choice: one that counts requests forgets its oldest windows, and one that shuts a caller out
// (`evict: false`) forgets none before its window is over, and counts new keys together until there
// is room, by the group `overflowKey` puts them in (one group if it is not given), so that a flood of
// new addresses neither wipes out a shut-out nor goes uncounted, and shuts out only its own group.

export interface Verdict {
  ok: boolean;
  /** Seconds until the window is over. */
  retryAfter: number;
}

export interface RateLimiter {
  /** Counts a request. */
  hit(key: string): Verdict;
  /** Says whether a caller is over the limit, without counting: for a limit on failures that only
   * counts those. */
  blocked(key: string): Verdict;
  readonly size: number;
}

/** A fixed window for each key. A `limit` of 0 allows everything. */
export function rateLimiter({
  limit,
  windowSeconds = 60,
  now = () => Date.now(),
  maxKeys = 10_000,
  evict = true,
  overflowKey = () => '',
  onOverflow,
}: {
  limit: number;
  windowSeconds?: number;
  now?: () => number;
  maxKeys?: number;
  /** When it is full, forget the oldest windows (the default), or forget none before it is over. */
  evict?: boolean;
  /** With `evict: false`, the group a new key is counted in while the limiter is full. */
  overflowKey?: (key: string) => string;
  /** Called for each request counted in a group. */
  onOverflow?: () => void;
}): RateLimiter {
  type Window = { count: number; resetAt: number; shared?: boolean };
  // Every window is as long as every other, and one that is started again is put at the end, so the
  // map is in the order the windows end in.
  const windows = new Map<string, Window>();
  // Windows of groups, bounded too: when there are as many as keys, the oldest goes.
  const overflow = new Map<string, Window>();
  const windowMs = windowSeconds * 1000;

  // The window a key is counted in now; with `make`, one is started when there is none.
  function current(key: string, make: boolean): Window | undefined {
    const moment = now();
    const found = windows.get(key);
    if (found && found.resetAt > moment) return found;
    if (found) windows.delete(key);
    if (windows.size >= maxKeys) {
      for (const [other, entry] of windows) {
        if (entry.resetAt > moment) break;
        windows.delete(other);
      }
    }
    if (windows.size >= maxKeys) {
      if (!evict) {
        const group = overflowKey(key);
        const shared = overflow.get(group);
        if (shared && shared.resetAt > moment) return shared;
        if (shared) overflow.delete(group);
        if (!make) return undefined;
        for (const [other, entry] of overflow) {
          if (overflow.size < maxKeys && entry.resetAt > moment) break;
          overflow.delete(other);
        }
        const fresh = { count: 0, resetAt: moment + windowMs, shared: true };
        overflow.set(group, fresh);
        return fresh;
      }
      // The oldest windows, which are the ones nearest to being over, go first.
      for (const other of windows.keys()) {
        if (windows.size < maxKeys) break;
        windows.delete(other);
      }
    }
    if (!make) return undefined;
    const fresh = { count: 0, resetAt: moment + windowMs };
    windows.set(key, fresh);
    return fresh;
  }
  const retryAfter = (entry: { resetAt: number }) => Math.max(1, Math.ceil((entry.resetAt - now()) / 1000));

  return {
    hit(key) {
      if (!limit) return { ok: true, retryAfter: 0 };
      const entry = current(key, true)!;
      entry.count += 1;
      if (entry.shared) onOverflow?.();
      return { ok: entry.count <= limit, retryAfter: retryAfter(entry) };
    },
    blocked(key) {
      if (!limit) return { ok: true, retryAfter: 0 };
      const entry = current(key, false);
      if (!entry) return { ok: true, retryAfter: 0 };
      return { ok: entry.count < limit, retryAfter: retryAfter(entry) };
    },
    get size() {
      return windows.size;
    },
  };
}
