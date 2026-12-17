import type { Progress, Stats } from "../types";
import { txt } from "../text";

interface Props {
  stats: Stats | null;
  progress: Progress | null;
}

function Metric({
  label,
  value,
  tone,
  sub,
}: {
  label: string;
  value: string | number;
  tone?: "accent" | "bad";
  sub?: string;
}) {
  return (
    <div className="metric">
      <div className="metric-label">{label}</div>
      <div className={`metric-value ${tone ?? ""}`}>{txt(value)}</div>
      {sub && <div className="metric-sub">{sub}</div>}
    </div>
  );
}

export function StatsBar({ stats, progress }: Props) {
  const live = progress !== null;

  const pages = stats?.profiles_scraped ?? 0;
  const leads = stats?.leads_found ?? 0;
  const errors = progress?.errors ?? stats?.errors ?? 0;
  const cached = progress?.cached ?? 0;
  const skipped = progress?.skipped ?? 0;
  const fetched = stats?.fetch_attempts ?? 0;

  const done = progress?.handles_done ?? 0;
  const total = progress?.handles_total ?? 0;
  const pct = total > 0 ? Math.min(100, (done / total) * 100) : 0;
  const indeterminate = live && total <= 1;

  return (
    <>
      <div className="metrics">
        <Metric
          label="Profiles scraped"
          value={live ? pages + (progress?.pages ?? 0) : pages}
          sub={live ? `+${progress?.pages ?? 0} this run` : "all time"}
        />
        <Metric
          label="USA/UK Leads"
          value={live ? leads + (progress?.leads ?? 0) : leads}
          tone="accent"
          sub="authors in USA & UK"
        />
        <Metric
          label="Errors"
          value={errors}
          tone={errors > 0 ? "bad" : undefined}
          sub={`${fetched} fetch attempts`}
        />
        <Metric label="From cache" value={cached} sub={`${skipped} already stored`} />
      </div>

      {live && (
        <div className="progress">
          <div className="progress-bar">
            <div
              className={`progress-fill${indeterminate ? " indeterminate" : ""}`}
              style={{ width: `${indeterminate ? 100 : pct}%` }}
            />
          </div>
          <div className="progress-meta">
            <span className="progress-phase">
              {progress?.current_phase || "Working"}
            </span>
            {progress?.current_name && (
              <span className="progress-now">{progress.current_name}</span>
            )}
            <div className="spacer" />
            <span className="muted">
              {total > 1
                ? `${done} / ${total} · ${pct.toFixed(0)}%`
                : `${done} done`}
            </span>
          </div>
          {progress?.current_message && (
            <div className="progress-url">{txt(progress.current_message)}</div>
          )}
          {progress?.current_url && (
            <div className="progress-url">{progress.current_url}</div>
          )}
        </div>
      )}
    </>
  );
}
