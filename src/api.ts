/**
 * Bridge to the Tauri shell.
 *
 * The React app talks to the native Rust backend. The event name stays stable
 * so saved UI state and protocol-focused tests keep using the same shape.
 *
 * Command responses travel back as `response` events carrying the `id` we
 * attached, so `request()` can hand the caller a real Promise.
 */
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { Paths, SidecarEvent } from "./types";

let nextId = 1;

type Pending = {
  resolve: (v: unknown) => void;
  reject: (e: Error) => void;
  timer: number;
};

const pending = new Map<number, Pending>();

/** Dispatched for every event the shell forwards. */
type Handler = (ev: SidecarEvent) => void;
const handlers = new Set<Handler>();
let sidecarReady = false;
let sidecarExited = false;
let startupLogs: string[] = [];

function dispatch(ev: SidecarEvent): void {
  if (ev.event === "ready") {
    sidecarReady = true;
    sidecarExited = false;
    startupLogs = [];
  } else if (ev.event === "exited") {
    sidecarReady = false;
    sidecarExited = true;
  } else if (ev.event === "log" && !sidecarReady) {
    startupLogs = [...startupLogs, ev.message].slice(-8);
  }
  if (ev.event === "response") {
    const p = pending.get(ev.id);
    if (p) {
      pending.delete(ev.id);
      window.clearTimeout(p.timer);
      if (ev.ok) p.resolve(ev.data);
      else p.reject(new Error(ev.error ?? "command failed"));
    }
  }
  handlers.forEach((h) => h(ev));
}

let unlisten: Promise<UnlistenFn> | null = null;

/** Start listening exactly once, no matter how many components subscribe. */
function ensureListening(): Promise<UnlistenFn> {
  if (!unlisten) {
    unlisten = listen<SidecarEvent>("sidecar", (e) => dispatch(e.payload));
  }
  return unlisten;
}

export function onSidecarEvent(cb: Handler): () => void {
  handlers.add(cb);
  void ensureListening();
  return () => handlers.delete(cb);
}

export async function waitForSidecarReady(timeoutMs = 120_000): Promise<void> {
  await ensureListening();
  if (sidecarReady) return;
  if (sidecarExited) {
    throw new Error(startupFailureMessage());
  }

  await new Promise<void>((resolve, reject) => {
    let timer = 0;
    const cleanup = () => {
      window.clearTimeout(timer);
      handlers.delete(onEvent);
    };
    const onEvent: Handler = (ev) => {
      if (ev.event === "ready") {
        cleanup();
        resolve();
      } else if (ev.event === "exited") {
        cleanup();
        reject(new Error(startupFailureMessage()));
      }
    };
    handlers.add(onEvent);
    timer = window.setTimeout(() => {
      cleanup();
      reject(new Error(startupFailureMessage(timeoutMs)));
    }, timeoutMs);
    if (sidecarReady) {
      cleanup();
      resolve();
    } else if (sidecarExited) {
      cleanup();
      reject(new Error(startupFailureMessage()));
    }
  });
}

function startupFailureMessage(timeoutMs?: number): string {
  const reason = timeoutMs
    ? `sidecar did not become ready within ${Math.round(timeoutMs / 1000)} seconds`
    : "sidecar exited before sending its ready event";
  return startupLogs.length
    ? `${reason}. Startup output: ${startupLogs.join(" | ")}`
    : `${reason}. Restart the desktop app and check its local data directory.`;
}

/** Send a command and await its response event. */
export async function request(
  payload: Record<string, unknown>,
  timeoutMs = 30_000,
): Promise<unknown> {
  await ensureListening();
  const id = nextId++;
  const body = { ...payload, id };

  return new Promise<unknown>((resolve, reject) => {
    const timer = window.setTimeout(() => {
      pending.delete(id);
      reject(new Error(`command "${String(payload.cmd)}" timed out`));
    }, timeoutMs);

    pending.set(id, { resolve, reject, timer });

    invoke("sidecar_send", { payload: body }).catch((e) => {
      const p = pending.get(id);
      if (p) {
        pending.delete(id);
        window.clearTimeout(p.timer);
        reject(new Error(String(e)));
      }
    });
  });
}

