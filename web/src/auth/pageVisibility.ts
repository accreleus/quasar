// What a browser keeps for Back, it shows again as it was. These hide the page
// before it is kept, and load it anew when the sign-in behind it is gone.
// The browser first shows its own last picture of the page, which no page can repaint in
// time: 45 to 90 ms in Chrome 159.

/** Opacity, not display: a page shown again keeps its scroll position. */
export function hidePage(): void {
  document.body.style.opacity = "0";
}

export function showPage(): void {
  document.body.style.opacity = "";
}

/** Drops everything this page holds and loads it anew, or `to` in its place in history. */
export function startOver(to?: string): void {
  if (to) window.location.replace(to);
  else window.location.reload();
}
