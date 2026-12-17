//! Port of `authorleads/rust_scraper.py` — the fetch layer, in-process.
//!
//! Python spawned `rust-scraper.exe` and parsed its JSON stdout. The folded
//! build calls [`rust_scraper`] directly, so this module only has to reproduce
//! the *normalisation* the Python wrapper applied: every key always present,
//! numbers coerced, `error` nullable, `links`/anchor lists defaulted to `[]`.
//! Green-parity is what lets the Python call sites move over unchanged.

use serde_json::{json, Value};

use rust_scraper::{BrowserMode, HttpMethod, ScrapeOptions};

/// Mirror of `rust_scraper.fetch_url`'s keyword arguments.
#[derive(Debug, Clone)]
pub struct FetchRequest {
    pub url: String,
    pub timeout: f64,
    pub retries: u32,
    pub user_agent: Option<String>,
    /// `auto` (escalate to headless Chrome when JS-heavy/blocked), `always`
    /// or `never`. An unknown spelling falls back to `auto` (Python passed the
    /// string straight to the CLI, which clap validated; here we normalise).
    pub browser: String,
    pub chrome: Option<String>,
    pub selector: Option<String>,
    pub main_content_only: bool,
    pub want_html: bool,
    /// `get` or `post`.
    pub method: String,
    /// Raw request body (used when `method == "post"`).
    pub data: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl Default for FetchRequest {
    fn default() -> Self {
        Self {
            url: String::new(),
            timeout: 30.0,
            retries: 2,
            user_agent: None,
            browser: "auto".to_string(),
            chrome: None,
            selector: None,
            main_content_only: false,
            want_html: true,
            method: "get".to_string(),
            data: None,
            headers: Vec::new(),
        }
    }
}

impl FetchRequest {
    /// Translate to the library's option struct (mirrors the CLI flag mapping).
    pub fn options(&self) -> ScrapeOptions {
        ScrapeOptions {
            url: self.url.clone(),
            method: if self.method.eq_ignore_ascii_case("post") {
                HttpMethod::Post
            } else {
                HttpMethod::Get
            },
            data: self.data.clone(),
            headers: self
                .headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}"))
                .collect(),
            timeout: self.timeout.max(0.0) as u64,
            retries: self.retries,
            user_agent: self.user_agent.clone(),
            browser: BrowserMode::parse(&self.browser).unwrap_or_default(),
            chrome: self
                .chrome
                .clone()
                .unwrap_or_else(|| rust_scraper::DEFAULT_CHROME.to_string()),
            selector: self.selector.clone(),
            main_content_only: self.main_content_only,
            want_html: self.want_html,
        }
    }
}

/// Fetch `url` and return the same normalised dict shape Python produced.
pub async fn fetch_url(req: &FetchRequest) -> Value {
    let out = rust_scraper::fetch(&req.options()).await;
    normalize_fetch(&out)
}

/// POST through the Rust fetcher. `form` is urlencoded into the request body;
/// the browser fallback is GET-only, so this pins `browser = never`.
pub async fn post_url(
    url: &str,
    form: Option<&[(String, String)]>,
    data: Option<String>,
    headers: Vec<(String, String)>,
    timeout: f64,
    retries: u32,
    user_agent: Option<String>,
    want_html: bool,
) -> Value {
    let body = match form {
        Some(pairs) => Some(urlencode(pairs)),
        None => data,
    };
    let req = FetchRequest {
        url: url.to_string(),
        method: "post".to_string(),
        data: body,
        headers,
        timeout,
        retries,
        user_agent,
        browser: "never".to_string(),
        want_html,
        ..FetchRequest::default()
    };
    fetch_url(&req).await
}

/// Parse `html` into DOM primitives (no network), normalised the same way.
pub fn extract_dom(html: &str, base_url: Option<&str>) -> Value {
    serde_json::to_value(rust_scraper::extract_dom(
        html,
        base_url.unwrap_or_default(),
    ))
    .unwrap_or_else(|_| json!({}))
}

/// Python's `fetch_url` return dict, key for key and in the same order.
fn normalize_fetch(out: &rust_scraper::ScrapeOutput) -> Value {
    json!({
        "url": out.url,
        "final_url": out.final_url,
        "status": out.status,
        "content_type": out.content_type,
        "markdown": out.markdown,
        "title": out.title,
        "description": out.description,
        "links": out.links,
        // Python always exposes `html`, defaulting to "" when it was not
        // requested; the library omits the field in that case.
        "html": out.html.clone().unwrap_or_default(),
        "used_browser": out.used_browser,
        "attempts": out.attempts,
        "latency_ms": out.latency_ms,
        "error": out.error,
    })
}

