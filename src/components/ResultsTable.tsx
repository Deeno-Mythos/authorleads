import { useEffect, useRef, useState } from "react";
import type { AuthorRecord, ColumnDef } from "../types";
import { byScoreDesc, leadScore } from "../score";

interface EvidenceCheck {
  status?: string;
  source_url?: string;
  method?: string;
  value?: string;
  excerpt?: string;
  error?: string;
}

interface EvidenceDetail {
  status?: string;
  checks?: EvidenceCheck[];
}

const EVIDENCE_FIELDS = ["website_url", "email", "phone", "contact", "state_region"];

type ProfileKind = "facebook" | "instagram" | "x" | "linkedin" | "link";

// Simple 24x24 icon paths: Facebook, Instagram, X, LinkedIn, generic link.
const PROFILE_PATHS: Record<ProfileKind, string> = {
  facebook:
    "M9.101 23.691v-7.98H6.627v-3.667h2.474v-1.58c0-4.085 1.848-5.978 5.858-5.978.401 0 .955.042 1.468.103a8.68 8.68 0 0 1 1.141.195v3.325a8.623 8.623 0 0 0-.653-.036 26.805 26.805 0 0 0-.733-.009c-.707 0-1.259.096-1.675.309a1.686 1.686 0 0 0-.679.622c-.258.42-.374.995-.374 1.752v1.297h3.919l-.386 2.103-.287 1.564h-3.246v8.245C19.396 23.238 24 18.179 24 12.044c0-6.627-5.373-12-12-12s-12 5.373-12 12c0 5.628 3.874 10.35 9.101 11.647Z",
  instagram:
    "M12 0C8.74 0 8.333.015 7.053.072 5.775.132 4.905.333 4.14.63c-.789.306-1.459.717-2.126 1.384S.935 3.35.63 4.14C.333 4.905.131 5.775.072 7.053.012 8.333 0 8.74 0 12s.015 3.667.072 4.947c.06 1.277.261 2.148.558 2.913.306.788.717 1.459 1.384 2.126.667.666 1.336 1.079 2.126 1.384.766.296 1.636.499 2.913.558C8.333 23.988 8.74 24 12 24s3.667-.015 4.947-.072c1.277-.06 2.148-.262 2.913-.558.788-.306 1.459-.718 2.126-1.384.666-.667 1.079-1.335 1.384-2.126.296-.765.499-1.636.558-2.913.06-1.28.072-1.687.072-4.947s-.015-3.667-.072-4.947c-.06-1.277-.262-2.149-.558-2.913-.306-.789-.718-1.459-1.384-2.126C21.319 1.347 20.651.935 19.86.63c-.765-.297-1.636-.499-2.913-.558C15.667.012 15.26 0 12 0Zm0 2.16c3.203 0 3.585.016 4.85.071 1.17.055 1.805.249 2.227.415.562.217.96.477 1.382.896.419.42.679.819.896 1.381.164.422.36 1.057.413 2.227.057 1.266.07 1.646.07 4.85s-.015 3.585-.074 4.85c-.061 1.17-.256 1.805-.421 2.227-.224.562-.479.96-.899 1.382-.419.419-.824.679-1.38.896-.42.164-1.065.36-2.235.413-1.274.057-1.649.07-4.859.07-3.211 0-3.586-.015-4.859-.074-1.171-.061-1.816-.256-2.236-.421-.569-.224-.96-.479-1.379-.899-.421-.419-.69-.824-.9-1.38-.165-.42-.359-1.065-.42-2.235-.045-1.26-.061-1.649-.061-4.844 0-3.196.016-3.586.061-4.861.061-1.17.255-1.814.42-2.234.21-.57.479-.96.9-1.381.419-.419.81-.689 1.379-.898.42-.166 1.051-.361 2.221-.421 1.275-.045 1.65-.06 4.859-.06l.045.03Zm0 3.678a6.162 6.162 0 1 0 0 12.324 6.162 6.162 0 0 0 0-12.324ZM12 16c-2.21 0-4-1.79-4-4s1.79-4 4-4 4 1.79 4 4-1.79 4-4 4Zm7.846-10.405a1.441 1.441 0 0 1-2.88 0 1.44 1.44 0 0 1 2.88 0Z",
  x: "M18.901 1.153h3.68l-8.04 9.19L24 22.846h-7.406l-5.8-7.584-6.638 7.584H.474l8.6-9.83L0 1.154h7.594l5.243 6.932ZM17.61 20.644h2.039L6.486 3.24H4.298Z",
  linkedin:
    "M20.447 20.452h-3.554v-5.569c0-1.328-.027-3.037-1.852-3.037-1.853 0-2.136 1.445-2.136 2.939v5.667H9.351V9h3.414v1.561h.046c.477-.9 1.637-1.85 3.37-1.85 3.601 0 4.267 2.37 4.267 5.455v6.286zM5.337 7.433a2.062 2.062 0 0 1-2.063-2.065 2.064 2.064 0 1 1 2.063 2.065zm1.782 13.019H3.555V9h3.564v11.452zM22.225 0H1.771C.792 0 0 .774 0 1.729v20.542C0 23.227.792 24 1.771 24h20.451C23.2 24 24 23.227 24 22.271V1.729C24 .774 23.2 0 22.225 0z",
  link: "M10.59 13.41a1 1 0 0 1 0-1.41l2.83-2.83a3 3 0 0 1 4.24 4.24l-1.41 1.41a1 1 0 0 1-1.41-1.41l1.41-1.41a1 1 0 0 0-1.41-1.41l-2.83 2.83a1 1 0 0 1-1.42 0Zm2.83-2.83a1 1 0 0 1 0 1.41l-2.83 2.83a3 3 0 0 1-4.24-4.24l1.41-1.41a1 1 0 1 1 1.41 1.41l-1.41 1.41a1 1 0 0 0 1.41 1.41l2.83-2.83a1 1 0 0 1 1.42 0Z",
};

