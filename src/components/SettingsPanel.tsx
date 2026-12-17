import type { Paths, RunSettings } from "../types";

interface Props {
  settings: RunSettings;
  onChange: (s: RunSettings) => void;
  disabled: boolean;
  paths: Paths | null;
}

const ROBOTS_DELAY = 500;

export function SettingsPanel({ settings, onChange, disabled, paths }: Props) {
  const set = <K extends keyof RunSettings>(k: K, v: RunSettings[K]) =>
    onChange({ ...settings, [k]: v });

  const num = (v: string): number => {
    const n = Number(v);
    return Number.isFinite(n) ? n : 0;
  };

  const toggleCountry = (c: string, on: boolean) => {
    const next = on
      ? [...settings.countries, c]
      : settings.countries.filter((x) => x !== c);
    set("countries", next);
  };

  const belowRobots = settings.delay > 0 && settings.delay < ROBOTS_DELAY;
  const zeroDelay = settings.delay === 0;

  return (
    <div className="form">
      {disabled && (
        <div className="notice warn" style={{ margin: "0 0 16px" }}>
          Settings are locked while a run is active.
        </div>
      )}

      {zeroDelay && (
        <div className="notice err" style={{ margin: "0 0 16px" }}>
          <strong>Delay is 0.</strong>
          <span>
            This ignores the site&apos;s <code>Crawl-Delay: {ROBOTS_DELAY}</code>{" "}
            and will hammer it. Use only for local testing.
          </span>
        </div>
      )}

      {belowRobots && (
        <div className="notice warn" style={{ margin: "0 0 16px" }}>
          Below the site&apos;s <code>Crawl-Delay: {ROBOTS_DELAY}</code>. The
          default honours it; lower values raise rate-limit and ToS risk.
        </div>
      )}

      <section className="form-section">
        <h2>Pacing</h2>
        <p>How fast profiles are fetched.</p>

        <div className="row2">
          <div className="field">
            <label htmlFor="delay">Delay between requests (s)</label>
            <input
              id="delay"
              type="number"
              min={0}
              step={0.5}
              value={settings.delay}
              disabled={disabled}
              onChange={(e) => set("delay", num(e.target.value))}
            />
            <div className="hint">Default 3.5s ±43%. 0 is testing only.</div>
          </div>

          <div className="field">
            <label htmlFor="jitter">Jitter (± fraction)</label>
            <input
              id="jitter"
              type="number"
              min={0}
              max={0.9}
              step={0.05}
              value={settings.jitter}
              disabled={disabled}
              onChange={(e) => set("jitter", num(e.target.value))}
            />
            <div className="hint">0.1 = ±10%, less robotic timing.</div>
          </div>
        </div>

        <div className="row2">
          <div className="field">
            <label htmlFor="conc">Concurrency</label>
            <select
              id="conc"
              value={settings.concurrency}
              disabled={disabled}
              onChange={(e) => set("concurrency", Number(e.target.value))}
            >
              <option value={1}>1 (recommended)</option>
              <option value={2}>2 (max allowed)</option>
            </select>
          </div>

          <div className="field">
            <label htmlFor="timeout">Timeout (s)</label>
            <input
              id="timeout"
              type="number"
              min={5}
              max={120}
              value={settings.timeout}
              disabled={disabled}
              onChange={(e) => set("timeout", num(e.target.value))}
            />
          </div>
        </div>

        <div className="row2">
          <div className="field">
            <label htmlFor="retries">Retries</label>
            <input
              id="retries"
              type="number"
              min={0}
              max={10}
              value={settings.retries}
              disabled={disabled}
              onChange={(e) => set("retries", num(e.target.value))}
            />
          </div>

          <div className="field">
            <label htmlFor="limit">Profile cap this run</label>
            <input
              id="limit"
              type="number"
              min={1}
              placeholder="no limit"
              value={settings.limit ?? ""}
              disabled={disabled}
              onChange={(e) =>
                set("limit", e.target.value === "" ? null : num(e.target.value))
              }
            />
          </div>
        </div>
      </section>

      <section className="form-section">
        <h2>Targets</h2>
        <p>Only authors in these countries become leads.</p>
        <div className="checks">
          {["USA", "UK"].map((c) => (
            <label key={c} className="check">
              <input
                type="checkbox"
                checked={settings.countries.includes(c)}
                disabled={disabled}
                onChange={(e) => toggleCountry(c, e.target.checked)}
              />
              {c}
            </label>
          ))}
        </div>
      </section>

      <section className="form-section">
        <h2>Enrichment</h2>
        <p>Where contact details come from.</p>
        <div className="checks">
          <label className="check">
            <input
              type="checkbox"
              checked={settings.scrape_personal_websites}
              disabled={disabled}
              onChange={(e) => set("scrape_personal_websites", e.target.checked)}
            />
            <span>
              Fetch the author&apos;s own website
              <span className="check-hint">
                Homepage and contact page for mailto:/tel: only.
              </span>
            </span>
          </label>

          <label className="check">
            <input
              type="checkbox"
              checked={settings.browser_fallback}
              disabled={disabled}
              onChange={(e) => set("browser_fallback", e.target.checked)}
            />
            <span>
              Headless browser fallback
              <span className="check-hint">
                Chrome via CDP for JS-heavy or blocked sites.
              </span>
            </span>
          </label>

          <label className="check">
            <input
              type="checkbox"
              checked={settings.website_search_enabled}
              disabled={disabled}
              onChange={(e) => set("website_search_enabled", e.target.checked)}
            />
            <span>
              Website discovery
              <span className="check-hint">
                Public search, verified against the author&apos;s known details.
              </span>
            </span>
          </label>

          <label className="check">
            <input
              type="checkbox"
              checked={settings.web_search_enabled}
              disabled={disabled}
              onChange={(e) => set("web_search_enabled", e.target.checked)}
            />
            <span>
              Web search for contacts
              <span className="check-hint">
                Search the open web for public emails, phones and site links.
              </span>
            </span>
          </label>

          <label className="check">
            <input
              type="checkbox"
              checked={settings.llm_enabled}
              disabled={disabled}
              onChange={(e) => set("llm_enabled", e.target.checked)}
            />
            <span>
              Local LLM (llama.cpp)
              <span className="check-hint">Extraction and verification.</span>
            </span>
          </label>
        </div>

        <div className="row2" style={{ marginTop: 16 }}>
          <div className="field">
            <label htmlFor="llm-url">llama-server URL</label>
            <input
              id="llm-url"
              type="text"
              value={settings.llm_url}
              disabled={disabled || !settings.llm_enabled}
              onChange={(e) => set("llm_url", e.target.value)}
            />
          </div>

          <div className="field">
            <label htmlFor="llm-model">Model (System 2)</label>
            <input
              id="llm-model"
              type="text"
              value={settings.llm_model}
              disabled={disabled || !settings.llm_enabled}
              onChange={(e) => set("llm_model", e.target.value)}
            />
          </div>
        </div>
        <div className="hint">
          One llama.cpp router serves both LFM2 models; this is the capable
          (System 2) id.
        </div>
      </section>

      <section className="form-section">
        <h2>Files</h2>
        <p>Raw HTML is cached, so no profile is ever fetched twice.</p>
        <div className="hint mono" style={{ wordBreak: "break-all" }}>
          <div>db · {paths?.db ?? "—"}</div>
          <div>csv · {paths?.csv ?? "—"}</div>
          <div>cache · {paths?.cache ?? "—"}</div>
        </div>
      </section>
    </div>
  );
}