/// `urllib.parse.urlencode` over an ordered pair list.
pub fn urlencode(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", quote_plus(key), quote_plus(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `urllib.parse.quote_plus(s, safe="")`: keep the unreserved set, turn a space
/// into `+`, and percent-encode every remaining UTF-8 byte in upper case.
/// Shared with [`super::web_search`], which builds its search-engine URLs the
/// same way Python's `quote_plus(query)` did.
pub(crate) fn quote_plus(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlencode_matches_python_quote_plus() {
        let pairs = vec![
            ("orderby".to_string(), "order by package desc".to_string()),
            ("type".to_string(), "a".to_string()),
            ("country".to_string(), "United States".to_string()),
            ("path".to_string(), "/author/x?".to_string()),
            ("utf".to_string(), "café".to_string()),
        ];
        assert_eq!(
            urlencode(&pairs),
            "orderby=order+by+package+desc&type=a&country=United+States\
             &path=%2Fauthor%2Fx%3F&utf=caf%C3%A9"
        );
    }

    #[test]
    fn post_url_urlencodes_the_form_and_pins_http_only() {
        let form = vec![("start".to_string(), "100".to_string())];
        // Build the same request `post_url` builds, without the network hop.
        let req = FetchRequest {
            url: "https://allauthor.com/getAuthorDirectory.php".to_string(),
            method: "post".to_string(),
            data: Some(urlencode(&form)),
            browser: "never".to_string(),
            timeout: 30.0,
            ..FetchRequest::default()
        };
        let opts = req.options();
        assert_eq!(opts.method, HttpMethod::Post);
        assert_eq!(opts.browser, BrowserMode::Never);
        assert_eq!(opts.data.as_deref(), Some("start=100"));
    }

    #[test]
    fn browser_spellings_normalise_to_the_enum() {
        let mut req = FetchRequest::default();
        assert_eq!(req.options().browser, BrowserMode::Auto);
        req.browser = "never".to_string();
        assert_eq!(req.options().browser, BrowserMode::Never);
        req.browser = "nonsense".to_string();
        assert_eq!(req.options().browser, BrowserMode::Auto);
    }

    #[test]
    fn headers_forward_as_name_colon_value() {
        let req = FetchRequest {
            headers: vec![
                ("User-Agent".to_string(), "curl/8".to_string()),
                ("X-Trace".to_string(), "a:b".to_string()),
            ],
            ..FetchRequest::default()
        };
        assert_eq!(
            req.options().headers,
            vec!["User-Agent: curl/8".to_string(), "X-Trace: a:b".to_string()]
        );
    }

    #[test]
    fn normalize_always_exposes_every_python_key() {
        let out = rust_scraper::ScrapeOutput {
            url: "https://a/".to_string(),
            final_url: "https://a/".to_string(),
            status: 200,
            content_type: "text/html".to_string(),
            markdown: "# hi".to_string(),
            title: "t".to_string(),
            description: "d".to_string(),
            links: Vec::new(),
            used_browser: false,
            attempts: 1,
            latency_ms: 5,
            error: None,
            html: None,
        };
        let value = normalize_fetch(&out);
        let obj = value.as_object().expect("object");
        for key in [
            "url",
            "final_url",
            "status",
            "content_type",
            "markdown",
            "title",
            "description",
            "links",
            "html",
            "used_browser",
            "attempts",
            "latency_ms",
            "error",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        // `html` is present-but-empty, and `error` is explicit null.
        assert_eq!(obj["html"], json!(""));
        assert_eq!(obj["error"], Value::Null);
    }

    #[test]
    fn extract_dom_normalisation_keeps_python_key_order() {
        let value = extract_dom("<html><body><h1>N</h1></body></html>", Some("https://a/"));
        let keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                "title",
                "description",
                "name",
                "country",
                "book_title",
                "page_text",
                "main_text",
                "li_texts",
                "address_texts",
                "anchors",
                "social_icon_anchors",
                "info_anchors",
                "contact_anchors",
            ]
        );
        assert_eq!(value["name"], json!("N"));
    }
}