const PROFILE_LABELS: Record<ProfileKind, string> = {
  facebook: "Facebook",
  instagram: "Instagram",
  x: "X",
  linkedin: "LinkedIn",
  link: "Profile",
};

function profileKind(url: string): ProfileKind {
  const u = url.toLowerCase();
  if (u.includes("facebook.com") || u.includes("/fb/")) return "facebook";
  if (u.includes("instagram.com") || u.includes("/insta/")) return "instagram";
  if (u.includes("twitter.com") || u.includes("//x.com") || u.includes("/tw/")) return "x";
  if (u.includes("linkedin.com") || u.includes("/ln/")) return "linkedin";
  return "link";
}

function ProfileLinks({
  urls,
  name,
  onOpen,
}: {
  urls: string[];
  name: string | null;
  onOpen: (url: string, title: string) => void;
}) {
  return (
    <div className="profile-links">
      {urls.map((u) => {
        const kind = profileKind(u);
        return (
          <a
            key={u}
            href={u}
            className={`profile-link ${kind}`}
            target="_blank"
            rel="noreferrer noopener"
            title={u}
            aria-label={`${PROFILE_LABELS[kind]} — ${u}`}
            onClick={(e) => {
              e.preventDefault();
              e.stopPropagation();
              onOpen(u, name || "Web Profile");
            }}
          >
            <svg viewBox="0 0 24 24" width="14" height="14" aria-hidden="true" focusable="false">
              <path d={PROFILE_PATHS[kind]} fill="currentColor" />
            </svg>
          </a>
        );
      })}
    </div>
  );
}

function parseEvidence(raw: string | undefined): Record<string, EvidenceDetail> {
  try {
    const parsed: unknown = JSON.parse(raw || "{}");
    const evidence = parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed as Record<string, EvidenceDetail>
      : {};
    for (const field of EVIDENCE_FIELDS) {
      if (!evidence[field]) evidence[field] = { status: "not_checked", checks: [] };
    }
    return evidence;
  } catch {
    return Object.fromEntries(
      EVIDENCE_FIELDS.map((field) => [field, { status: "not_checked", checks: [] }]),
    );
  }
}

export const DEFAULT_COLUMNS: ColumnDef[] = [
  { key: "name", label: "Author Name", width: 26, editable: true },
  { key: "book_title", label: "Book Title", width: 38, editable: true },
  { key: "contact", label: "Contact", width: 28, editable: true },
  { key: "web_profiles", label: "Web_profiles", width: 44, editable: true },
  { key: "country", label: "Country", width: 12, editable: true },
  { key: "state_region", label: "State / Region", width: 20, editable: false },
  { key: "website_url", label: "Website URL", width: 38, editable: true },
  { key: "website_status", label: "Site status", width: 14, editable: false },
  { key: "field_evidence", label: "Evidence", width: 14, editable: false },
  { key: "source_url", label: "Source URL", width: 40, editable: false },
  { key: "scraped_at", label: "Scraped At", width: 24, editable: false },
];

