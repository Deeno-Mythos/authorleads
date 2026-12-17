export interface ColumnDef {
  key: keyof AuthorRecord;
  label: string;
  width: number;
  editable: boolean;
}

/** One row of the `authors` table, as returned by the sidecar's `query`. */
export interface AuthorRecord {
  id?: number;
  source_url: string;
  handle: string | null;
  name: string | null;
  country_raw: string | null;
  country: string | null;
  state_region: string;
  field_evidence: string;
  phone: string;
  email: string;
  facebook: string;
  instagram: string;
  x: string;
  linkedin: string;
  listed_website: string;
  website_source: string;
  has_website: number;
  website_url: string;
  website_status: string;
  book_title: string;
  contact: string;
  web_profiles: string;
  email_or_contact: string;
  needs_book_lookup: number;
  review_status: "pending" | "done" | string;
  edited_fields: string;
  notes: string;
  scraped_at: string | null;
  http_status: number | null;
  is_lead: number;
  skip_reason: string | null;
}

/** `progress` event payload. */
export interface Progress {
  pages: number;
  leads: number;
  errors: number;
  skipped: number;
  cached: number;
  stopped: boolean;
  paused: boolean;
  handles_done: number;
  handles_total: number;
  current_name?: string;
  current_url?: string;
  current_phase?: string;
  current_message?: string;
  found_fields?: string[];
}

/** `done` / `stats` payload: DB counters plus the live run counters. */
export interface Stats extends Progress {
  profiles_scraped: number;
  leads_found: number;
  fetch_attempts: number;
  needs_review: number;
  skipped_has_website: number;
  no_website_count?: number;
  has_website_count?: number;
  legacy_skipped_website?: number;
  missing_authors?: number;
  needs_book_lookup_count?: number;
  by_country: Record<string, number>;
  state?: string;
}

export type ExportScope = "no_website" | "has_website" | "all";

/** One row of the `needs_review` table, joined with its author if stored. */
export interface ReviewItem {
  source_url: string;
  reason: string;
  detail: string | null;
  created_at: string | null;
  name: string | null;
  handle: string | null;
  country: string | null;
  book_title: string | null;
}

export type RunState =
  | "idle"
  | "starting"
  | "running"
  | "paused"
  | "stopping"
  | "stopped"
  | "exited";

/** Settings the UI sends with `start`. */
export interface RunSettings {
  delay: number;
  jitter: number;
  concurrency: number;
  retries: number;
  timeout: number;
  limit: number | null;
  countries: string[];
  scrape_personal_websites: boolean;
  browser_fallback: boolean;
  website_search_enabled: boolean;
  web_search_enabled: boolean;
  llm_enabled: boolean;
  llm_url: string;
  llm_model: string;
}

/** Anything the sidecar writes on stdout. */
export type SidecarEvent =
  | { event: "ready"; version: string; db: string; csv: string; state: string; columns?: ColumnDef[] }
  | { event: "state"; state: RunState; paused: boolean; stopped: boolean; run_id: number }
  | { event: "start"; delay: number; concurrency: number; limit: number | null; countries: string[] }
  | { event: "record"; record: AuthorRecord }
  | ({ event: "progress" } & Progress)
  | { event: "error"; message: string; source_url: string; status?: number }
  | ({ event: "done" } & { stats: Stats })
  | { event: "response"; id: number; ok: boolean; data?: unknown; error?: string }
  | { event: "log"; level: string; message: string; raw?: string }
  | { event: "exited" };

export interface Paths {
  data_dir: string | null;
  csv: string | null;
  db: string | null;
  cache: string | null;
}
