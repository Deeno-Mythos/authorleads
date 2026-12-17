//! Port of `authorleads/config.py` — the single source of truth for every
//! scraping limit, shared by the (former) CLI, the sidecar protocol and the
//! tests.
//!
//! `Settings` is deserialized straight from the JSON the frontend sends, so
//! unknown keys are ignored and missing keys fall back to the Python defaults
//! (`Settings.from_dict`'s `known = {f for f in cls.__dataclass_fields__}`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// robots.txt for allauthor.com sets `Crawl-Delay:500` for every bot.
/// This is NOT milliseconds: it is 500 seconds between requests.
pub const ROBOTS_CRAWL_DELAY_SECONDS: f64 = 500.0;

pub const DEFAULT_USER_AGENT: &str =
    "AuthorLeads/0.1.5 (research crawler; respects robots.txt Crawl-Delay)";

/// Hosts that are never a personal website (social, commerce, CDNs, etc.).
pub const NON_PERSONAL_HOSTS: &[&str] = &[
    // allauthor itself (incl. the auto-generated {handle}.allauthor.com)
    "allauthor.com",
    "media.allauthor.com",
    // social / professional networks
    "facebook.com",
    "fb.com",
    "twitter.com",
    "x.com",
    "t.co",
    "instagram.com",
    "linkedin.com",
    "pinterest.com",
    "tiktok.com",
    "youtube.com",
    "reddit.com",
    "goodreads.com",
    "bookbub.com",
    "amazon.com",
    "amazon.co.uk",
    "smashwords.com",
    "barnesandnoble.com",
    "bn.com",
    "kobo.com",
    "apple.com",
    "books2read.com",
    // infrastructure / non-author
    "google.com",
    "googletagmanager.com",
    "w3.org",
    "schema.org",
    "jsdelivr.net",
    "cdnjs.cloudflare.com",
    "cloudflare.com",
    "allianceindependentauthors.org",
];

/// Scraper settings. Defaults honour robots.txt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    // --- crawling politeness -------------------------------------------------
    /// Default 2-5s random delay (3.5s +/- 43% jitter). 0 disables sleeping.
    pub delay: f64,
    /// +/- fraction applied to `delay` (0.43 => ~2.0-5.0s).
    pub jitter: f64,
    /// 1 or 2 only. Concurrency >1 is rarely useful at a 500s delay.
    pub concurrency: i64,
    pub user_agent: String,
    pub retries: i64,
    /// Seconds; doubles each retry.
    pub backoff_base: f64,
    pub timeout: f64,

    // --- storage -------------------------------------------------------------
    pub data_dir: PathBuf,
    pub db_filename: String,
    pub cache_subdir: String,

    // --- filtering -----------------------------------------------------------
    pub target_countries: Vec<String>,
    pub scrape_personal_websites: bool,
    pub browser_fallback: bool,
    pub website_search_enabled: bool,
    /// Query a public search engine (no login, no API key) for the author's
    /// published contact details and personal-site links.
    pub web_search_enabled: bool,

    // --- optional LLM (Phase 3, disabled by default) -------------------------
    pub llm_enabled: bool,
    pub llm_url: String,
    pub llm_model: String,

    // --- Rust fetch layer (RUSTScrapling) ------------------------------------
    /// Empty -> auto-resolve (env RUST_SCRAPER_BIN, packaged copy, dev target/).
    pub rust_scraper_bin: String,
    /// auto -> escalate to headless Chrome only for JS-heavy/blocked pages.
    pub rust_scraper_browser: String,

    // --- dual LFM2 model layer (llama.cpp router mode) -----------------------
    /// System 1 = fast triage + extraction; System 2 = escalation + synthesis.
    /// Both are addressed by name through the single router endpoint at llm_url.
    pub lfm_pipeline_enabled: bool,
    pub lfm_model_system1: String,
    pub lfm_model_system2: String,
    pub lfm_max_tokens: i64,
    /// Directory holding both LFM2 GGUFs for the router. Empty -> auto-resolve
    /// (AUTHORLEADS_MODELS_DIR env, <data_dir>/models, <exe dir>/models, ./models).
    pub lfm_models_dir: String,
    /// Evaluation only: run the same input through this model and log a diff.
    pub lfm_debug_compare: bool,
    pub lfm_debug_model: String,

    // --- output --------------------------------------------------------------
    pub csv_filename: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            delay: 3.5,
            jitter: 0.43,
            concurrency: 1,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            retries: 3,
            backoff_base: 2.0,
            timeout: 30.0,

            data_dir: PathBuf::from("data"),
            db_filename: "authorleads.sqlite3".to_string(),
            cache_subdir: "cache".to_string(),

            target_countries: vec!["USA".to_string(), "UK".to_string()],
            scrape_personal_websites: false,
            browser_fallback: false,
            website_search_enabled: false,
            web_search_enabled: false,

            llm_enabled: false,
            llm_url: "http://127.0.0.1:8080".to_string(),
            llm_model: "ss-lab/LFM2.5-1.2B-Instruct-GGUF:Q4_K_M".to_string(),

            rust_scraper_bin: String::new(),
            rust_scraper_browser: "auto".to_string(),

            lfm_pipeline_enabled: false,
            lfm_model_system1: "LFM2.5-350M-Q8_0".to_string(),
            lfm_model_system2: "LFM2.5-1.2B-Instruct-Q4_K_M".to_string(),
            lfm_max_tokens: 192,
            lfm_models_dir: String::new(),
            lfm_debug_compare: false,
            lfm_debug_model: "ggml-org/Qwen3.5-0.8B-GGUF:Q8_0".to_string(),

            csv_filename: "authorleads.csv".to_string(),
        }
    }
}