interface Props {
  columns: ColumnDef[];
  rows: AuthorRecord[];
  total: number;
  leadCount: number;
  search: string;
  onSearch: (v: string) => void;
  country: string;
  onCountry: (v: string) => void;
  reviewStatus: string;
  onReviewStatus: (v: string) => void;
  needsBookLookup: boolean;
  onNeedsBookLookup: (v: boolean) => void;
  missingContact: boolean;
  onMissingContact: (v: boolean) => void;
  needsAttention: boolean;
  onNeedsAttention: (v: boolean) => void;
  savedFilters: string[];
  onSaveFilter: (name: string) => void;
  onLoadFilter: (name: string) => void;
  onDeleteFilter: (name: string) => void;
  duplicateMatches: Record<string, string[]>;
  leadsOnly: boolean;
  onLeadsOnly: (v: boolean) => void;
  onUpdateAuthor: (sourceUrl: string, updates: Record<string, unknown>) => Promise<void>;
  onSearchWebsite: (sourceUrl: string) => void;
  onOpenUrl: (url: string, title: string) => void;
  websiteSearchEnabled: boolean;
  onExportCsv: () => void;
  onExportXlsx: () => void;
  onExportFilteredCsv: () => void;
  onExportFilteredXlsx: () => void;
  running: boolean;
}

function parseEditedFields(raw: string | undefined): Set<string> {
  if (!raw) return new Set();
  try {
    const arr = JSON.parse(raw);
    return Array.isArray(arr) ? new Set(arr.map(String)) : new Set();
  } catch {
    return new Set();
  }
}

function shortDate(iso: string | null): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toISOString().slice(0, 16).replace("T", " ");
}

function cellDisplayValue(r: AuthorRecord, key: keyof AuthorRecord): string {
  const raw = r[key];
  if (raw === null || raw === undefined) return "";
  if (key === "scraped_at") return shortDate(String(raw));
  return String(raw);
}

