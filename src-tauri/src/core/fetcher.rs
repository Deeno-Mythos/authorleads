//! Port of `authorleads/fetcher.py` — polite HTTP fetching: robots-delay,
//! retries, backoff and an HTML cache.
//!
//! The network + HTML->Markdown work is delegated to the `rust-scraper`
//! library (RUSTScrapling); this module only adds the politeness and caching
//! on top of it, exactly as the Python wrapper did around `rust-scraper.exe`.
//!
//! Guarantees:
//! * A profile URL is fetched from the network **at most once**. The raw HTML
//!   *and* its clean Markdown are written to disk and reused on every later run.
//! * `delay` defaults to robots.txt's Crawl-Delay of 500 seconds.
//! * Retries use exponential backoff inside the Rust transport.
//! * Never logs in; never contacts Facebook/Instagram/X/LinkedIn.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::core::config::Settings;
use crate::core::control::{AlwaysRun, RunControl};
use crate::core::fetch::{fetch_url, FetchRequest};

/// Statuses that mean "blocked" -> the Rust layer escalates to headless Chrome.
pub const BLOCK_STATUSES: [i64; 3] = [403, 451, 999];

/// Chrome renders DNS/connection failures as a local error page served with
/// HTTP 200 ("This site can't be reached" / DNS_PROBE_FINISHED_NXDOMAIN). Such a
/// page must never count as a successful fetch -- neither when it arrives from
/// the network nor when it is read back from a cache entry written before this
/// check existed.
const ERROR_PAGE_MARKERS: [&str; 10] = [
    "dns_probe_finished_nxdomain",
    "err_name_not_resolved",
    "err_connection_refused",
    "err_connection_timed_out",
    "err_connection_reset",
    "err_connection_closed",
    "err_connection_aborted",
    "err_address_unreachable",
    "err_internet_disconnected",
    "err_ssl_protocol_error",
];

/// How long a throttle wait sleeps before re-checking pause/stop (~200 ms).
const THROTTLE_POLL: Duration = Duration::from_millis(200);

/// True when `html` is (or embeds) a browser network-error page.
pub fn looks_like_error_page(html: &str) -> bool {
    if html.is_empty() {
        return false;
    }
    let lower = html.to_lowercase();
    if ERROR_PAGE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return true;
    }
    if lower.contains("class=\"neterror\"") || lower.contains("id=\"main-frame-error\"") {
        return true;
    }
    lower.contains("this site can") && lower.contains("be reached")
}

/// `FetchResult` from `fetcher.py`, with the same field order so
/// [`FetchResult::to_dict`] serialises like `dataclasses.asdict`.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchResult {
    pub url: String,
    pub html: String,
    pub status: i64,
    pub from_cache: bool,
    pub attempts: i64,
    pub error: Option<String>,
    /// Clean, LLM-ready Markdown for the LFM2 models (empty only for legacy
    /// cache entries written before Markdown was cached).
    pub markdown: String,
    /// True when the page had to be rendered in headless Chrome over CDP.
    pub used_browser: bool,
    pub final_url: String,
    pub latency_ms: i64,
}

impl Default for FetchResult {
    fn default() -> Self {
        Self {
            url: String::new(),
            html: String::new(),
            status: 0,
            from_cache: false,
            attempts: 0,
            error: None,
            markdown: String::new(),
            used_browser: false,
            final_url: String::new(),
            latency_ms: 0,
        }
    }
}

impl FetchResult {
    /// The Python dict `dataclasses.asdict(FetchResult)` produced.
    pub fn to_dict(&self) -> Value {
        json!({
            "url": self.url,
            "html": self.html,
            "status": self.status,
            "from_cache": self.from_cache,
            "attempts": self.attempts,
            "error": self.error,
            "markdown": self.markdown,
            "used_browser": self.used_browser,
            "final_url": self.final_url,
            "latency_ms": self.latency_ms,
        })
    }
}

/// The per-request overrides `PoliteFetcher.fetch` accepts. `None` means
/// "use the configured value", mirroring Python's default arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchOptions {
    pub use_cache: bool,
    pub browser_fallback: bool,
    pub follow_redirects: bool,
    /// Overrides the configured agent for this one request (public search
    /// engines reject the default research-crawler agent).
    pub user_agent: Option<String>,
    /// `auto` | `always` | `never`. Search-engine queries pin `never` so a
    /// rate-limited engine is never escalated to headless Chrome.
    pub browser: Option<String>,
    pub timeout: Option<f64>,
    pub retries: Option<u32>,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            use_cache: true,
            browser_fallback: false,
            follow_redirects: true,
            user_agent: None,
            browser: None,
            timeout: None,
            retries: None,
        }
    }
}

