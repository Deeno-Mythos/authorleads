import { useEffect, useMemo, useRef, useState } from "react";
import { onSidecarEvent, shell } from "./api";
import { clearCrash } from "./crash";
import { txt } from "./text";
import type {
  AuthorRecord,
  ColumnDef,
  Paths,
  Progress,
  ReviewItem,
  RunSettings,
  RunState,
  SidecarEvent,
  Stats,
} from "./types";
import { Controls } from "./components/Controls";
import { StatsBar } from "./components/StatsBar";
import { DEFAULT_COLUMNS, ResultsTable } from "./components/ResultsTable";
import { ReviewPanel } from "./components/ReviewPanel";
import { SettingsPanel } from "./components/SettingsPanel";
import { duplicateGroups } from "./dupes";

const DEFAULT_SETTINGS: RunSettings = {
  delay: 3.5,
  jitter: 0.43,
  concurrency: 1,
  retries: 3,
  timeout: 30,
  limit: null,
  countries: ["USA", "UK"],
  scrape_personal_websites: true,
  browser_fallback: true,
  website_search_enabled: true,
  web_search_enabled: true,
  llm_enabled: true,
  llm_url: "http://127.0.0.1:8080",
  // The app runs the LFM2 router: this is the capable (System 2) model the
  // ad-hoc LLM helpers address. System 1 (the 350M) is used only internally.
  // llama-server's `-hf` flag needs an owner/repository, optionally with a
  // quantization suffix. This repo provides the Q4_K_M LFM model.
  llm_model: "ss-lab/LFM2.5-1.2B-Instruct-GGUF:Q4_K_M",
};

const MAX_LOGS = 400;
const MAX_RECORDS = 50_000;

type View = "leads" | "review" | "activity" | "settings";

interface LogLine {
  level: string;
  message: string;
}

interface FilterPreset {
  name: string;
  search: string;
  country: string;
  reviewStatus: string;
  needsBookLookup: boolean;
  missingContact: boolean;
  needsAttention: boolean;
  leadsOnly: boolean;
}

function isNeedsAttention(record: AuthorRecord): boolean {
  if (!record.email?.trim() || !record.phone?.trim()) return true;
  try {
    const evidence = JSON.parse(record.field_evidence || "{}") as Record<
      string,
      { status?: string }
    >;
    return ["email", "phone"].some((key) =>
      !["found", "not_found"].includes(evidence[key]?.status || ""),
    );
  } catch {
    return true;
  }
}