impl Settings {
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join(&self.db_filename)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.data_dir.join(&self.cache_subdir)
    }

    pub fn csv_path(&self) -> PathBuf {
        self.data_dir.join(&self.csv_filename)
    }

    /// Model id the running llama-server actually serves for chat work.
    ///
    /// In LFM2 router mode the server only advertises the two LFM2 ids, so the
    /// ad-hoc LLM helpers (country classification, contact/website extraction,
    /// website verification) must address System 2 — the capable model —
    /// instead of the legacy standalone `llm_model`.
    pub fn chat_model(&self) -> &str {
        if self.lfm_pipeline_enabled {
            &self.lfm_model_system2
        } else {
            &self.llm_model
        }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(self.cache_dir())?;
        Ok(())
    }

    /// `Settings.from_dict`: ignore anything we don't know, default the rest.
    pub fn from_dict(value: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(value.clone()).ok()
    }

    /// `asdict(self)` with `data_dir` stringified (serde already writes it as a
    /// string, so this is just the round-trip helper).
    pub fn to_dict(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    /// Return a list of human-readable problems (empty == ok).
    pub fn validate(&self) -> Vec<String> {
        let mut problems: Vec<String> = Vec::new();
        if self.delay < 0.0 {
            problems.push("delay must be >= 0".to_string());
        }
        if self.delay > 0.0 && self.delay < 1.0 {
            problems.push(format!(
                "delay={}s is below robots.txt Crawl-Delay:500 (set --delay 0 only for local testing)",
                self.delay
            ));
        }
        if self.concurrency < 1 || self.concurrency > 2 {
            problems.push("concurrency must be 1 or 2 (spec allows max 1-2)".to_string());
        }
        if self.retries < 0 {
            problems.push("retries must be >= 0".to_string());
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_match_the_python_dataclass() {
        let s = Settings::default();
        assert_eq!(s.delay, 3.5);
        assert_eq!(s.jitter, 0.43);
        assert_eq!(s.concurrency, 1);
        assert_eq!(s.timeout, 30.0);
        assert_eq!(s.retries, 3);
        assert_eq!(s.data_dir, PathBuf::from("data"));
        assert_eq!(s.target_countries, vec!["USA", "UK"]);
        assert_eq!(s.user_agent, DEFAULT_USER_AGENT);
        assert_eq!(s.lfm_max_tokens, 192);
        assert_eq!(ROBOTS_CRAWL_DELAY_SECONDS, 500.0);
    }

    #[test]
    fn paths_join_like_python_properties() {
        let mut s = Settings::default();
        s.data_dir = PathBuf::from("data");
        assert_eq!(
            s.db_path(),
            PathBuf::from("data").join("authorleads.sqlite3")
        );
        assert_eq!(s.cache_dir(), PathBuf::from("data").join("cache"));
        assert_eq!(s.csv_path(), PathBuf::from("data").join("authorleads.csv"));
    }

    #[test]
    fn chat_model_follows_the_lfm_router_switch() {
        let mut s = Settings::default();
        assert_eq!(s.chat_model(), "ggml-org/Qwen3.5-0.8B-GGUF");
        s.lfm_pipeline_enabled = true;
        assert_eq!(s.chat_model(), "LFM2.5-1.2B-Instruct-Q4_K_M");
    }

    #[test]
    fn validate_reports_the_same_problems() {
        let mut s = Settings::default();
        assert!(s.validate().is_empty());
        s.delay = 0.5;
        s.concurrency = 3;
        s.retries = -1;
        let problems = s.validate();
        assert_eq!(problems.len(), 3);
        assert!(problems[0].starts_with("delay=0.5s is below"));
        assert!(problems[1].starts_with("concurrency must be"));
        assert!(problems[2].starts_with("retries must be"));
    }

    #[test]
    fn from_dict_ignores_unknown_and_defaults_missing() {
        let partial = json!({"timeout": 12, "web_search_enabled": true, "nope": 1});
        let s = Settings::from_dict(&partial).expect("settings");
        assert_eq!(s.timeout, 12.0);
        assert!(s.web_search_enabled);
        // Untouched keys keep their Python defaults.
        assert_eq!(s.delay, 3.5);
        assert_eq!(s.db_filename, "authorleads.sqlite3");

        // A missing "data_dir" must not become the empty path.
        assert_eq!(s.data_dir, PathBuf::from("data"));
    }

    #[test]
    fn round_trips_through_json() {
        let mut s = Settings::default();
        s.data_dir = PathBuf::from(r"C:\data\authorleads");
        s.target_countries = vec!["UK".to_string()];
        let value = s.to_dict();
        assert_eq!(value["data_dir"], json!(r"C:\data\authorleads"));
        assert_eq!(value["target_countries"], json!(["UK"]));
        assert_eq!(Settings::from_dict(&value), Some(s));
    }
}