export const shell = {
  startSidecar: async (dataDir?: string) => {
    await ensureListening();
    sidecarReady = false;
    sidecarExited = false;
    startupLogs = [];
    return invoke("sidecar_start", { payload: dataDir ? { data_dir: dataDir } : {} });
  },

  waitForSidecarReady,

  stopSidecar: () => invoke("sidecar_stop"),

  status: () => invoke("sidecar_status") as Promise<{
    running: boolean;
    pid: number | null;
    argv: string[];
  }>,

  paths: () => invoke("app_paths") as Promise<Paths>,

  openBrowser: (url: string, title?: string) =>
    invoke("open_browser", { url, title }),

  /** Ask the sidecar to exit. Resolves once the response arrives. */
  shutdown: () => request({ cmd: "shutdown" }, 10_000),

  // --- domain commands ---------------------------------------------------
  startScrape: (settings: Record<string, unknown>) =>
    request({ cmd: "start", ...settings }),

  pause: () => request({ cmd: "pause" }),
  resume: () => request({ cmd: "resume" }),
  stop: () => request({ cmd: "stop" }),
  stats: () => request({ cmd: "stats" }),
  reset: () => request({ cmd: "reset" }, 15_000) as Promise<{
    ok: boolean;
    stats: import("./types").Stats;
  }>,
  llmStatus: (opts?: { start?: boolean; llm_url?: string; llm_model?: string }) =>
    request({ cmd: "llm_status", ...(opts ?? {}) }, 10_000) as Promise<{
      status:
        | "running"
        | "starting"
        | "stopped"
        | "not_installed"
        | "no_models"
        | "error";
      /** "router" = one llama.cpp server serving both LFM2 models. */
      mode?: "router" | "single";
      model?: string;
      url: string;
      hint?: string;
    }>,
  enrich: (opts: {
    browser_fallback: boolean;
    web_search_enabled: boolean;
    llm_enabled: boolean;
    llm_url: string;
    llm_model: string;
    all_authors?: boolean;
  }) =>
    request({ cmd: "enrich", ...opts }, opts.all_authors ? 1_800_000 : 180_000) as Promise<{
      checked: number;
      enriched: number;
      profile_cache_misses?: number;
      stats: import("./types").Stats;
    }>,
  ping: () => request({ cmd: "ping" }, 5_000),

  query: (opts: {
    search?: string;
    country?: string;
    all?: boolean;
    limit?: number;
    offset?: number;
  }) => request({ cmd: "query", ...opts }, 60_000) as Promise<{
    rows: import("./types").AuthorRecord[];
    count: number;
  }>,

  exportCsv: (
    scope: "all" | "no_website" | "has_website" = "all",
    path?: string,
    rows?: string[],
  ) =>
    request(
      { cmd: "export", format: "csv", scope, ...(path ? { path } : {}), ...(rows ? { rows } : {}) },
      60_000,
    ) as Promise<{
      path: string;
      count: number;
      format?: string;
      scope?: string;
    }>,

  exportXlsx: (
    scope: "all" | "no_website" | "has_website" = "all",
    path?: string,
    rows?: string[],
  ) =>
    request(
      { cmd: "export", format: "xlsx", scope, ...(path ? { path } : {}), ...(rows ? { rows } : {}) },
      60_000,
    ) as Promise<{
      path: string;
      count: number;
      format?: string;
      scope?: string;
    }>,

  reviewList: () =>
    request({ cmd: "review_list" }, 30_000) as Promise<{
      items: import("./types").ReviewItem[];
      count: number;
    }>,

  reviewResolve: (sourceUrl: string) =>
    request({ cmd: "review_resolve", source_url: sourceUrl }, 15_000) as Promise<{
      resolved: boolean;
      stats: import("./types").Stats;
    }>,

  merge: (keep: string, drop: string) =>
    request({ cmd: "merge", keep, drop }, 30_000) as Promise<{
      record: import("./types").AuthorRecord;
      dropped: string;
      stats: import("./types").Stats;
    }>,

  retry: (scope: "errors" | "no_contact" = "errors") =>
    request({ cmd: "retry", scope }, 30_000) as Promise<{
      ok: boolean;
      queued: number;
      scope: string;
    }>,

  updateAuthor: (source_url: string, updates: Record<string, unknown>) =>
    request({ cmd: "update_author", source_url, updates }, 15_000) as Promise<{
      record: import("./types").AuthorRecord;
    }>,
  verifyWebsite: (payload: {
    source_url: string;
    candidate_url: string;
    website_search_enabled: boolean;
    llm_enabled: boolean;
    llm_url: string;
    llm_model: string;
  }) =>
    request({ cmd: "verify_website", ...payload }, 60_000) as Promise<{
      record: import("./types").AuthorRecord;
      verified: boolean;
      evidence?: string;
      error?: string;
    }>,
};
