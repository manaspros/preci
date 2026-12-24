// Starts the setup page.

import { TOKEN, start } from "./wizard.ts";

/** Takes the token out of the address, so it doesn't stay in the history or get copied along. */
function setupToken(): string | null {
  const given = new URLSearchParams(location.search).get("token");
  if (given) {
    sessionStorage.setItem(TOKEN, given);
    history.replaceState(null, "", location.pathname);
  }
  return given ?? sessionStorage.getItem(TOKEN);
}

const root = document.getElementById("wizard");
if (root) start(root, setupToken());
