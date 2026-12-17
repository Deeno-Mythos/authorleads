//! rust-scraper — RUSTScrapling fetch layer for the AuthorLeads agent.
//!
//! Replaces the Python `scrapling.fetchers` fetch path with a native Rust
//! fetcher. Given a URL it returns **clean, LLM-ready Markdown** (never raw
//! HTML) so it can be handed straight to the LFM2 models.
//!
//! Two transports, chosen automatically:
//!   * `http`    — RUSTScrapling's reqwest-based [`Fetcher`] (fast path).
//!   * `browser` — headless Chrome over CDP (chromiumoxide), used when the
//!                 page looks JavaScript-heavy or the server blocks the
//!                 plain HTTP request (AllAuthor profile pages can be either).
//!
//! The library is the whole implementation; `main.rs` is a thin CLap wrapper
//! over [`fetch`] and [`extract_dom`]. The Tauri binary depends on this crate
//! directly (no subprocess) so the sidecar's fetch layer can be folded in.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use chromiumoxide::{Browser, BrowserConfig};
use futures::StreamExt;
use rust_scrapling::{Fetcher, FetcherConfig, Selector};
use serde::Serialize;

/// Desktop Chrome user agent — matches the browser we drive over CDP so the
/// HTTP and browser paths look like the same client.
pub const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

pub const DEFAULT_CHROME: &str = r"C:\Program Files\Google\Chrome\Application\chrome.exe";

/// HTTP statuses that mean "bot-blocked" — escalate straight to the browser.
const BLOCK_STATUSES: &[u16] = &[401, 403, 407, 429, 444, 451, 999];

/// When to fall back to headless Chrome.
#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum BrowserMode {
    /// Use the browser only when the plain fetch looks JS-heavy or blocked.
    #[default]
    Auto,
    /// Always render through headless Chrome.
    Always,
    /// Never use the browser; HTTP only.
    Never,
}

impl BrowserMode {
    /// Parse the CLI/Python spelling (`auto` / `always` / `never`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum HttpMethod {
    #[default]
    Get,
    Post,
}

#[derive(Serialize)]
pub struct LinkItem {
    pub href: String,
    pub text: String,
}

/// One anchor with the attributes the Python parser needs.
#[derive(Serialize)]
pub struct AnchorItem {
    pub href: String,
    pub text: String,
    pub title: String,
    pub html: String,
}

#[derive(Serialize)]
pub struct ExtractOutput {
    pub title: String,
    pub description: String,
    pub name: String,
    pub country: String,
    pub book_title: String,
    pub page_text: String,
    pub main_text: String,
    pub li_texts: Vec<String>,
    pub address_texts: Vec<String>,
    pub anchors: Vec<AnchorItem>,
    pub social_icon_anchors: Vec<AnchorItem>,
    pub info_anchors: Vec<AnchorItem>,
    pub contact_anchors: Vec<AnchorItem>,
}

#[derive(Serialize)]
pub struct ScrapeOutput {
    pub url: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub markdown: String,
    pub title: String,
    pub description: String,
    pub links: Vec<LinkItem>,
    pub used_browser: bool,
    pub attempts: u32,
    pub latency_ms: u128,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
}

/// Everything one fetch needs. Mirrors the CLI flags 1:1 so the wrapper stays
/// a pure translation layer.
#[derive(Debug, Clone)]
pub struct ScrapeOptions {
    pub url: String,
    pub method: HttpMethod,
    /// Raw request body for POST (form-encoded, e.g. "a=1&b=2").
    pub data: Option<String>,
    /// Extra request headers, `"Name: value"`.
    pub headers: Vec<String>,
    /// Per-request timeout in seconds.
    pub timeout: u64,
    /// Transport-level retries for the HTTP path.
    pub retries: u32,
    /// Fixed User-Agent (defaults to [`DEFAULT_UA`]).
    pub user_agent: Option<String>,
    pub browser: BrowserMode,
    /// Path to the Chrome/Chromium executable for the CDP fallback.
    pub chrome: String,
    /// Restrict Markdown extraction to elements matching this CSS selector.
    pub selector: Option<String>,
    /// Convert only the document `<body>` (drops nav/footer noise).
    pub main_content_only: bool,
    /// Include the raw HTML body in the output.
    pub want_html: bool,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            method: HttpMethod::Get,
            data: None,
            headers: Vec::new(),
            timeout: 30,
            retries: 2,
            user_agent: None,
            browser: BrowserMode::Auto,
            chrome: DEFAULT_CHROME.to_string(),
            selector: None,
            main_content_only: false,
            want_html: true,
        }
    }
}