export function ResultsTable({
  columns,
  rows,
  total,
  leadCount,
  search,
  onSearch,
  country,
  onCountry,
  reviewStatus,
  onReviewStatus,
  needsBookLookup,
  onNeedsBookLookup,
  missingContact,
  onMissingContact,
  needsAttention,
  onNeedsAttention,
  savedFilters,
  onSaveFilter,
  onLoadFilter,
  onDeleteFilter,
  duplicateMatches,
  leadsOnly,
  onLeadsOnly,
  onUpdateAuthor,
  onSearchWebsite,
  onOpenUrl,
  websiteSearchEnabled,
  onExportCsv,
  onExportXlsx,
  onExportFilteredCsv,
  onExportFilteredXlsx,
  running,
}: Props) {
  const [editing, setEditing] = useState<{
    sourceUrl: string;
    key: keyof AuthorRecord;
    value: string;
  } | null>(null);
  const [renderLimit, setRenderLimit] = useState(250);
  const [filterName, setFilterName] = useState("");
  const [selectedFilter, setSelectedFilter] = useState("");
  const [evidenceRecord, setEvidenceRecord] = useState<AuthorRecord | null>(null);
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [sortByScore, setSortByScore] = useState(false);
  const filterAnchor = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!filtersOpen) return;
    const onDown = (e: MouseEvent) => {
      if (filterAnchor.current && !filterAnchor.current.contains(e.target as Node)) {
        setFiltersOpen(false);
      }
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [filtersOpen]);

  const cols = columns.length > 0 ? columns : DEFAULT_COLUMNS;
  const sortedRows = sortByScore ? [...rows].sort(byScoreDesc) : rows;
  const displayedRows = sortedRows.slice(0, renderLimit);
  const filtered = rows.length !== total;

  const activeFilters = [
    country && { label: country, clear: () => onCountry("") },
    reviewStatus && { label: reviewStatus, clear: () => onReviewStatus("") },
    needsBookLookup && { label: "needs book", clear: () => onNeedsBookLookup(false) },
    missingContact && { label: "no contact", clear: () => onMissingContact(false) },
    needsAttention && { label: "needs attention", clear: () => onNeedsAttention(false) },
  ].filter(Boolean) as { label: string; clear: () => void }[];

  const beginEdit = (r: AuthorRecord, col: ColumnDef) => {
    if (!col.editable) return;
    const raw = r[col.key];
    setEditing({
      sourceUrl: r.source_url,
      key: col.key,
      value: raw === null || raw === undefined ? "" : String(raw),
    });
  };

  const commitEdit = async (r: AuthorRecord) => {
    if (!editing || editing.sourceUrl !== r.source_url) return;
    const { key, value } = editing;
    const prev = r[key] === null || r[key] === undefined ? "" : String(r[key]);
    setEditing(null);
    if (value.trim() !== prev.trim()) {
      await onUpdateAuthor(r.source_url, { [key]: value.trim() });
    }
  };

  const toggleReview = async (r: AuthorRecord) => {
    const next = r.review_status === "done" ? "pending" : "done";
    await onUpdateAuthor(r.source_url, { review_status: next });
  };

  const saveFilter = () => {
    const name = filterName.trim();
    if (!name) return;
    onSaveFilter(name);
    setSelectedFilter(name);
    setFilterName("");
    setFiltersOpen(false);
  };

  const applyFilter = (name: string) => {
    setSelectedFilter(name);
    if (name) onLoadFilter(name);
    setFiltersOpen(false);
  };

  return (
    <div className="datapanel">
      <div className="toolbar">
        <input
          className="search"
          placeholder="Search name, book, contact, url…"
          value={search}
          onChange={(e) => onSearch(e.target.value)}
        />

        <div className="seg">
          <button className={!leadsOnly ? "on" : ""} onClick={() => onLeadsOnly(false)}>
            All
          </button>
          <button className={leadsOnly ? "on" : ""} onClick={() => onLeadsOnly(true)}>
            Leads
          </button>
        </div>

        <select
          aria-label="Country"
          value={country}
          onChange={(e) => onCountry(e.target.value)}
        >
          <option value="">All countries</option>
          <option value="USA">USA</option>
          <option value="UK">UK</option>
          <option value="OTHER">Other</option>
          <option value="UNKNOWN">Unknown</option>
        </select>

        <select
          aria-label="Review status"
          value={reviewStatus}
          onChange={(e) => onReviewStatus(e.target.value)}
        >
          <option value="">All review</option>
          <option value="pending">Pending</option>
          <option value="done">Done</option>
        </select>

        <div className="anchor" ref={filterAnchor}>
          <button className="btn btn-sm" onClick={() => setFiltersOpen((v) => !v)}>
            Filters{activeFilters.length ? ` (${activeFilters.length})` : ""}
          </button>

          {filtersOpen && (
            <div className="pop" style={{ width: 300 }}>
              <button
                className="menu-item"
                onClick={() => onNeedsBookLookup(!needsBookLookup)}
              >
                Needs book lookup
                <span className="nav-count">{needsBookLookup ? "on" : "off"}</span>
              </button>
              <button
                className="menu-item"
                onClick={() => onMissingContact(!missingContact)}
              >
                Missing contact
                <span className="nav-count">{missingContact ? "on" : "off"}</span>
              </button>
              <button
                className="menu-item"
                onClick={() => onNeedsAttention(!needsAttention)}
              >
                Needs attention
                <span className="nav-count">{needsAttention ? "on" : "off"}</span>
              </button>

              <div className="pop-sep" />

              <select
                aria-label="Saved filters"
                style={{ width: "100%" }}
                value={selectedFilter}
                onChange={(e) => applyFilter(e.target.value)}
              >
                <option value="">Saved filters</option>
                {savedFilters.map((name) => (
                  <option key={name} value={name}>
                    {name}
                  </option>
                ))}
              </select>

              <div style={{ display: "flex", gap: 8, marginTop: 8 }}>
                <input
                  className="saved-filter-name"
                  style={{ flex: 1, width: "auto" }}
                  aria-label="Saved filter name"
                  placeholder="Filter name"
                  value={filterName}
                  onChange={(e) => setFilterName(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") saveFilter();
                  }}
                />
                <button className="btn btn-sm" onClick={saveFilter} disabled={!filterName.trim()}>
                  Save
                </button>
                {selectedFilter && (
                  <button
                    className="btn btn-sm btn-ghost"
                    onClick={() => {
                      onDeleteFilter(selectedFilter);
                      setSelectedFilter("");
                    }}
                    title={`Delete saved filter "${selectedFilter}"`}
                  >
                    Delete
                  </button>
                )}
              </div>
            </div>
          )}
        </div>

        <div className="spacer" />

        <span className="count">
          {rows.length} shown
          {rows.length !== total ? ` of ${total}` : ""}
          {leadCount > 0 ? ` · ${leadCount} leads` : ""}
        </span>

        <button
          className={`btn btn-sm${sortByScore ? " btn-primary" : ""}`}
          onClick={() => setSortByScore((v) => !v)}
          title="Sort rows by lead score, best first"
        >
          Best first
        </button>

        <button className="btn btn-sm" onClick={onExportCsv} disabled={leadCount === 0}>
          CSV
        </button>
        <button className="btn btn-sm" onClick={onExportXlsx} disabled={leadCount === 0}>
          XLSX
        </button>
        {filtered && rows.length > 0 && (
          <>
            <button
              className="btn btn-sm btn-primary"
              onClick={onExportFilteredCsv}
              title="Export only the rows shown by the current search and filters"
            >
              Filtered CSV
            </button>
            <button
              className="btn btn-sm"
              onClick={onExportFilteredXlsx}
              title="Export only the rows shown by the current search and filters"
            >
              Filtered XLSX
            </button>
          </>
        )}
      </div>

      {activeFilters.length > 0 && (
        <div className="filters-active">
          {activeFilters.map((f) => (
            <span className="pill" key={f.label}>
              {f.label}
              <button onClick={f.clear} title="Remove filter">
                ✕
              </button>
            </span>
          ))}
        </div>
      )}

      <div className="scroll">
        {rows.length === 0 ? (
          <div className="empty">
            <div className="empty-title">
              {running ? "Waiting for the first profile…" : "No results yet"}
            </div>
            <div>
              {total === 0
                ? "Press Start to begin scraping."
                : "Adjust the search or filters to see more."}
            </div>
          </div>
        ) : (
          <table>
            <thead>
              <tr>
                <th style={{ width: 42 }}>#</th>
                {cols.map((col) => (
                  <th key={String(col.key)} style={{ minWidth: col.width * 6 }}>
                    {col.label}
                  </th>
                ))}
                <th style={{ width: 72 }} title="Lead quality score">
                  Score
                </th>
                <th style={{ width: 150 }}>Status</th>
              </tr>
            </thead>
            <tbody>
              {displayedRows.map((r, i) => {
                const edited = parseEditedFields(r.edited_fields);
                return (
                  <tr key={r.source_url}>
                    <td className="num">{i + 1}</td>
                    {cols.map((col) => {
                      const isEditing =
                        editing?.sourceUrl === r.source_url &&
                        editing?.key === col.key;
                      const isEdited = edited.has(String(col.key));
                      const val = cellDisplayValue(r, col.key);

                      return (
                        <td
                          key={String(col.key)}
                          className={[
                            col.editable ? "cell-editable" : "",
                            isEdited ? "cell-edited" : "",
                            col.key === "source_url" || col.key === "scraped_at" || col.key === "phone"
                              ? "mono"
                              : "",
                          ]
                            .filter(Boolean)
                            .join(" ")}
                          title={
                            isEdited
                              ? "Manually edited — preserved on re-scrape"
                              : col.editable
                                ? "Click to edit"
                                : undefined
                          }
                          onClick={() => !isEditing && beginEdit(r, col)}
                        >
                          {isEditing ? (
                            <input
                              className="cell-input"
                              autoFocus
                              value={editing.value}
                              onChange={(e) =>
                                setEditing({
                                  ...editing,
                                  value: e.target.value,
                                })
                              }
                              onBlur={() => void commitEdit(r)}
                              onKeyDown={(e) => {
                                if (e.key === "Enter") {
                                  e.currentTarget.blur();
                                } else if (e.key === "Escape") {
                                  setEditing(null);
                                }
                              }}
                            />
                          ) : col.key === "field_evidence" ? (
                            <button
                              className="evidence-button"
                              onClick={(e) => {
                                e.stopPropagation();
                                setEvidenceRecord(r);
                              }}
                            >
                              Inspect
                            </button>
                          ) : col.key === "source_url" ? (
                            <a
                              href={r.source_url}
                              target="_blank"
                              rel="noreferrer noopener"
                              onClick={(e) => {
                                e.preventDefault();
                                e.stopPropagation();
                                onOpenUrl(
                                  r.source_url,
                                  r.name ? `${r.name} — allauthor.com` : "Author Profile",
                                );
                              }}
                            >
                              {r.handle ? `/author/${r.handle}/` : r.source_url}
                            </a>
                          ) : col.key === "website_url" && val ? (
                            <a
                              href={val}
                              target="_blank"
                              rel="noreferrer noopener"
                              onClick={(e) => {
                                e.preventDefault();
                                e.stopPropagation();
                                onOpenUrl(val, `${r.name || "Author"} — website`);
                              }}
                            >
                              {val}
                            </a>
                          ) : col.key === "website_url" && !val ? (
                            <div className="row-actions">
                              <button
                                className="btn btn-sm btn-ghost"
                                disabled={!websiteSearchEnabled || running}
                                title={
                                  websiteSearchEnabled
                                    ? "Open public search results for this author"
                                    : "Enable Website search in Settings first"
                                }
                                onClick={(e) => {
                                  e.stopPropagation();
                                  onSearchWebsite(r.source_url);
                                }}
                              >
                                Search web
                              </button>
                              <button
                                className="btn btn-sm btn-ghost"
                                disabled={running || !websiteSearchEnabled}
                                title="Paste a candidate URL; verified against the author's known details"
                                onClick={(e) => {
                                  e.stopPropagation();
                                  beginEdit(r, col);
                                }}
                              >
                                Add URL
                              </button>
                            </div>
                          ) : col.key === "country" ? (
                            <span className="tag">{val || "—"}</span>
                          ) : col.key === "website_status" ? (
                            val ? (
                              <span
                                className={`tag ${val}`}
                                title={`Author website is ${val}`}
                              >
                                {val}
                              </span>
                            ) : (
                              <span className="muted">—</span>
                            )
                          ) : col.key === "web_profiles" && val ? (
                            <ProfileLinks
                              urls={val.split(" | ")}
                              name={r.name}
                              onOpen={onOpenUrl}
                            />
                          ) : (
                            val || <span className="muted">—</span>
                          )}
                        </td>
                      );
                    })}
                    <td>
                      {(() => {
                        const scored = leadScore(r);
                        return (
                          <span
                            className={`score-badge ${scored.label}`}
                            title={scored.reasons.join(", ")}
                          >
                            {scored.score}
                          </span>
                        );
                      })()}
                    </td>
                    <td>
                      {duplicateMatches[r.source_url]?.length ? (
                        <span
                          className="duplicate-warning"
                          title={`Shared email or phone with: ${duplicateMatches[r.source_url].join(", ")}`}
                        >
                          Duplicate
                        </span>
                      ) : null}
                      <button
                        className={`status-pill ${r.review_status === "done" ? "done" : "pending"}`}
                        onClick={() => void toggleReview(r)}
                        title="Toggle review status"
                      >
                        {r.review_status === "done" ? "done" : "pending"}
                      </button>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        )}
        {rows.length > renderLimit && (
          <div className="more-row">
            <button className="btn btn-sm" onClick={() => setRenderLimit((n) => n + 250)}>
              Show more ({rows.length - renderLimit} remaining)
            </button>
          </div>
        )}
      </div>

      {evidenceRecord && (
        <div className="overlay" onClick={() => setEvidenceRecord(null)}>
          <section
            className="dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="evidence-title"
            onClick={(e) => e.stopPropagation()}
          >
            <header className="dialog-head">
              <div>
                <h2 id="evidence-title">
                  {evidenceRecord.name || evidenceRecord.handle || "Author"} — field evidence
                </h2>
                <div className="muted">{evidenceRecord.source_url}</div>
              </div>
              <button className="btn btn-ghost" onClick={() => setEvidenceRecord(null)}>
                Close
              </button>
            </header>
            <div className="dialog-body">
              {Object.entries(parseEvidence(evidenceRecord.field_evidence)).map(
                ([field, detail]) => (
                  <section className="evidence-field" key={field}>
                    <div className="evidence-field-head">
                      <strong>{field.replaceAll("_", " ")}</strong>
                      <span className={`evidence-status ${detail.status || "not_checked"}`}>
                        {(detail.status || "not_checked").replaceAll("_", " ")}
                      </span>
                    </div>
                    {(detail.checks || []).map((check, index) => (
                      <article
                        className="evidence-check"
                        key={`${check.source_url || "source"}-${index}`}
                      >
                        <div className="evidence-check-meta">
                          <span>
                            {check.method || "extraction"}
                            {check.value ? ` · ${check.value}` : ""}
                          </span>
                          {check.source_url && (
                            <button
                              className="evidence-source"
                              onClick={() =>
                                onOpenUrl(
                                  check.source_url!,
                                  `Evidence source — ${evidenceRecord.name || "Author"}`,
                                )
                              }
                            >
                              {check.source_url}
                            </button>
                          )}
                        </div>
                        {check.excerpt && <p>{check.excerpt}</p>}
                        {check.error && <p className="evidence-error">{check.error}</p>}
                      </article>
                    ))}
                  </section>
                ),
              )}
            </div>
          </section>
        </div>
      )}
    </div>
  );
}