export default function App() {
  const [records, setRecords] = useState<AuthorRecord[]>([]);
  const [columns, setColumns] = useState<ColumnDef[]>(DEFAULT_COLUMNS);
  const [progress, setProgress] = useState<Progress | null>(null);
  const [stats, setStats] = useState<Stats | null>(null);
  const [runState, setRunState] = useState<RunState>("idle");
  const [enrichScope, setEnrichScope] = useState<"all" | "contacts" | null>(null);
  const [logs, setLogs] = useState<LogLine[]>([]);
  const [fatal, setFatal] = useState<string | null>(null);
  const [view, setView] = useState<View>("leads");
  const [settings, setSettings] = useState<RunSettings>(DEFAULT_SETTINGS);
  const [paths, setPaths] = useState<Paths | null>(null);
  const [toast, setToast] = useState<{ msg: string; kind: "ok" | "err" } | null>(
    null,
  );
  const [theme, setTheme] = useState<"dark" | "light">(() =>
    localStorage.getItem("authorleads-theme") === "light" ? "light" : "dark",
  );
  const [llmStatus, setLlmStatus] = useState<string>("checking");
  const [reviewItems, setReviewItems] = useState<ReviewItem[]>([]);
  const [reviewLoading, setReviewLoading] = useState(false);

  const [search, setSearch] = useState("");
  const [country, setCountry] = useState("");
  const [reviewStatus, setReviewStatus] = useState("");
  const [needsBookLookup, setNeedsBookLookup] = useState(false);
  const [missingContact, setMissingContact] = useState(false);
  const [needsAttention, setNeedsAttention] = useState(false);
  const [leadsOnly, setLeadsOnly] = useState(true);
  const [savedFilters, setSavedFilters] = useState<FilterPreset[]>(() => {
    try {
      const parsed: unknown = JSON.parse(localStorage.getItem("authorleads-filters") || "[]");
      return Array.isArray(parsed)
        ? parsed.filter((item): item is FilterPreset =>
            !!item && typeof item.name === "string",
          )
        : [];
    } catch {
      return [];
    }
  });

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    localStorage.setItem("authorleads-theme", theme);
  }, [theme]);

  useEffect(() => {
    localStorage.setItem("authorleads-filters", JSON.stringify(savedFilters));
  }, [savedFilters]);

  const booted = useRef(false);
  const logEnd = useRef<HTMLDivElement>(null);

  const pushLog = (level: string, message: string) => {
    setLogs((prev) => {
      const next = [...prev, { level, message }];
      return next.length > MAX_LOGS ? next.slice(-MAX_LOGS) : next;
    });
  };

  const flash = (msg: string, kind: "ok" | "err" = "ok") => {
    setToast({ msg, kind });
    window.setTimeout(() => setToast(null), 5000);
  };

  // ------------------------------------------------------------- boot
  useEffect(() => {
    // Subscribe on EVERY mount. The `booted` guard below must not guard the
    // subscription: StrictMode mounts, cleans up, then mounts again, and a
    // guarded subscribe would leave the UI permanently deaf to live events.
    const unlisten = onSidecarEvent(handleEvent);

    // Reaching this effect means React rendered successfully, so any crash
    // report left by a previous attempt is stale.
    clearCrash();

    if (!booted.current) {
      booted.current = true;
      void boot();
    }

    return unlisten;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  async function refreshReview() {
    setReviewLoading(true);
    try {
      const res = await shell.reviewList();
      setReviewItems(res.items);
    } catch (e) {
      pushLog("error", `review_list: ${String(e)}`);
    } finally {
      setReviewLoading(false);
    }
  }

  async function boot() {
    try {
      const p = await shell.paths();
      setPaths(p);

      const st = await shell.status();
      if (!st.running) {
        pushLog("info", "starting native scraper…");
        await shell.startSidecar();
        await shell.waitForSidecarReady();
      } else {
        pushLog("info", "native scraper is ready");
      }

      const [res, s] = await Promise.all([
        shell.query({ all: true, limit: MAX_RECORDS }),
        shell.stats() as Promise<Stats>,
      ]);
      setRecords(res.rows);
      pushLog("info", `loaded ${res.rows.length} stored profile(s)`);
      setStats(s);
      if (s.state) setRunState(s.state as RunState);

      if (settings.llm_enabled) {
        const ls = await shell.llmStatus({
          start: true,
          llm_url: settings.llm_url,
          llm_model: settings.llm_model,
        });
        setLlmStatus(ls.status);
        if (ls.hint) {
          // Fail-fast reasons (no models / no llama-server) must be visible:
          // without the router a scrape is refused, so this is not a warning.
          pushLog(
            ["not_installed", "no_models", "error"].includes(ls.status)
              ? "error"
              : "warn",
            ls.hint,
          );
        }
      } else {
        setLlmStatus("off");
      }
      void refreshReview();
    } catch (e) {
      const msg = String(e);
      setFatal(msg);
      pushLog("error", msg);
    }
  }

  // Poll llama-server health while it is downloading/loading the model.
  useEffect(() => {
    if (llmStatus !== "starting") return;
    const timer = window.setInterval(async () => {
      try {
        const ls = await shell.llmStatus({
          llm_url: settings.llm_url,
          llm_model: settings.llm_model,
        });
        setLlmStatus(ls.status);
        if (ls.status === "running") {
          pushLog("info", `LFM2 router ready at ${ls.url}`);
        } else if (ls.hint && ["error", "no_models", "not_installed"].includes(ls.status)) {
          pushLog("error", ls.hint);
        }
      } catch {
        // ignore transient poll errors while booting
      }
    }, 3000);
    return () => window.clearInterval(timer);
  }, [llmStatus, settings.llm_url, settings.llm_model]);

  // Keep the Activity view pinned to the newest line.
  useEffect(() => {
    if (view !== "activity") return;
    logEnd.current?.scrollIntoView({ block: "end" });
  }, [logs, view]);

  // ------------------------------------------------------------ events
  function handleEvent(ev: SidecarEvent) {
    switch (ev.event) {
      case "ready":
        if (ev.columns && ev.columns.length > 0) {
          setColumns(ev.columns);
        }
        pushLog("info", `native scraper ready v${ev.version}`);
        break;

      case "state":
        setRunState(ev.state);
        break;

      case "record":
        setRecords((prev) => {
          const i = prev.findIndex(
            (r) => r.source_url === ev.record.source_url,
          );
          if (i >= 0) {
            const next = prev.slice();
            next[i] = ev.record;
            return next;
          }
          return prev.length >= MAX_RECORDS
            ? prev
            : [...prev, ev.record];
        });
        break;

      case "progress":
        setProgress(ev);
        break;

      case "done":
        setStats(ev.stats);
        setProgress(null);
        // Run state is owned by the explicit "state" events (the sidecar emits
        // a terminal one right after `done`); the copy carried on `stats` is
        // captured mid-run and would briefly show "running"/"stopping" here.
        pushLog(
          "info",
          `run finished — ${ev.stats.profiles_scraped} scraped, ` +
            `${ev.stats.leads_found} leads, ${ev.stats.errors} errors`,
        );
        void refreshReview();
        break;

      case "error":
        pushLog("error", ev.source_url ? `${ev.message} (${ev.source_url})` : ev.message);
        break;

      case "log":
        pushLog(ev.level, ev.message);
        break;

      case "exited":
        setRunState("exited");
        pushLog("warn", "native scraper stopped");
        break;

      case "response":
        // Handled by api.ts's pending map; nothing to do here.
        break;
    }
  }

  // ------------------------------------------------------------ actions
  const isEnriching = enrichScope !== null;
  const busy = runState === "starting" || runState === "stopping" || isEnriching;

  const start = async (rescrapeMissing = false) => {
    setFatal(null);
    const previous = runState;
    // Immediate activity feedback: flip to "starting" before the sidecar
    // replies so the button and state chip never look inert while we wait.
    setRunState("starting");
    pushLog(
      "info",
      rescrapeMissing ? "starting re-scrape of missing authors…" : "starting scrape…",
    );
    try {
      await shell.startScrape({
        delay: settings.delay,
        jitter: settings.jitter,
        concurrency: settings.concurrency,
        retries: settings.retries,
        timeout: settings.timeout,
        limit: settings.limit,
        countries: settings.countries,
        rescrape_missing: rescrapeMissing,
        scrape_personal_websites: settings.scrape_personal_websites,
        browser_fallback: settings.browser_fallback,
        website_search_enabled: settings.website_search_enabled,
        web_search_enabled: settings.web_search_enabled,
        llm_enabled: settings.llm_enabled,
        llm_url: settings.llm_url,
        llm_model: settings.llm_model,
      });
      setRunState("running");
    } catch (e) {
      // The sidecar declined the command (e.g. a run is already active); show
      // its reason instead of leaving the UI stuck on "starting".
      setRunState(previous);
      flash(String(e), "err");
      pushLog("error", String(e));
    }
  };

  const act = async (fn: () => Promise<unknown>, label: string) => {
    try {
      await fn();
    } catch (e) {
      flash(`${label} failed: ${String(e)}`, "err");
      pushLog("error", `${label}: ${String(e)}`);
    }
  };

  const doExportCsv = async (rows?: string[]) => {
    try {
      const res = await shell.exportCsv("all", undefined, rows);
      flash(`Exported ${res.count} rows to ${res.path}`);
      pushLog("info", `exported ${res.count} rows -> ${res.path}`);
    } catch (e) {
      flash(`Export failed: ${String(e)}`, "err");
      pushLog("error", `export csv: ${String(e)}`);
    }
  };

  const doExportXlsx = async (rows?: string[]) => {
    try {
      const res = await shell.exportXlsx("all", undefined, rows);
      flash(`Exported ${res.count} rows to ${res.path}`);
      pushLog("info", `exported ${res.count} rows -> ${res.path}`);
    } catch (e) {
      flash(`Export failed: ${String(e)}`, "err");
      pushLog("error", `export xlsx: ${String(e)}`);
    }
  };

  const doRetry = async (scope: "errors" | "no_contact") => {
    setFatal(null);
    const previous = runState;
    setRunState("starting");
    pushLog("info", `retry: ${scope === "errors" ? "failed" : "no-contact"} profiles`);
    try {
      const res = await shell.retry(scope);
      setRunState("running");
      flash(`Retrying ${res.queued} profile(s)`);
    } catch (e) {
      setRunState(previous);
      flash(String(e), "err");
      pushLog("error", `retry: ${String(e)}`);
    }
  };

  const handleReviewResolve = async (sourceUrl: string) => {
    try {
      const res = await shell.reviewResolve(sourceUrl);
      setReviewItems((prev) => prev.filter((item) => item.source_url !== sourceUrl));
      setStats(res.stats);
    } catch (e) {
      flash(`Mark done failed: ${String(e)}`, "err");
    }
  };

  const handleMerge = async (keep: string, drop: string) => {
    try {
      const res = await shell.merge(keep, drop);
      setRecords((prev) =>
        prev
          .filter((r) => r.source_url !== drop)
          .map((r) => (r.source_url === keep ? res.record : r)),
      );
      setStats(res.stats);
      flash("Merged two records");
    } catch (e) {
      flash(`Merge failed: ${String(e)}`, "err");
      pushLog("error", `merge: ${String(e)}`);
    }
  };

  const runEnrichment = async (allAuthors: boolean) => {
    setEnrichScope(allAuthors ? "all" : "contacts");
    pushLog(
      "info",
      allAuthors ? "enrich: started for all stored authors" : "enrich: started for authors with websites",
    );
    try {
      flash(allAuthors ? "Enriching all stored authors…" : "Enriching contacts from personal websites…");
      const res = await shell.enrich({
        browser_fallback: settings.browser_fallback,
        web_search_enabled: settings.web_search_enabled,
        llm_enabled: settings.llm_enabled,
        llm_url: settings.llm_url,
        llm_model: settings.llm_model,
        all_authors: allAuthors,
      });
      setProgress(null);
      setStats(res.stats);
      const cacheNote =
        allAuthors && res.profile_cache_misses
          ? `; ${res.profile_cache_misses} profile(s) had no cached HTML`
          : "";
      flash(`Checked ${res.checked} author(s), enriched ${res.enriched} record(s)${cacheNote}`);
      pushLog("info", `enrich: checked ${res.checked}, enriched ${res.enriched}${cacheNote}`);
    } catch (e) {
      setProgress(null);
      flash(`Enrich failed: ${String(e)}`, "err");
      pushLog("error", `enrich: ${String(e)}`);
    } finally {
      setEnrichScope(null);
    }
  };
  const doEnrich = () => runEnrichment(false);
  const doEnrichAll = () => runEnrichment(true);

  const doReset = async () => {
    try {
      const res = await shell.reset();
      setRecords([]);
      setProgress(null);
      setStats(res.stats);
      setLogs([]);
      flash("Cleared all scraped data and cache");
    } catch (e) {
      flash(`Reset failed: ${String(e)}`, "err");
      pushLog("error", `reset: ${String(e)}`);
    }
  };

  const handleUpdateAuthor = async (
    sourceUrl: string,
    updates: Record<string, unknown>,
  ) => {
    try {
      const websiteUrl = updates.website_url;
      if (typeof websiteUrl === "string" && websiteUrl.trim()) {
        const verification = await shell.verifyWebsite({
          source_url: sourceUrl,
          candidate_url: websiteUrl.trim(),
          website_search_enabled: settings.website_search_enabled,
          llm_enabled: settings.llm_enabled,
          llm_url: settings.llm_url,
          llm_model: settings.llm_model,
        });
        if (!verification.verified) {
          flash(
            verification.evidence || verification.error || "The local LLM could not verify this website.",
            "err",
          );
          return;
        }
        setRecords((prev) =>
          prev.map((r) =>
            r.source_url === sourceUrl ? verification.record : r,
          ),
        );
        const s = (await shell.stats()) as Stats;
        setStats(s);
        flash(`Verified website: ${verification.record.website_url}`);
        return;
      }

      const res = await shell.updateAuthor(sourceUrl, updates);
      setRecords((prev) =>
        prev.map((r) => (r.source_url === sourceUrl ? res.record : r)),
      );
      const s = (await shell.stats()) as Stats;
      setStats(s);
    } catch (e) {
      flash(`Save failed: ${String(e)}`, "err");
      pushLog("error", `update_author: ${String(e)}`);
    }
  };

  const openUrl = async (url: string, title: string) => {
    try {
      await shell.openBrowser(url, title);
    } catch (e) {
      const message = `Open link failed: ${String(e)}`;
      flash(message, "err");
      pushLog("error", message);
    }
  };

  const searchWebsite = (sourceUrl: string) => {
    const record = records.find((r) => r.source_url === sourceUrl);
    if (!record) return;
    const authorName = (record.name || record.handle || "").trim();
    const query = `"${authorName}" author official website` +
      (record.book_title ? ` "${record.book_title}"` : "");
    const url = `https://www.google.com/search?q=${encodeURIComponent(query)}`;
    void openUrl(url, `Website search — ${authorName}`);
  };

  // ------------------------------------------------------------ filtering
  const baseRows = useMemo(
    () => (leadsOnly ? records.filter((r) => r.is_lead === 1) : records),
    [records, leadsOnly],
  );

  const hasWebsiteCount = useMemo(
    () => baseRows.filter((r) => r.has_website === 1).length,
    [baseRows],
  );

  const visible = useMemo(() => {
    const q = search.trim().toLowerCase();
    return baseRows.filter((r) => {
      if (country && r.country !== country) return false;
      if (reviewStatus && (r.review_status || "pending") !== reviewStatus)
        return false;
      if (needsBookLookup && r.needs_book_lookup !== 1) return false;
      if (missingContact && txt(r.contact).trim() !== "")
        return false;
      if (needsAttention && !isNeedsAttention(r)) return false;
      if (!q) return true;
      return (
        txt(r.name).toLowerCase().includes(q) ||
        txt(r.book_title).toLowerCase().includes(q) ||
        txt(r.contact).toLowerCase().includes(q) ||
        txt(r.web_profiles).toLowerCase().includes(q) ||
        txt(r.state_region).toLowerCase().includes(q) ||
        txt(r.source_url).toLowerCase().includes(q) ||
        txt(r.handle).toLowerCase().includes(q)
      );
    });
  }, [
    baseRows,
    search,
    country,
    reviewStatus,
    needsBookLookup,
    missingContact,
    needsAttention,
  ]);

  const duplicateMatches = useMemo(() => {
    const keysByRecord = new Map<string, Set<string>>();
    const recordsByKey = new Map<string, Set<string>>();
    const namesByUrl = new Map<string, string>();
    for (const record of records) {
      const keys = new Set<string>();
      const email = txt(record.email).trim().toLowerCase();
      if (email) keys.add(`email:${email}`);
      const phone = txt(record.phone).replace(/\D/g, "");
      try {
        const evidence = JSON.parse(record.field_evidence || "{}") as Record<
          string,
          { checks?: { status?: string; method?: string }[] }
        >;
        const hasReliablePhoneEvidence = evidence.phone?.checks?.some(
          (check) => check.status === "found" && check.method !== "page_text",
        );
        if (hasReliablePhoneEvidence && phone.length >= 10) {
          keys.add(`phone:${phone}`);
        }
      } catch {
        // Without provenance, avoid labeling matching numbers as duplicates.
      }
      keysByRecord.set(record.source_url, keys);
      namesByUrl.set(record.source_url, record.name || record.handle || record.source_url);
      for (const key of keys) {
        const urls = recordsByKey.get(key) || new Set<string>();
        urls.add(record.source_url);
        recordsByKey.set(key, urls);
      }
    }
    const matches: Record<string, string[]> = {};
    for (const [sourceUrl, keys] of keysByRecord) {
      const duplicates = new Set<string>();
      for (const key of keys) {
        for (const otherUrl of recordsByKey.get(key) || []) {
          if (otherUrl !== sourceUrl) duplicates.add(namesByUrl.get(otherUrl) || otherUrl);
        }
      }
      if (duplicates.size) matches[sourceUrl] = [...duplicates];
    }
    return matches;
  }, [records]);

  const duplicateGroupsAll = useMemo(() => duplicateGroups(records), [records]);

  const noContactCount = useMemo(
    () =>
      records.filter(
        (r) =>
          r.is_lead === 1 &&
          !txt(r.contact).trim() &&
          !txt(r.email).trim() &&
          !txt(r.phone).trim(),
      ).length,
    [records],
  );

  const saveFilter = (name: string) => {
    const preset: FilterPreset = {
      name,
      search,
      country,
      reviewStatus,
      needsBookLookup,
      missingContact,
      needsAttention,
      leadsOnly,
    };
    setSavedFilters((current) => [
      ...current.filter((item) => item.name !== name),
      preset,
    ]);
  };

  const loadFilter = (name: string) => {
    const preset = savedFilters.find((item) => item.name === name);
    if (!preset) return;
    setSearch(preset.search || "");
    setCountry(preset.country || "");
    setReviewStatus(preset.reviewStatus || "");
    setNeedsBookLookup(!!preset.needsBookLookup);
    setMissingContact(!!preset.missingContact);
    setNeedsAttention(!!preset.needsAttention);
    setLeadsOnly(preset.leadsOnly !== false);
  };

  const leadCount = useMemo(
    () => records.filter((r) => r.is_lead === 1).length,
    [records],
  );

  const missingCount =
    (stats?.legacy_skipped_website ?? 0) +
    (stats?.missing_authors ?? 0) +
    (stats?.needs_book_lookup_count ?? 0);

  // Diagnostic: publish the exact values used below so that if render throws,
  // `crash.ts` can print them. Assigned during render (not in an effect) so the
  // snapshot is fresh at the moment of failure.
  try {
    (window as unknown as Record<string, unknown>).__al = {
      paths,
      fatal,
      runState,
      stats,
      progress,
      logTail: logs.slice(-6),
      recordSample: records.slice(0, 1),
    };
  } catch {
    /* the reporter must never be the thing that crashes */
  }

  // ------------------------------------------------------------ chrome
  const llmTone =
    llmStatus === "running"
      ? "ok"
      : llmStatus === "starting"
        ? "warn"
        : ["not_installed", "no_models", "error"].includes(llmStatus)
          ? "bad"
          : "";
  const llmLabel =
    llmStatus === "not_installed"
      ? "no server"
      : llmStatus === "no_models"
        ? "no models"
        : llmStatus;
  const llmTitle =
    llmStatus === "not_installed"
      ? "llama-server not found. Install llama.cpp so llama-server is on PATH (or next to the app)."
      : llmStatus === "no_models"
        ? "LFM2 models not found — the Activity log lists the directories that were searched."
        : llmStatus === "error"
          ? "llama-server failed to start — check the Activity log."
          : `LFM2 router at ${settings.llm_url}`;

  const runTone =
    runState === "running"
      ? "ok"
      : ["starting", "stopping", "paused"].includes(runState)
        ? "warn"
        : runState === "exited"
          ? "bad"
          : "";

  const countryBreakdown = stats
    ? Object.entries(stats.by_country)
        .map(([k, v]) => `${k} ${v}`)
        .join(" · ")
    : "";

  const headers: Record<View, { title: string; sub: string }> = {
    review: {
      title: "Review",
      sub: `${reviewItems.length} to check · ${duplicateGroupsAll.length} duplicate group(s)`,
    },
    leads: {
      title: "Leads",
      sub:
        `${records.length} stored · ${leadCount} USA/UK` +
        (countryBreakdown ? ` · ${countryBreakdown}` : ""),
    },
    activity: {
      title: "Activity",
      sub: `${logs.length} event${logs.length === 1 ? "" : "s"}`,
    },
    settings: { title: "Settings", sub: txt(paths?.data_dir) },
  };
  const head = headers[view];

  return (
    <div className="shell">
      <aside className="rail">
        <div className="brand">
          <span className="brand-mark">A</span>
          <span className="brand-name">AuthorLeads</span>
        </div>

        <nav className="nav">
          <button
            className={`nav-item ${view === "leads" ? "on" : ""}`}
            onClick={() => setView("leads")}
          >
            <span className="nav-mark" />
            Leads
            <span className="nav-count">{records.length}</span>
          </button>
          <button
            className={`nav-item ${view === "review" ? "on" : ""}`}
            onClick={() => setView("review")}
          >
            <span className="nav-mark" />
            Review
            <span
              className={`nav-count${reviewItems.length + duplicateGroupsAll.length > 0 ? " bad" : ""}`}
            >
              {reviewItems.length + duplicateGroupsAll.length}
            </span>
          </button>
          <button
            className={`nav-item ${view === "activity" ? "on" : ""}`}
            onClick={() => setView("activity")}
          >
            <span className="nav-mark" />
            Activity
            <span
              className={`nav-count${logs.some((l) => l.level === "error") ? " bad" : ""}`}
            >
              {logs.length}
            </span>
          </button>
          <button
            className={`nav-item ${view === "settings" ? "on" : ""}`}
            onClick={() => setView("settings")}
          >
            <span className="nav-mark" />
            Settings
          </button>
        </nav>

        <div className="rail-foot">
          <span className={`chip ${llmTone}`} title={llmTitle}>
            <span className="dot" />
            LLM · {llmLabel}
          </span>
          <span className={`chip ${runTone}`}>
            <span className="dot" />
            {runState}
          </span>
          <span className="chip" title="Delay between requests">
            delay {settings.delay}s
          </span>
          <span className="chip" title="Target countries">
            {settings.countries.join(" · ") || "no countries"}
          </span>
          <span className="chip" title="Concurrency and profile cap">
            ×{settings.concurrency}
            {settings.limit ? ` · limit ${settings.limit}` : ""}
          </span>
          <button
            className="btn btn-ghost btn-sm"
            onClick={() => setTheme((t) => (t === "dark" ? "light" : "dark"))}
            title="Toggle light/dark mode"
          >
            {theme === "dark" ? "Light mode" : "Dark mode"}
          </button>
        </div>
      </aside>

      <main className="main">
        <header className="viewbar">
          <h1>{head.title}</h1>
          <span className="viewsub" title={head.sub}>
            {head.sub}
          </span>
          <div className="spacer" />
          {view !== "settings" && (
            <Controls
              state={runState}
              busy={busy}
              enriching={enrichScope}
              missingCount={missingCount}
              hasWebsiteCount={hasWebsiteCount}
              allAuthorCount={records.length}
              errorCount={stats?.errors ?? 0}
              noContactCount={noContactCount}
              onRetryErrors={() => void doRetry("errors")}
              onRetryNoContact={() => void doRetry("no_contact")}
              onToggleSetting={(key, val) =>
                setSettings((prev) => ({ ...prev, [key]: val }))
              }
              onStart={() => void start(false)}
              onRescrapeMissing={() => void start(true)}
              onEnrich={() => void doEnrich()}
              onEnrichAll={() => void doEnrichAll()}
              onPause={() => act(shell.pause, "pause")}
              onResume={() => act(shell.resume, "resume")}
              onStop={() => act(shell.stop, "stop")}
              onReset={() => void doReset()}
              onExportCsv={doExportCsv}
              onExportXlsx={doExportXlsx}
              settings={settings}
            />
          )}
        </header>

        {view === "leads" && (
          <div className="view-body">
            {missingCount > 0 && (
              <div className="notice warn">
                <span>{missingCount} author(s) were skipped or are missing.</span>
                <div className="spacer" />
                <button
                  className="btn btn-sm"
                  onClick={() => void start(true)}
                  disabled={runState === "running" || runState === "paused" || isEnriching}
                >
                  Re-scrape missing
                </button>
              </div>
            )}

            {fatal && (
              <div className="notice err">
                <strong>Sidecar failed to start</strong>
                <span>{txt(fatal)}</span>
                <span className="faint">
                  Check the Activity log. Set AUTHORLEADS_PYTHON if Python is
                  installed elsewhere.
                </span>
              </div>
            )}

            <StatsBar stats={stats} progress={progress} />

            <ResultsTable
              columns={columns}
              rows={visible}
              total={records.length}
              leadCount={leadCount}
              search={search}
              onSearch={setSearch}
              country={country}
              onCountry={setCountry}
              reviewStatus={reviewStatus}
              onReviewStatus={setReviewStatus}
              needsBookLookup={needsBookLookup}
              onNeedsBookLookup={setNeedsBookLookup}
              missingContact={missingContact}
              onMissingContact={setMissingContact}
              needsAttention={needsAttention}
              onNeedsAttention={setNeedsAttention}
              savedFilters={savedFilters.map((item) => item.name)}
              onSaveFilter={saveFilter}
              onLoadFilter={loadFilter}
              onDeleteFilter={(name) =>
                setSavedFilters((current) => current.filter((item) => item.name !== name))
              }
              duplicateMatches={duplicateMatches}
              leadsOnly={leadsOnly}
              onLeadsOnly={setLeadsOnly}
              onUpdateAuthor={handleUpdateAuthor}
              onSearchWebsite={searchWebsite}
              onOpenUrl={(url, title) => void openUrl(url, title)}
              websiteSearchEnabled={settings.website_search_enabled}
              onExportCsv={doExportCsv}
              onExportXlsx={doExportXlsx}
              onExportFilteredCsv={() => void doExportCsv(visible.map((r) => r.source_url))}
              onExportFilteredXlsx={() => void doExportXlsx(visible.map((r) => r.source_url))}
              running={runState === "running" || runState === "paused" || isEnriching}
            />
          </div>
        )}

        {view === "review" && (
          <div className="view-body">
            <ReviewPanel
              items={reviewItems}
              duplicates={duplicateGroupsAll}
              loading={reviewLoading}
              busy={busy || runState === "running" || runState === "paused"}
              onOpenUrl={(url, title) => void openUrl(url, title)}
              onResolve={(sourceUrl) => void handleReviewResolve(sourceUrl)}
              onMerge={(keep, drop) => void handleMerge(keep, drop)}
            />
          </div>
        )}

        {view === "activity" && (
          <div className="view-body">
            <div className="log-tools">
              <span className="muted">
                {logs.length} event{logs.length === 1 ? "" : "s"}
              </span>
              <div className="spacer" />
              <span className="count mono">{txt(paths?.data_dir)}</span>
            </div>
            <div className="log-scroll">
              {logs.length === 0 ? (
                <div className="muted">No activity yet.</div>
              ) : (
                logs.map((l, i) => (
                  <div key={i} className={`log-line ${l.level}`}>
                    <span className="lvl">{l.level}</span>
                    <span>{txt(l.message)}</span>
                  </div>
                ))
              )}
              <div ref={logEnd} />
            </div>
          </div>
        )}

        {view === "settings" && (
          <div className="view-body">
            <div className="scroll-area">
              <SettingsPanel
                settings={settings}
                onChange={setSettings}
                disabled={runState === "running" || runState === "paused"}
                paths={paths}
              />
            </div>
          </div>
        )}
      </main>

      {toast && <div className={`toast ${toast.kind}`}>{toast.msg}</div>}
    </div>
  );
}