/// Parse raw HTML into DOM primitives. No network access.
pub fn extract_dom(html: &str, base_url: &str) -> ExtractOutput {
    if html.trim().is_empty() {
        return ExtractOutput {
            title: String::new(),
            description: String::new(),
            name: String::new(),
            country: String::new(),
            book_title: String::new(),
            page_text: String::new(),
            main_text: String::new(),
            li_texts: Vec::new(),
            address_texts: Vec::new(),
            anchors: Vec::new(),
            social_icon_anchors: Vec::new(),
            info_anchors: Vec::new(),
            contact_anchors: Vec::new(),
        };
    }
    let root = Selector::from_html(html);
    let (title, description, _) = extract_meta(html, base_url);
    let mut contact_anchors = anchors_of(&root, "#contact a[href]");
    contact_anchors.extend(anchors_of(&root, "#contactUsTab a[href]"));
    ExtractOutput {
        title,
        description,
        name: extract_name_of(&root),
        country: extract_country_of(&root),
        book_title: extract_book_title_of(&root),
        page_text: node_text(&root),
        main_text: main_text_of(&root),
        li_texts: texts_of(&root, "li"),
        address_texts: texts_of(&root, "address"),
        anchors: anchors_of(&root, "a[href]"),
        social_icon_anchors: anchors_of(&root, "ul.social_icons a[href]"),
        info_anchors: anchors_of(&root, ".info a[href]"),
        contact_anchors,
    }
}

/// Fetch `url` and return Markdown plus page metadata.
///
/// Never fails: a transport error is reported in [`ScrapeOutput::error`] so
/// callers can keep going (matches `keywords.rust_scraper.fetch_url`).
pub async fn fetch(opts: &ScrapeOptions) -> ScrapeOutput {
    let started = Instant::now();
    let ua = opts
        .user_agent
        .clone()
        .unwrap_or_else(|| DEFAULT_UA.to_string());

    // ---- Fast path: plain HTTP via RUSTScrapling ------------------------
    let mut used_browser = false;
    let mut attempts = 0u32;
    let mut error: Option<String> = None;
    let mut status = 0u16;
    let mut final_url = opts.url.clone();
    let mut content_type = String::new();
    let mut html = String::new();

    if opts.browser != BrowserMode::Always {
        match http_fetch(opts, &ua).await {
            Ok(resp) => {
                status = resp.status();
                final_url = resp.url().to_string();
                content_type = resp.content_type().to_string();
                html = resp.text().to_string();
                attempts = opts.retries + 1;
            }
            Err(err) => {
                error = Some(err.to_string());
                attempts = opts.retries + 1;
            }
        }
    }

    // ---- Decide whether the browser is needed --------------------------
    let need_browser = match opts.browser {
        BrowserMode::Always => true,
        BrowserMode::Never => false,
        BrowserMode::Auto => {
            // No body at all -> HTTP failed, try the browser.
            html.trim().is_empty() || looks_js_heavy(status, &html)
        }
    };

    let mut markdown = if need_browser {
        String::new()
    } else {
        html_to_markdown(&html, opts.selector.as_deref(), opts.main_content_only)
    };

    if need_browser {
        match browser_with_timeout(opts.timeout, browser_markdown(opts, &opts.url)).await {
            Ok((b_status, b_url, b_md, b_html, b_err)) => {
                used_browser = true;
                status = b_status;
                final_url = b_url;
                content_type = "text/html (browser)".to_string();
                markdown = b_md;
                html = b_html;
                error = b_err;
            }
            Err(err) => {
                used_browser = true;
                if error.is_none() {
                    error = Some(err.to_string());
                } else {
                    error = Some(format!("{}; browser: {}", error.unwrap(), err));
                }
            }
        }
    }

    // ---- Structured metadata (title / description / links) -------------
    // Surfaced so the Python call sites (directory enumeration, website
    // verification, profile parsing) never need a Python HTML parser again.
    let (title, description, links) = extract_meta(&html, &final_url);

    ScrapeOutput {
        url: opts.url.clone(),
        final_url,
        status,
        content_type,
        markdown,
        title,
        description,
        links,
        used_browser,
        attempts,
        latency_ms: started.elapsed().as_millis(),
        error,
        html: if opts.want_html { Some(html) } else { None },
    }
}

