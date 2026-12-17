import { useState } from "react";
import type { ReviewItem } from "../types";
import type { DuplicateGroup } from "../dupes";
import { txt } from "../text";

interface Props {
  items: ReviewItem[];
  duplicates: DuplicateGroup[];
  loading: boolean;
  busy: boolean;
  onOpenUrl: (url: string, title: string) => void;
  onResolve: (sourceUrl: string) => void;
  onMerge: (keep: string, drop: string) => void;
}

export function ReviewPanel({
  items,
  duplicates,
  loading,
  busy,
  onOpenUrl,
  onResolve,
  onMerge,
}: Props) {
  const [confirmMerge, setConfirmMerge] = useState<string | null>(null);

  return (
    <div className="scroll-area review-panel">
      <section className="review-section">
        <header className="review-head">
          <h2>Needs review</h2>
          <span className="muted">
            {loading ? "loading…" : `${items.length} item${items.length === 1 ? "" : "s"}`}
          </span>
        </header>

        {items.length === 0 ? (
          <div className="empty">
            <div className="empty-title">Nothing needs review</div>
            <div>
              Records with an unclear country are listed here. Check the profile, then
              mark it done.
            </div>
          </div>
        ) : (
          <ul className="review-list">
            {items.map((item) => (
              <li className="review-item" key={item.source_url}>
                <div className="review-main">
                  <strong>{txt(item.name) || txt(item.handle) || "(no name)"}</strong>
                  <button
                    className="link-button"
                    onClick={() =>
                      onOpenUrl(
                        item.source_url,
                        item.name ? `${item.name} — allauthor.com` : "Author profile",
                      )
                    }
                  >
                    open profile
                  </button>
                </div>
                <div className="review-meta">
                  <span className="tag">{item.reason.replaceAll("_", " ")}</span>
                  {item.country && <span className="tag">{item.country}</span>}
                  {item.book_title && <span className="muted">{item.book_title}</span>}
                </div>
                {item.detail && <p className="review-detail">{txt(item.detail)}</p>}
                <div className="review-actions">
                  <button
                    className="btn btn-sm"
                    disabled={busy}
                    onClick={() => onResolve(item.source_url)}
                  >
                    Mark done
                  </button>
                </div>
              </li>
            ))}
          </ul>
        )}
      </section>

      <section className="review-section">
        <header className="review-head">
          <h2>Possible duplicates</h2>
          <span className="muted">
            {duplicates.length} group{duplicates.length === 1 ? "" : "s"}
          </span>
        </header>

        {duplicates.length === 0 ? (
          <div className="empty">
            <div className="empty-title">No duplicates found</div>
            <div>Records match on name and book title, email, or phone.</div>
          </div>
        ) : (
          <ul className="review-list">
            {duplicates.map((group) => (
              <li className="review-item" key={group.key}>
                <div className="review-main">
                  <strong>{group.label}</strong>
                  <span className="muted">{group.records.length} records</span>
                </div>
                <div className="dupe-rows">
                  {group.records.map((record) => (
                    <div className="dupe-row" key={record.source_url}>
                      <button
                        className="link-button"
                        onClick={() =>
                          onOpenUrl(record.source_url, `${group.label} — allauthor.com`)}
                        >
                        {record.handle ? `/author/${record.handle}/` : record.source_url}
                      </button>
                      <span className="muted">
                        {[txt(record.email), txt(record.contact), txt(record.country)]
                          .filter(Boolean)
                          .join(" · ") || "no contact"}
                      </span>
                    </div>
                  ))}
                </div>
                <div className="review-actions">
                  <button
                    className="btn btn-sm"
                    disabled={busy || group.records.length < 2}
                    onClick={() =>
                      setConfirmMerge(
                        confirmMerge === group.key ? null : group.key,
                      )
                    }
                  >
                    Merge into the first
                  </button>
                  {confirmMerge === group.key && (
                    <>
                      <button
                        className="btn btn-sm btn-primary"
                        disabled={busy}
                        onClick={() => {
                          const keep = group.records[0].source_url;
                          for (const record of group.records.slice(1)) {
                            onMerge(keep, record.source_url);
                          }
                          setConfirmMerge(null);
                        }}
                      >
                        Confirm merge
                      </button>
                      <button
                        className="btn btn-sm btn-ghost"
                        onClick={() => setConfirmMerge(null)}
                      >
                        Cancel
                      </button>
                    </>
                  )}
                </div>
                <div className="muted">
                  Empty fields are filled from the other rows. The other rows are removed.
                </div>
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}
