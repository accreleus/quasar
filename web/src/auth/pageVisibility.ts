// What a browser keeps for Back, it shows again as it was. These hide the page
// before it is kept, and load it anew when the sign-in behind it is gone.

/** Opacity, not display: a page shown again keeps its scroll position. */
export function hidePage(): void {
  document.body.style.opacity = "0";
}

export function showPage(): void {
  document.body.style.opacity = "";
}

/** Drops everything this page holds and starts from the sign-in now stored. */
export function startOver(): void {
  hidePage();
  window.location.reload();
}