async fn browser_with_timeout<T, F>(timeout_secs: u64, fetch: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), fetch)
        .await
        .map_err(|_| anyhow!("browser fetch timed out after {}s", timeout_secs.max(1)))?
}

/// Plain HTTP request through RUSTScrapling's reqwest client (GET or POST).
async fn http_fetch(opts: &ScrapeOptions, ua: &str) -> Result<rust_scrapling::Response> {
    let mut builder = FetcherConfig::builder()
        .timeout(opts.timeout)
        .retries(opts.retries)
        .retry_delay(1)
        .follow_redirects(true)
        .stealth(false)
        .user_agent(ua)
        .header(
            "accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("accept-language", "en-US,en;q=0.9");
    for (name, value) in parse_headers(&opts.headers) {
        builder = builder.header(name, value);
    }
    let config = builder.build();
    let fetcher = Fetcher::new(config)?;
    let resp = match opts.method {
        HttpMethod::Get => fetcher.get(&opts.url).await?,
        HttpMethod::Post => fetcher.post(&opts.url, opts.data.as_deref(), None).await?,
    };
    Ok(resp)
}

/// Parse repeated `"Name: value"` header arguments into pairs.
fn parse_headers(raw: &[String]) -> Vec<(String, String)> {
    raw.iter()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            Some((name.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// One pass over the HTML producing `(title, description, links)`.
fn extract_meta(html: &str, base_url: &str) -> (String, String, Vec<LinkItem>) {
    if html.trim().is_empty() {
        return (String::new(), String::new(), Vec::new());
    }
    let root = Selector::from_html(html);

    let mut title = String::new();
    for sel in ["meta[property=\"og:title\"]", "title", "h1"] {
        if let Some(node) = root.css(sel).into_iter().next() {
            let value = if sel.starts_with("meta") {
                attr_of(&node, "content")
            } else {
                node_text(&node)
            };
            if !value.is_empty() {
                title = value;
                break;
            }
        }
    }

    let mut description = String::new();
    for sel in [
        "meta[name=\"description\"]",
        "meta[property=\"og:description\"]",
    ] {
        if let Some(node) = root.css(sel).into_iter().next() {
            let value = attr_of(&node, "content");
            if !value.is_empty() {
                description = value;
                break;
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    let mut links = Vec::new();
    for anchor in root.css("a[href]") {
        let href = attr_of(&anchor, "href");
        let resolved = resolve_url(base_url, &href);
        if resolved.is_empty() || !seen.insert(resolved.clone()) {
            continue;
        }
        links.push(LinkItem {
            href: resolved,
            text: node_text(&anchor),
        });
        if links.len() >= 500 {
            break;
        }
    }

    (title, description, links)
}

/// Read one attribute off a node as a trimmed `String`.
fn attr_of(node: &Selector, name: &str) -> String {
    node.attrib()
        .get(name)
        .map(|value| value.as_str().trim().to_string())
        .unwrap_or_default()
}

/// Collapse every whitespace run to a single space (mirrors Python `_clean`).
fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Recursive, whitespace-collapsed text of a node.
fn node_text(node: &Selector) -> String {
    collapse_ws(
        node.get_all_text(" ", true, &["script", "style", "noscript"], None)
            .as_str(),
    )
}

/// Recursive text of every element matching `sel`.
fn texts_of(root: &Selector, sel: &str) -> Vec<String> {
    root.css(sel).into_iter().map(|n| node_text(&n)).collect()
}

/// Prefer `<main>`, then `<article>`, else the whole document (mirrors the
/// Python `inference_text` helper used for the personal-site LLM fallback).
fn main_text_of(root: &Selector) -> String {
    for sel in ["main", "article"] {
        let nodes = root.css(sel);
        if !nodes.is_empty() {
            let joined = nodes
                .into_iter()
                .map(|n| node_text(&n))
                .collect::<Vec<_>>()
                .join(" ");
            return collapse_ws(&joined);
        }
    }
    node_text(root)
}

fn anchor_item(anchor: &Selector) -> AnchorItem {
    AnchorItem {
        href: attr_of(anchor, "href"),
        text: node_text(anchor),
        title: attr_of(anchor, "title"),
        html: anchor.outer_html().as_str().to_string(),
    }
}

fn anchors_of(root: &Selector, sel: &str) -> Vec<AnchorItem> {
    root.css(sel).into_iter().map(|a| anchor_item(&a)).collect()
}

/// Author name: `h1.product_title` → `h1[itemprop=name]` → first `h1`.
fn extract_name_of(root: &Selector) -> String {
    for sel in ["h1.product_title", "h1[itemprop=\"name\"]", "h1"] {
        let nodes = root.css(sel);
        if !nodes.is_empty() {
            return nodes.first().map(node_text).unwrap_or_default();
        }
    }
    String::new()
}

/// Country: `span[itemprop=nationality]`, else a `Country:` list item.
fn extract_country_of(root: &Selector) -> String {
    if let Some(node) = root
        .css("span[itemprop=\"nationality\"]")
        .into_iter()
        .next()
    {
        let value = node_text(&node);
        if !value.is_empty() {
            return value;
        }
    }
    for text in texts_of(root, "li") {
        if text.to_lowercase().starts_with("country:") {
            return text
                .split_once(':')
                .map(|(_, rest)| rest.trim().to_string())
                .unwrap_or_default();
        }
    }
    String::new()
}

/// First listed book title (`#bookListingTab strong.bookname`).
fn extract_book_title_of(root: &Selector) -> String {
    for sel in [
        "#bookListingTab strong.bookname a",
        "#bookListingTab strong.bookname",
    ] {
        for node in root.css(sel) {
            let title = node_text(&node);
            if !title.is_empty() {
                return title;
            }
        }
    }
    String::new()
}

/// Resolve an `href` against the page URL; returns `""` for non-followable
/// anchors (fragments, `javascript:`).
fn resolve_url(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.is_empty() {
        return String::new();
    }
    let lower = href.to_ascii_lowercase();
    if lower.starts_with('#') || lower.starts_with("javascript:") {
        return String::new();
    }
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
    {
        return href.to_string();
    }
    let scheme_end = match base.find("://") {
        Some(i) => i + 3,
        None => return href.to_string(),
    };
    let scheme = &base[..scheme_end - 3];
    if let Some(rest) = href.strip_prefix("//") {
        return format!("{scheme}://{rest}");
    }
    let after_scheme = &base[scheme_end..];
    let host_end = after_scheme
        .find('/')
        .map(|i| scheme_end + i)
        .unwrap_or(base.len());
    let origin = &base[..host_end];
    if href.starts_with('/') {
        return format!("{origin}{href}");
    }
    let base_path = &base[host_end..];
    let base_path = match base_path.find(['?', '#']) {
        Some(i) => &base_path[..i],
        None => base_path,
    };
    let dir = match base_path.rfind('/') {
        Some(i) => &base_path[..=i],
        None => "/",
    };
    format!("{origin}{dir}{href}")
}

/// Render the page in headless Chrome over CDP and return
/// `(status, final_url, markdown, raw_html, error)`.
///
/// Chrome serves its own local network-error page ("This site can't be
/// reached" / `DNS_PROBE_FINISHED_NXDOMAIN`) with HTTP 200, so a dead domain
/// would otherwise look like a live page. Such a page is reported as a
/// failure (`status = 0`, empty body, an error string) instead.
async fn browser_markdown(
    opts: &ScrapeOptions,
    url: &str,
) -> Result<(u16, String, String, String, Option<String>)> {
    let chrome = PathBuf::from(&opts.chrome);
    // A dedicated, fresh profile directory per launch. chromiumoxide otherwise
    // reuses one fixed shared directory (%TEMP%\chromiumoxide-runner); once that
    // grows stale (e.g. left behind by a killed Chrome) the next launch aborts
    // with `Browser process exited with status ExitStatus(21)` before the
    // DevTools websocket is ready. A unique dir removes that failure mode.
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let profile_dir = std::env::temp_dir().join(format!(
        "authorleads-chrome-{}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&profile_dir);
    let mut builder = BrowserConfig::builder()
        .no_sandbox()
        .user_data_dir(&profile_dir);
    if chrome.exists() {
        builder = builder.chrome_executable(&chrome);
    }
    let config = builder
        .build()
        .map_err(|e| anyhow!("browser config: {e}"))?;

    let (mut browser, mut handler) = Browser::launch(config)
        .await
        .map_err(|e| anyhow!("launch Chrome ({}) : {e}", chrome.display()))?;

    // Background task draining the CDP event stream keeps the connection alive.
    let handle = tokio::spawn(async move { while handler.next().await.is_some() {} });

    let page = browser
        .new_page(url)
        .await
        .map_err(|e| anyhow!("open page: {e}"))?;
    page.wait_for_navigation()
        .await
        .map_err(|e| anyhow!("wait for navigation: {e}"))?;
    // Give client-side hydration a moment to settle.
    tokio::time::sleep(Duration::from_millis(800)).await;

    let content = page
        .content()
        .await
        .map_err(|e| anyhow!("read rendered HTML: {e}"))?;
    let final_url = page
        .url()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| url.to_string());

    let markdown = html_to_markdown(&content, opts.selector.as_deref(), opts.main_content_only);

    let _ = browser.close().await;
    let _ = handle.await;
    // Best-effort cleanup of the throwaway profile.
    let _ = std::fs::remove_dir_all(&profile_dir);

    if let Some(signature) = net_error_signature(&content) {
        return Ok((
            0,
            final_url,
            String::new(),
            String::new(),
            Some(format!("chrome network error page ({signature})")),
        ));
    }

    Ok((200, final_url, markdown, content, None))
}

/// Detect a browser/network error page rendered by headless Chrome.
///
/// Chrome renders DNS/connection failures locally and reports HTTP 200, so the
/// only reliable signal is the error document itself. Returns a short label
/// (e.g. `DNS_PROBE_FINISHED_NXDOMAIN`) when the HTML is such a page.
fn net_error_signature(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    const ERROR_CODES: [&str; 12] = [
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
        "err_cert_",
        "err_empty_response",
    ];
    for code in ERROR_CODES {
        if lower.contains(code) {
            return Some(code.to_ascii_uppercase());
        }
    }
    // Newer Chrome error pages carry these distinctive containers; the heading
    // text alternates between a straight and a curly apostrophe.
    if lower.contains("class=\"neterror\"")
        || lower.contains("id=\"main-frame-error\"")
        || (lower.contains("this site can") && lower.contains("be reached"))
    {
        return Some("chrome_error_page".to_string());
    }
    None
}

/// Convert an HTML document to clean Markdown via RUSTScrapling's sanitizer.
fn html_to_markdown(html: &str, selector: Option<&str>, main_content_only: bool) -> String {
    let root = Selector::from_html(html);
    if main_content_only {
        if let Some(body) = root.css("body").into_iter().next() {
            return markdown_of(&body, selector);
        }
    }
    markdown_of(&root, selector)
}

fn markdown_of(node: &Selector, selector: Option<&str>) -> String {
    match selector {
        None => node.markdown().to_string(),
        Some(sel) => node
            .css(sel)
            .into_iter()
            .map(|el| el.markdown().to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Heuristic: does this page need a real browser to render its content?
fn looks_js_heavy(status: u16, html: &str) -> bool {
    if BLOCK_STATUSES.contains(&status) {
        return true;
    }
    let lower = html.to_ascii_lowercase();
    if lower.contains("enable javascript")
        || lower.contains("javascript is disabled")
        || lower.contains("please enable js")
    {
        return true;
    }
    let text_len = visible_text_len(html);
    let script_count = lower.matches("<script").count();
    // Little visible text but lots of script tags -> client-rendered shell.
    if text_len < 400 && script_count >= 3 {
        return true;
    }
    // Effectively empty document.
    if text_len < 120 {
        return true;
    }
    false
}

/// Rough count of visible characters (tags/comments stripped).
fn visible_text_len(html: &str) -> usize {
    let mut count = 0usize;
    let mut in_tag = false;
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => {
                if !c.is_whitespace() {
                    count += 1;
                }
            }
            _ => {}
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_mode_parses_python_spellings() {
        assert_eq!(BrowserMode::parse("never"), Some(BrowserMode::Never));
        assert_eq!(BrowserMode::parse("AUTO"), Some(BrowserMode::Auto));
        assert_eq!(BrowserMode::parse("always"), Some(BrowserMode::Always));
        assert_eq!(BrowserMode::parse("sometimes"), None);
    }

    #[test]
    fn headers_split_on_first_colon() {
        let raw = vec![
            "User-Agent: curl/8".to_string(),
            "X-Trace: a:b:c".to_string(),
            "broken".to_string(),
            ": empty-name".to_string(),
        ];
        assert_eq!(
            parse_headers(&raw),
            vec![
                ("User-Agent".to_string(), "curl/8".to_string()),
                ("X-Trace".to_string(), "a:b:c".to_string()),
            ]
        );
    }

    #[test]
    fn empty_html_extracts_nothing() {
        let out = extract_dom("   ", "https://example.com/");
        assert_eq!(out.name, "");
        assert!(out.anchors.is_empty());
        assert!(out.contact_anchors.is_empty());
    }

    #[test]
    fn js_heavy_detection_matches_python_heuristics() {
        assert!(looks_js_heavy(403, "<html><body>ok</body></html>"));
        assert!(looks_js_heavy(
            200,
            "<html><body>enable JavaScript</body></html>"
        ));
        assert!(looks_js_heavy(200, "<html><body>short</body></html>"));
        let long = format!("<html><body>{}</body></html>", "word ".repeat(200));
        assert!(!looks_js_heavy(200, &long));
    }

    #[test]
    fn scrape_options_defaults_match_cli_defaults() {
        let opts = ScrapeOptions::default();
        assert_eq!(opts.timeout, 30);
        assert_eq!(opts.retries, 2);
        assert_eq!(opts.browser, BrowserMode::Auto);
        assert_eq!(opts.method, HttpMethod::Get);
        assert_eq!(opts.chrome, DEFAULT_CHROME);
    }

    #[tokio::test]
    async fn browser_fetch_timeout_bounds_a_hung_navigation() {
        let result = browser_with_timeout(1, std::future::pending::<Result<()>>()).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("timed out after 1s")
        );
    }
}
