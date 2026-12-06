// A scanned pairing code opens /app/device-pair#pair=<secret> in a browser that
// must never use it (control-api.md §The QR payload). main.tsx calls this before
// anything renders: the fragment is dropped unread, and the page then mounts
// without the providers, which would call the API.

export function takePairFallback(): boolean {
  if (!/^\/app\/device-pair\/?$/.test(window.location.pathname)) return false;
  window.history.replaceState(window.history.state, "", window.location.pathname);
  return true;
}
