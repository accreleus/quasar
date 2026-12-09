// The `?next=` sign-in return target (#1766). Anyone can write that link, so only
// this origin's /app and /play paths are honoured; the answer is the parsed path,
// never the raw string.
export function safeNext(next: string | null): string | null {
  if (!next?.startsWith("/")) return null;
  // The parser reads "//host", "/\\host" and "/<tab>/host" as another origin, and
  // folds "..", so both checks below see what the browser would actually load.
  let url: URL;
  try {
    url = new URL(next, window.location.origin);
  } catch {
    return null;
  }
  if (url.origin !== window.location.origin) return null;
  // An encoded slash or backslash is a path separator to the server, not to this check.
  if (!/^\/(app|play)(\/|$)/.test(url.pathname) || /%2f|%5c/i.test(url.pathname)) return null;
  return url.pathname + url.search + url.hash;
}

/** /play is a separate document: the router cannot reach it. */
export const isPlayPath = (path: string) => /^\/play([/?#]|$)/.test(path);
