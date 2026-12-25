// Shared sequential cursor-pagination helper for web API list calls.

/** Hard ceiling on sequential cursor fetches (200 × 50 = 10,000 rows): bounds
 *  memory and request count even if a server keeps issuing fresh cursors. */
export const MAX_CURSOR_PAGES = 200;

/**
 * Thrown when page 2 or later of a cursor-paginated read fails: carries the
 * already-loaded value alongside the underlying error. `useResource` treats a
 * raw `PartialLoadError` as a plain load error unless the fetch explicitly
 * opts in via `PartialData` / `rethrowPartialData` in `lib/resource/`.
 */
export class PartialLoadError<T = unknown> extends Error {
  readonly data: T;
  readonly cause: unknown;

  constructor(data: T, cause: unknown) {
    super(cause instanceof Error ? cause.message : String(cause));
    this.data = data;
    this.cause = cause;
  }
}

export interface CursorPage<T> {
  items: T[];
  next_cursor: string | null;
}

/**
 * Follow `next_cursor` sequentially to the end, deduping by item `id` across
 * pages (concurrent inserts can shift offset pages), stopping on a repeated
 * cursor, and capping at `MAX_CURSOR_PAGES` (warning on cap hit).
 *
 * Page-1 errors throw raw; errors on page 2+ throw `PartialLoadError<T[]>`
 * carrying the deduped items already loaded. An aborted `signal` stops the loop
 * and throws raw: nobody wants the partial rows of a cancelled read.
 */
export async function collectCursorPages<T extends { id: string }>(
  fetchPage: (cursor: string | undefined) => Promise<CursorPage<T>>,
  label: string,
  signal?: AbortSignal,
): Promise<T[]> {
  const items: T[] = [];
  const seen = new Set<string>();
  const cursors = new Set<string>();
  let cursor: string | undefined;

  for (let page = 0; page < MAX_CURSOR_PAGES; page++) {
    signal?.throwIfAborted();
    let res: CursorPage<T>;
    try {
      res = await fetchPage(cursor);
    } catch (err) {
      throw page > 0 && !signal?.aborted ? new PartialLoadError(items, err) : err;
    }

    for (const item of res.items) {
      if (!seen.has(item.id)) {
        seen.add(item.id);
        items.push(item);
      }
    }

    const next = res.next_cursor || undefined;
    if (!next || cursors.has(next)) return items;
    cursors.add(next);
    cursor = next;
  }

  console.warn(`${label}: page cap (${MAX_CURSOR_PAGES}) reached`);
  return items;
}

/**
 * Same as `collectCursorPages`, returning the `{ items, next_cursor: null }`
 * envelope so existing callers need no signature or shape change.
 */
export async function collectCursorEnvelope<T extends { id: string }>(
  fetchPage: (cursor: string | undefined) => Promise<CursorPage<T>>,
  label: string,
  signal?: AbortSignal,
): Promise<{ items: T[]; next_cursor: null }> {
  try {
    return { items: await collectCursorPages(fetchPage, label, signal), next_cursor: null };
  } catch (err) {
    throw err instanceof PartialLoadError
      ? new PartialLoadError({ items: err.data as T[], next_cursor: null }, err.cause)
      : err;
  }
}