fn browser_mode(options: &FetchOptions, settings: &Settings) -> String {
    if let Some(mode) = options.browser.as_deref().filter(|mode| !mode.is_empty()) {
        return mode.to_string();
    }
    if options.browser_fallback {
        "auto".to_string()
    } else if settings.rust_scraper_browser == "always" {
        "always".to_string()
    } else {
        "never".to_string()
    }
}

/// Polite, caching fetch layer.
pub struct PoliteFetcher {
    settings: Settings,
    controller: Arc<dyn RunControl>,
    last_request_at: Option<Instant>,
}

impl PoliteFetcher {
    pub fn new(settings: &Settings) -> Self {
        Self::with_controller(settings, Arc::new(AlwaysRun))
    }

    pub fn with_controller(settings: &Settings, controller: Arc<dyn RunControl>) -> Self {
        let _ = settings.ensure_dirs();
        Self {
            settings: settings.clone(),
            controller,
            last_request_at: None,
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Raise the delay for a host whose robots.txt requires more time.
    pub fn set_minimum_delay(&mut self, delay: f64) {
        self.settings.delay = self.settings.delay.max(delay);
    }

    /// A second fetcher over the same settings and cache but with a fresh,
    /// un-throttled clock. Mirrors Python's `PoliteFetcher(fetcher.s,
    /// fetcher.controller)` used for microsite discovery so that request does
    /// not wait out the profile page's crawl delay.
    pub fn fork(&self) -> Self {
        Self {
            settings: self.settings.clone(),
            controller: Arc::clone(&self.controller),
            last_request_at: None,
        }
    }

    // ------------------------------------------------------------------ cache
    fn digest(url: &str) -> String {
        use sha1::{Digest, Sha1};
        let mut hasher = Sha1::new();
        hasher.update(url.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn cache_path(&self, url: &str) -> PathBuf {
        self.settings
            .cache_dir()
            .join(format!("{}.html", Self::digest(url)))
    }

    fn markdown_path(&self, url: &str) -> PathBuf {
        self.settings
            .cache_dir()
            .join(format!("{}.md", Self::digest(url)))
    }

    fn meta_path(&self, url: &str) -> PathBuf {
        self.settings
            .cache_dir()
            .join(format!("{}.meta.json", Self::digest(url)))
    }

    pub fn read_cache(&self, url: &str) -> Option<String> {
        let path = self.cache_path(url);
        if path.exists() {
            return std::fs::read_to_string(&path).ok();
        }
        None
    }

    pub fn read_markdown_cache(&self, url: &str) -> String {
        let path = self.markdown_path(url);
        if path.exists() {
            return std::fs::read_to_string(&path).unwrap_or_default();
        }
        String::new()
    }

    /// The cache is best-effort; a write failure must never fail the run.
    pub fn write_cache(&self, url: &str, html: &str, status: i64, markdown: &str) {
        let _ = std::fs::write(self.cache_path(url), html);
        if !markdown.is_empty() {
            let _ = std::fs::write(self.markdown_path(url), markdown);
        }
        let meta = json!({
            "url": url,
            "status": status,
            // Python's `len()` counts characters, not bytes.
            "bytes": html.chars().count(),
            "markdown_bytes": markdown.chars().count(),
        });
        let _ = std::fs::write(
            self.meta_path(url),
            serde_json::to_string(&meta).unwrap_or_default(),
        );
    }

    // ------------------------------------------------------------------ delay
    /// Honour robots.txt Crawl-Delay between *network* requests.
    ///
    /// Returns `false` when a stop was requested during the wait, in which case
    /// no request should be made. A pause holds here without burning the delay
    /// budget: the deadline is absolute, so pausing can never cause a faster
    /// request than robots.txt allows.
    pub async fn throttle(&mut self, on_wait: Option<&(dyn Fn(f64) + Send + Sync)>) -> bool {
        if self.settings.delay <= 0.0 {
            return self.controller.should_continue();
        }

        let mut delay = self.settings.delay;
        if self.settings.jitter > 0.0 {
            use rand::Rng;
            let jitter = self.settings.jitter;
            delay *= 1.0 + rand::rng().random_range(-jitter..jitter);
            delay = delay.max(0.0);
        }

        if let Some(last) = self.last_request_at {
            let remaining = delay - last.elapsed().as_secs_f64();
            if remaining > 0.0 {
                if let Some(callback) = on_wait {
                    callback(remaining);
                }
                if !wait_respecting_control(self.controller.as_ref(), remaining).await {
                    return false;
                }
            }
        }
        self.last_request_at = Some(Instant::now());
        true
    }

    // ---------------------------------------------------------------- fetching
    /// Return HTML (and clean Markdown) for `url`, from cache when possible.
    ///
    /// `browser_fallback=true` forces the headless-Chrome CDP path; otherwise
    /// the Rust layer escalates to Chrome automatically only when the page is
    /// JS-heavy or the server blocks the plain request.
    pub async fn fetch(
        &mut self,
        url: &str,
        options: FetchOptions,
        on_progress: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> FetchResult {
        if options.use_cache {
            if let Some(cached) = self.read_cache(url) {
                // A cached browser error page is not usable content: fall
                // through and re-fetch so the site's reachability is
                // re-evaluated.
                if !looks_like_error_page(&cached) {
                    return FetchResult {
                        url: url.to_string(),
                        html: cached,
                        markdown: self.read_markdown_cache(url),
                        status: 200,
                        from_cache: true,
                        attempts: 0,
                        ..FetchResult::default()
                    };
                }
            }
        }

        let progress = |remaining: f64| {
            if let Some(callback) = on_progress {
                callback(&format!(
                    "Waiting {remaining:.0}s for the configured/site crawl delay"
                ));
            }
        };
        let delayed = self.throttle(Some(&progress)).await;
        if !delayed {
            return FetchResult {
                url: url.to_string(),
                status: 0,
                error: Some("stopped".to_string()),
                ..FetchResult::default()
            };
        }

        if let Some(callback) = on_progress {
            callback("Requesting page (RUSTScrapling fetch layer)");
        }

        let browser_mode = browser_mode(&options, &self.settings);

        let request = FetchRequest {
            url: url.to_string(),
            timeout: options.timeout.unwrap_or(self.settings.timeout),
            retries: options
                .retries
                .unwrap_or_else(|| self.settings.retries.max(0) as u32),
            user_agent: Some(
                options
                    .user_agent
                    .clone()
                    .unwrap_or_else(|| self.settings.user_agent.clone()),
            ),
            browser: browser_mode,
            want_html: true,
            ..FetchRequest::default()
        };
        let result = fetch_url(&request).await;

        let status = result["status"].as_i64().unwrap_or(0);
        let html = result["html"].as_str().unwrap_or_default().to_string();
        let markdown = result["markdown"].as_str().unwrap_or_default().to_string();
        let final_url = match result["final_url"]
            .as_str()
            .filter(|value| !value.is_empty())
        {
            Some(value) => value.to_string(),
            None => url.to_string(),
        };
        let used_browser = result["used_browser"].as_bool().unwrap_or(false);
        let attempts = result["attempts"].as_i64().unwrap_or(0).max(1);
        let latency_ms = result["latency_ms"].as_i64().unwrap_or(0);

        if status == 200 && !html.trim().is_empty() && !looks_like_error_page(&html) {
            self.write_cache(url, &html, status, &markdown);
            return FetchResult {
                url: url.to_string(),
                html,
                markdown,
                status,
                from_cache: false,
                attempts,
                error: None,
                used_browser,
                final_url,
                latency_ms,
            };
        }

        let mut error = result["error"]
            .as_str()
            .filter(|message| !message.is_empty())
            .map(str::to_string);
        if error.is_none() {
            error = Some(if BLOCK_STATUSES.contains(&status) {
                format!("blocked (HTTP {status})")
            } else if status != 0 {
                format!("HTTP {status}")
            } else {
                "unknown error".to_string()
            });
        }
        FetchResult {
            url: url.to_string(),
            html,
            markdown,
            status,
            from_cache: false,
            attempts,
            error,
            used_browser,
            final_url,
            latency_ms,
        }
    }

    /// Force a headless-Chrome (CDP) fetch; returns `(status, html, error)`.
    ///
    /// The explicit browser-fallback entry point the runner uses when static
    /// HTML looks like a JS shell. Chrome is driven by the Rust fetch layer
    /// (RUSTScrapling has no browser of its own).
    pub async fn fetch_stealthy(&self, url: &str) -> (i64, String, Option<String>) {
        let request = FetchRequest {
            url: url.to_string(),
            timeout: self.settings.timeout,
            retries: self.settings.retries.max(0) as u32,
            user_agent: Some(self.settings.user_agent.clone()),
            browser: "always".to_string(),
            want_html: true,
            ..FetchRequest::default()
        };
        let result = fetch_url(&request).await;
        let status = result["status"].as_i64().unwrap_or(0);
        let html = result["html"].as_str().unwrap_or_default().to_string();
        if status == 200 && !html.is_empty() && looks_like_error_page(&html) {
            // Chrome rendered its own network-error page -> not reachable.
            return (
                0,
                String::new(),
                Some("chrome network error page".to_string()),
            );
        }
        let error = result["error"].as_str().map(str::to_string);
        (status, html, error)
    }
}

/// `Controller.wait` in async form: sleeps up to `seconds`, letting a stop
/// return early and a pause hold without consuming the delay budget.
async fn wait_respecting_control(controller: &dyn RunControl, seconds: f64) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    loop {
        if !controller.should_continue() {
            return false;
        }
        let slice = if controller.is_paused() {
            THROTTLE_POLL
        } else {
            let now = Instant::now();
            if now >= deadline {
                return controller.should_continue();
            }
            (deadline - now).min(THROTTLE_POLL)
        };
        tokio::time::sleep(slice).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::control::Controller;

    fn settings_in(dir: &std::path::Path) -> Settings {
        Settings {
            data_dir: dir.to_path_buf(),
            delay: 0.0,
            ..Settings::default()
        }
    }

    #[test]
    fn error_page_detection_matches_python() {
        assert!(!looks_like_error_page(""));
        assert!(looks_like_error_page(
            "<h1>DNS_PROBE_FINISHED_NXDOMAIN</h1>"
        ));
        assert!(looks_like_error_page("<body class=\"neterror\">x</body>"));
        assert!(looks_like_error_page("<div id=\"main-frame-error\"></div>"));
        assert!(looks_like_error_page(
            "<p>This site can\u{2019}t be reached</p>"
        ));
        assert!(!looks_like_error_page(
            "<html><body><h1>Real page</h1></body></html>"
        ));
    }

    #[test]
    fn digest_matches_python_sha1() {
        // Reference values from `hashlib.sha1(url.encode()).hexdigest()`.
        assert_eq!(
            PoliteFetcher::digest("https://allauthor.com/author/garyroe/"),
            "46ecb27b483f3e1a8bb7ee47f0ca637b605c972a"
        );
        assert_eq!(
            PoliteFetcher::digest("https://example.com/a b"),
            "9a76315385c923b6cace080fd5d84a1a967bc835"
        );
    }

    #[test]
    fn cache_round_trips_through_the_settings_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fetcher = PoliteFetcher::new(&settings_in(dir.path()));
        let url = "https://allauthor.com/author/tester/";
        assert!(fetcher.read_cache(url).is_none());

        fetcher.write_cache(url, "<html>hi</html>", 200, "# hi");
        assert_eq!(fetcher.read_cache(url).as_deref(), Some("<html>hi</html>"));
        assert_eq!(fetcher.read_markdown_cache(url), "# hi");
        assert!(fetcher
            .cache_path(url)
            .starts_with(dir.path().join("cache")));
    }

    #[test]
    fn fetch_options_defaults_match_python() {
        let options = FetchOptions::default();
        assert!(options.use_cache);
        assert!(!options.browser_fallback);
        assert!(options.follow_redirects);
        assert!(options.user_agent.is_none());
        assert!(options.browser.is_none());
        assert!(options.timeout.is_none());
        assert!(options.retries.is_none());
    }

    #[test]
    fn browser_fallback_uses_auto_mode_instead_of_forcing_chrome() {
        let settings = Settings {
            rust_scraper_browser: "auto".into(),
            ..Settings::default()
        };
        assert_eq!(
            browser_mode(
                &FetchOptions {
                    browser_fallback: true,
                    ..FetchOptions::default()
                },
                &settings
            ),
            "auto"
        );
        assert_eq!(browser_mode(&FetchOptions::default(), &settings), "never");
        assert_eq!(
            browser_mode(
                &FetchOptions {
                    browser: Some("always".into()),
                    ..FetchOptions::default()
                },
                &settings
            ),
            "always"
        );
    }

    #[test]
    fn fetch_result_dict_matches_the_python_dataclass_order() {
        let result = FetchResult {
            url: "https://a/".to_string(),
            html: "<p>x".to_string(),
            status: 200,
            from_cache: true,
            attempts: 0,
            error: None,
            markdown: "# x".to_string(),
            used_browser: false,
            final_url: "https://a/".to_string(),
            latency_ms: 12,
        };
        let dict = result.to_dict();
        let keys: Vec<&str> = dict
            .as_object()
            .expect("object")
            .keys()
            .map(|key| key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                "url",
                "html",
                "status",
                "from_cache",
                "attempts",
                "error",
                "markdown",
                "used_browser",
                "final_url",
                "latency_ms",
            ]
        );
        assert_eq!(dict["error"], Value::Null);
    }

    #[tokio::test]
    async fn throttle_is_a_no_op_at_zero_delay_and_honours_a_stop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut fetcher = PoliteFetcher::new(&settings_in(dir.path()));
        assert!(fetcher.throttle(None).await);

        let controller = Arc::new(Controller::new());
        controller.start();
        controller.stop();
        let mut stopped = PoliteFetcher::with_controller(&settings_in(dir.path()), controller);
        assert!(!stopped.throttle(None).await);
    }
}
