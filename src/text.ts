/**
 * Render any IPC value as text.
 *
 * Everything crossing the Tauri boundary is `as`-cast to a TS type, so a
 * payload that does not match at runtime (a wrapped `Result`, an error object)
 * would otherwise reach JSX as a raw object and blank the window with
 * "Objects are not valid as a React child". Stringify instead: never crash,
 * and show what actually arrived.
 */
export function txt(v: unknown): string {
  if (v === null || v === undefined) return "";
  if (typeof v === "string") return v;
  if (typeof v === "number" || typeof v === "boolean") return String(v);
  try {
    return JSON.stringify(v);
  } catch {
    return String(v);
  }
}
