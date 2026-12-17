import { useEffect, useRef, useState } from "react";
import type { RunSettings, RunState } from "../types";

interface Props {
  state: RunState;
  busy: boolean;
  enriching: "all" | "contacts" | null;
  settings: RunSettings;
  missingCount: number;
  hasWebsiteCount: number;
  allAuthorCount: number;
  errorCount: number;
  noContactCount: number;
  onToggleSetting: (
    key: "scrape_personal_websites" | "browser_fallback" | "website_search_enabled" | "web_search_enabled" | "llm_enabled",
    val: boolean,
  ) => void;
  onStart: () => void;
  onRescrapeMissing: () => void;
  onRetryErrors: () => void;
  onRetryNoContact: () => void;
  onEnrich: () => void;
  onEnrichAll: () => void;
  onPause: () => void;
  onResume: () => void;
  onStop: () => void;
  onReset: () => void;
  onExportCsv: () => void;
  onExportXlsx: () => void;
}

export function Controls({
  state,
  busy,
  enriching,
  settings,
  missingCount,
  hasWebsiteCount,
  allAuthorCount,
  errorCount,
  noContactCount,
  onToggleSetting,
  onStart,
  onRescrapeMissing,
  onRetryErrors,
  onRetryNoContact,
  onEnrich,
  onEnrichAll,
  onPause,
  onResume,
  onStop,
  onReset,
  onExportCsv,
  onExportXlsx,
}: Props) {
  const [menu, setMenu] = useState(false);
  const anchor = useRef<HTMLDivElement>(null);

  // Dismiss the overflow menu on an outside click.
  useEffect(() => {
    if (!menu) return;
    const onDown = (e: MouseEvent) => {
      if (anchor.current && !anchor.current.contains(e.target as Node)) {
        setMenu(false);
      }
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [menu]);

  const active = state === "running" || state === "paused";
  const canStart = !active && !busy && state !== "starting";
  const canStop = active || state === "stopping";
  const locked = active || busy;

  const pick = (fn: () => void) => () => {
    setMenu(false);
    fn();
  };

  const toggle = (
    key: "scrape_personal_websites" | "browser_fallback" | "website_search_enabled" | "web_search_enabled" | "llm_enabled",
    on: boolean,
  ) => (
    <button
      className="menu-item"
      disabled={locked}
      onClick={() => onToggleSetting(key, !on)}
    >
      {key === "scrape_personal_websites" && "Personal websites"}
      {key === "browser_fallback" && "Browser fallback"}
      {key === "website_search_enabled" && "Website search"}
      {key === "web_search_enabled" && "Web search for contacts"}
      {key === "llm_enabled" && "Local LLM"}
      <span className="nav-count">{on ? "on" : "off"}</span>
    </button>
  );

  return (
    <div className="run-actions">
      <button
        className="btn btn-primary"
        onClick={onStart}
        disabled={!canStart}
        title="Begin or restart scraping"
      >
        {active ? "Restart" : "Start"}
      </button>

      {state === "running" && (
        <button
          className="btn"
          onClick={onPause}
          disabled={busy}
          title="Stop issuing new requests after the current one"
        >
          Pause
        </button>
      )}

      {state === "paused" && (
        <button className="btn" onClick={onResume} disabled={busy} title="Continue">
          Resume
        </button>
      )}

      {canStop && (
        <button
          className="btn btn-danger"
          onClick={onStop}
          disabled={busy}
          title="Stop — everything scraped so far is kept"
        >
          {state === "stopping" ? "Stopping…" : "Stop"}
        </button>
      )}

      <div className="anchor" ref={anchor}>
        <button
          className="btn"
          onClick={() => setMenu((v) => !v)}
          aria-expanded={menu}
          title="More actions"
        >
          ⋯
        </button>

        {menu && (
          <div className="pop">
            {missingCount > 0 && (
              <button
                className="menu-item"
                onClick={pick(onRescrapeMissing)}
                disabled={!canStart}
              >
                Re-scrape missing
                <span className="nav-count">{missingCount}</span>
              </button>
            )}

            {errorCount > 0 && (
              <button
                className="menu-item"
                onClick={pick(onRetryErrors)}
                disabled={!canStart}
                title="Fetch only the profiles that failed, not the whole list"
              >
                Retry failed downloads
                <span className="nav-count">{errorCount}</span>
              </button>
            )}

            {noContactCount > 0 && (
              <button
                className="menu-item"
                onClick={pick(onRetryNoContact)}
                disabled={!canStart}
                title="Fetch only the leads that still have no contact"
              >
                Retry leads without contact
                <span className="nav-count">{noContactCount}</span>
              </button>
            )}

            {hasWebsiteCount > 0 && (
              <button
                className="menu-item"
                onClick={pick(onEnrich)}
                disabled={locked}
              >
                {enriching === "contacts" ? "Enriching…" : "Enrich contacts"}
                <span className="nav-count">{hasWebsiteCount}</span>
              </button>
            )}

            {allAuthorCount > 0 && (
              <button
                className="menu-item"
                onClick={pick(onEnrichAll)}
                disabled={locked}
              >
                {enriching === "all" ? "Enriching all…" : "Enrich all authors"}
                <span className="nav-count">{allAuthorCount}</span>
              </button>
            )}

            <div className="pop-sep" />

            {toggle("scrape_personal_websites", settings.scrape_personal_websites)}
            {toggle("browser_fallback", settings.browser_fallback)}
            {toggle("website_search_enabled", settings.website_search_enabled)}
            {toggle("web_search_enabled", settings.web_search_enabled)}
            {toggle("llm_enabled", settings.llm_enabled)}

            <div className="pop-sep" />

            <button className="menu-item" onClick={pick(onExportCsv)}>
              Export CSV
            </button>
            <button className="menu-item" onClick={pick(onExportXlsx)}>
              Export XLSX
            </button>

            <div className="pop-sep" />

            <button
              className="menu-item danger"
              onClick={pick(onReset)}
              disabled={locked}
            >
              Reset data &amp; cache
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
