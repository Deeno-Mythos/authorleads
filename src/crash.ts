/**
 * Surfaces uncaught errors on screen.
 *
 * A desktop app has no console open by default, so an exception thrown before
 * React mounts (or from a Tauri event listener) would otherwise leave a blank
 * window with no clue why. The overlay is plain DOM so it works even when the
 * React tree never rendered, and `ErrorBoundary` writes into the same overlay
 * so there is exactly one place to look.
 */

let buffer: Array<[string, string]> = [];

export function showCrash(title: string, detail: string): void {
  // Never let a failure inside the reporter itself recurse.
  try {
    buffer = buffer.filter(([t]) => t !== title);
    buffer.push([title, detail]);

    let el = document.getElementById("al-crash");
    if (!el) {
      el = document.createElement("div");
      el.id = "al-crash";
      document.body.appendChild(el);
    }
    el.textContent = buffer
      .map(([t, d]) => `=== ${t} ===\n${d}`)
      .join("\n\n");
    el.style.display = "block";
  } catch {
    /* nothing else we can do */
  }
}

function describe(r: unknown): string {
  if (r instanceof Error) return r.stack ?? r.message;
  if (typeof r === "string") return r;
  try {
    return JSON.stringify(r, null, 2);
  } catch {
    return String(r);
  }
}

/**
 * Snapshot of App state that `App` publishes on `window.__al` after every
 * render. Included in crash reports so a bad payload can be identified
 * without a devtools console.
 */
function snapshot(): string {
  try {
    const s = (window as unknown as { __al?: unknown }).__al;
    if (s === undefined) return "";
    return `\n\n--- app state ---\n${JSON.stringify(s, null, 2) ?? String(s)}`;
  } catch {
    return "\n\n--- app state ---\n(unserialisable)";
  }
}

export function installCrashOverlay(): void {
  window.addEventListener("error", (ev) => {
    showCrash(
      "Uncaught error",
      describe(ev.error ?? ev.message) + snapshot(),
    );
  });

  window.addEventListener("unhandledrejection", (ev) => {
    showCrash(
      "Unhandled promise rejection",
      describe(ev.reason) + snapshot(),
    );
  });
}

/** Called once the app has rendered successfully, so a stale report clears. */
export function clearCrash(): void {
  try {
    buffer = [];
    const el = document.getElementById("al-crash");
    if (el) el.remove();
  } catch {
    /* ignore */
  }
}
