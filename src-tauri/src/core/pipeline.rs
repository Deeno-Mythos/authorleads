//! Port of `authorleads/pipeline.py` -- the Step A-D lead pipeline:
//! RUSTScrapling fetch + dual LFM2 (System 1 / System 2).
//!
//! ```text
//! Step A  Fetch the AllAuthor profile with [`PoliteFetcher`] and convert it
//!         to clean Markdown/text.
//! Step B  System 1 classifies the page and extracts strict lead JSON.
//! Step C  System 2 chooses a next URL when key fields are missing or confidence
//!         is low; the fetched page goes through Step B again.
//! Step D  System 2 merges the extracted records into one final lead.
//! ```
//!
//! Everything downstream (filters, the spreadsheet schema, the store) is
//! untouched -- [`lead_to_record`] maps the six-field lead back onto the
//! existing author record shape.
//!
//! Rule discipline: a model may only report a value that literally appears in
//! the page it was shown. [`ground_in_text`] discards anything else, and both
//! an invented next URL and an AllAuthor next URL are rejected in Step C.

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use serde_json::{json, Map, Value};

use rust_scraper::{extract_dom, AnchorItem};

use super::config::Settings;
use super::fetcher::{FetchOptions, PoliteFetcher};
use super::schema::{
    format_web_profiles, has_website_from_url, py_str, select_contact, select_email_or_contact,
    truthy,
};
use super::{dual_llm, parser, Record};
use crate::store::py_json_dumps;

/// At most one followed page per profile, exactly as Step C describes.
pub const MAX_FOLLOW_PAGES: usize = 1;

/// Host -> canonical social key, for when System 1 returns a real social URL.
const SOCIAL_HOSTS: [(&str, &str); 6] = [
    ("facebook.com", "facebook"),
    ("fb.com", "facebook"),
    ("twitter.com", "x"),
    ("x.com", "x"),
    ("instagram.com", "instagram"),
    ("linkedin.com", "linkedin"),
];

/// Analytics/embed endpoints AllAuthor ships; never a lead field.
const TRACKING_HOSTS: [&str; 6] = [
    "googletagmanager.com",
    "google-analytics.com",
    "doubleclick.net",
    "gstatic.com",
    "google.com",
    "facebook.com",
];

/// Bare social hosts are the site's own accounts, not the author's.
const SOCIAL_DOMAINS: [&str; 9] = [
    "facebook.com",
    "fb.com",
    "twitter.com",
    "x.com",
    "instagram.com",
    "linkedin.com",
    "pinterest.com",
    "youtube.com",
    "tiktok.com",
];

// ------------------------------------------------------------------- regexes

fn script_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").unwrap())
}
fn style_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<style\b[^>]*>.*?</style\s*>").unwrap())
}
fn noscript_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?is)<noscript\b[^>]*>.*?</noscript\s*>").unwrap())
}
fn comment_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?s)<!--.*?-->").unwrap())
}
fn microsite_handle_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"/author/([^/?#]+)").unwrap())
}
fn microsite_handle_ok_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9._-]*$").unwrap())
}
fn scheme_less_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^[\w.\-]+\.[a-z]{2,24}(?:[/?#].*)?$").unwrap())
}
fn author_handle_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"/author/([^/?#]+)/?").unwrap())
}

// -------------------------------------------------------------------- structs

/// Per-page record of what the fetch layer and System 1 did.
#[derive(Debug, Clone, Default)]
pub struct PageLog {
    pub url: String,
    /// "profile" | "followed".
    pub stage: String,
    pub status: i64,
    pub used_browser: bool,
    pub fetch_latency_ms: i64,
    pub text_chars: i64,
    pub model: String,
    pub s1_latency_ms: i64,
    pub is_author_profile: Option<bool>,
    pub confidence: String,
    pub error: Option<String>,
}

impl PageLog {
    fn new(url: &str, stage: &str) -> Self {
        Self {
            url: url.to_string(),
            stage: stage.to_string(),
            ..Self::default()
        }
    }
}

/// Full, loggable outcome of one profile run.
#[derive(Debug, Clone, Default)]
pub struct PipelineResult {
    pub source_url: String,
    pub lead: Value,
    pub is_author_profile: Option<bool>,
    pub escalated: bool,
    pub next_url: Option<String>,
    pub next_url_reason: String,
    pub synthesis_latency_ms: i64,
    pub microsite_website: String,
    pub pages: Vec<PageLog>,
    pub null_gaps: Vec<String>,
    pub debug_diff: Option<Value>,
    pub log_lines: Vec<String>,
    pub error: Option<String>,
}

/// The optional overrides `run_lead_pipeline` accepts; `None` means "use the
/// configured value", mirroring Python's keyword defaults.
#[derive(Debug, Clone, Default)]
pub struct PipelineOptions<'a> {
    pub llm_url: Option<&'a str>,
    pub system1_model: Option<&'a str>,
    pub system2_model: Option<&'a str>,
    pub max_tokens: Option<i64>,
    /// Seconds; the Python default was 60.0.
    pub timeout: f64,
}

impl<'a> PipelineOptions<'a> {
    pub fn with_timeout(timeout: f64) -> Self {
        Self {
            timeout,
            ..Self::default()
        }
    }
}

// ------------------------------------------------------------------- helpers

fn empty_lead() -> Value {
    let mut map = Map::new();
    for field in dual_llm::LEAD_FIELDS {
        map.insert(field.to_string(), Value::Null);
    }
    Value::Object(map)
}

fn elapsed_ms(started: Instant) -> i64 {
    started.elapsed().as_millis() as i64
}

fn py_bool(value: bool) -> &'static str {
    if value {
        "True"
    } else {
        "False"
    }
}

/// `s1.get("error")` narrowed to a non-empty string (`None` otherwise).
fn error_of(value: &Value, key: &str) -> Option<String> {
    match value.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// `value or ""` for a lead field, as a string.
fn lead_str(lead: &Value, key: &str) -> String {
    match lead.get(key) {
        Some(v) if truthy(v) => py_str(v),
        _ => String::new(),
    }
}

/// Port of `_classify_social`: map a social URL to its record key.
fn classify_social(url: &str) -> String {
    for (key, pattern) in parser::social_patterns() {
        if pattern.is_match(url) {
            return key.to_string();
        }
    }
    let host = parser::host(url);
    for (suffix, key) in SOCIAL_HOSTS {
        if host == suffix || host.ends_with(&format!(".{suffix}")) {
            return key.to_string();
        }
    }
    String::new()
}

/// Port of `_ground_in_text`: keep only values that literally occur in `text`.
fn ground_in_text(lead: &Value, text: &str) -> Value {
    let haystack = text.to_lowercase();
    let mut out = lead.as_object().cloned().unwrap_or_default();

    for field in ["author_name", "country", "state"] {
        if let Some(value) = out.get(field).cloned() {
            if truthy(&value) && !haystack.contains(&py_str(&value).to_lowercase()) {
                out.insert(field.to_string(), Value::Null);
            }
        }
    }
    for field in ["personal_website", "contact_page_url"] {
        if let Some(value) = out.get(field).cloned() {
            if truthy(&value) {
                let raw = py_str(&value);
                let host = parser::host(&raw);
                if !haystack.contains(&raw.to_lowercase())
                    && (host.is_empty() || !haystack.contains(&host.to_lowercase()))
                {
                    out.insert(field.to_string(), Value::Null);
                }
            }
        }
    }

    let website = out.get("personal_website").cloned().unwrap_or(Value::Null);
    if truthy(&website) && !parser::is_declared_website_host(&parser::host(&py_str(&website))) {
        out.insert("personal_website".to_string(), Value::Null);
    }
    let contact = out.get("contact_page_url").cloned();
    if is_allauthor_host(contact.as_ref().and_then(Value::as_str)) {
        out.insert("contact_page_url".to_string(), Value::Null);
    }

    let links = out.get("social_links").cloned().unwrap_or(Value::Null);
    if truthy(&links) {
        let kept: Vec<Value> = match &links {
            Value::Array(items) => items
                .iter()
                .filter(|url| {
                    let raw = py_str(url);
                    !parser::host(&raw).is_empty() && haystack.contains(&raw.to_lowercase())
                })
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        out.insert(
            "social_links".to_string(),
            if kept.is_empty() {
                Value::Null
            } else {
                Value::Array(kept)
            },
        );
    }
    Value::Object(out)
}

/// Port of `_normalise_next_url`: give a scheme-less `host/path` an https://.
fn normalise_next_url(url: Option<&str>) -> Option<String> {
    let url = match url {
        Some(value) if !value.is_empty() => value.trim().to_string(),
        _ => return None,
    };
    if url.is_empty() {
        return None;
    }
    let lower = url.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(url);
    }
    if scheme_less_re().is_match(&url) {
        return Some(format!("https://{url}"));
    }
    Some(url)
}

/// Port of `_is_allauthor_host`: true for an AllAuthor property in any TLD.
fn is_allauthor_host(url: Option<&str>) -> bool {
    let host = parser::host(url.unwrap_or(""));
    host.split('.').any(|part| part == "allauthor")
}

/// Port of `_strip_noise_html`: remove script/style/noscript bodies and comments.
fn strip_noise_html(html: &str) -> String {
    if html.is_empty() {
        return html.to_string();
    }
    let mut out = html.to_string();
    for re in [script_re(), style_re(), noscript_re()] {
        out = re.replace_all(&out, " ").into_owned();
    }
    comment_re().replace_all(&out, " ").into_owned()
}

/// Port of `_page_links_block`: a short, verbatim list of the page's hrefs.
fn page_links_block(anchors: &[AnchorItem]) -> String {
    let mut social: Vec<String> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for anchor in anchors {
        let href = anchor.href.trim().to_string();
        let lower = href.to_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            continue;
        }
        if parser::social_patterns()
            .iter()
            .any(|(_, pattern)| pattern.is_match(&href))
        {
            if !social.contains(&href) {
                social.push(href);
            }
            continue;
        }
        let host = parser::host(&href);
        if host.is_empty() || host.split('.').any(|part| part == "allauthor") {
            continue;
        }
        let matches_any = |hosts: &[&str]| {
            hosts
                .iter()
                .any(|h| host == *h || host.ends_with(&format!(".{h}")))
        };
        if matches_any(&TRACKING_HOSTS) || matches_any(&SOCIAL_DOMAINS) {
            continue;
        }
        if !other.contains(&href) {
            other.push(href);
        }
    }

    let mut lines: Vec<String> = Vec::new();
    for url in social.iter().take(6) {
        lines.push(format!("- social: {url}"));
    }
    for url in other.iter().take(8) {
        lines.push(format!("- {url}"));
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut all = vec![dual_llm::LINKS_HEADING.to_string()];
    all.extend(lines);
    all.join("\n")
}

/// Split a URL into `(scheme, host, path)` -- enough of `urllib.parse.urlsplit`
/// for the host/path/scheme checks this module makes.
fn split_url(url: &str) -> (String, String, String) {
    let (scheme, rest) = match url.find("://") {
        Some(at) => (url[..at].to_lowercase(), &url[at + 3..]),
        None => (String::new(), url),
    };
    let end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let after = &rest[end..];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    let path = after.split(|c| c == '?' || c == '#').next().unwrap_or("");
    (scheme, host.to_lowercase(), path.to_string())
}

/// `urllib.parse.unquote` for the percent-escapes a handle can carry.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Port of `_microsite_url`: the author's `<handle>.allauthor.com` site.
fn microsite_url(profile_url: &str) -> Option<String> {
    let (_scheme, host, path) = split_url(profile_url);
    if host != "allauthor.com" && host != "www.allauthor.com" {
        return None;
    }
    let handle = match microsite_handle_re().captures(&path) {
        Some(caps) => percent_decode(caps.get(1).unwrap().as_str())
            .trim()
            .to_lowercase(),
        None => return None,
    };
    if !microsite_handle_ok_re().is_match(&handle) {
        return None;
    }
    Some(format!("https://{handle}.allauthor.com"))
}

/// Port of `_is_followable`.
fn is_followable(url: Option<&str>, visited: &HashSet<String>) -> bool {
    let url = match url {
        Some(value) if !value.is_empty() => value,
        _ => return false,
    };
    if visited.contains(url) {
        return false;
    }
    let (scheme, host, _path) = split_url(url);
    (scheme == "http" || scheme == "https") && !host.is_empty()
}

/// Port of `_appears_in_text`: System 2 may only name a page it actually read.
fn appears_in_text(url: &str, text: &str) -> bool {
    let haystack = text.to_lowercase();
    if haystack.contains(&url.to_lowercase()) {
        return true;
    }
    let host = parser::host(url);
    !host.is_empty() && haystack.contains(&host.to_lowercase())
}

/// Port of `_fetch_text`: Step A for one URL; prefer the clean Markdown.
async fn fetch_text(
    fetcher: &mut PoliteFetcher,
    url: &str,
    browser_fallback: bool,
) -> (String, PageLog) {
    let mut page = PageLog::new(url, "profile");
    let started = Instant::now();
    let result = fetcher
        .fetch(
            url,
            FetchOptions {
                browser_fallback,
                ..FetchOptions::default()
            },
            None,
        )
        .await;
    page.fetch_latency_ms = elapsed_ms(started);
    page.status = result.status;
    page.used_browser = result.used_browser;
    page.error = result.error.clone();

    if result.error.is_some() && result.markdown.is_empty() && result.html.is_empty() {
        return (String::new(), page);
    }
    let mut text = result.markdown.clone();
    if !result.html.is_empty() {
        let dom = extract_dom(&strip_noise_html(&result.html), url);
        if text.is_empty() {
            text = parser::clean(&dom.page_text);
        }
        let links = page_links_block(&dom.anchors);
        if !links.is_empty() {
            text = format!("{text}\n\n{links}");
        }
    }
    page.text_chars = text.chars().count() as i64;
    (text, page)
}

/// Port of `_discover_microsite_website`: the one deterministic website source.
async fn discover_microsite_website(
    fetcher: &PoliteFetcher,
    profile_url: &str,
    browser_fallback: bool,
) -> String {
    let microsite = match microsite_url(profile_url) {
        Some(microsite) => microsite,
        None => return String::new(),
    };
    let mut microsite_fetcher = fetcher.fork();
    let page = microsite_fetcher
        .fetch(
            &microsite,
            FetchOptions {
                browser_fallback,
                ..FetchOptions::default()
            },
            None,
        )
        .await;
    if page.html.is_empty() {
        return String::new();
    }
    let website = parser::extract_microsite_website(&page.html, &microsite);
    if website.is_empty() || !parser::is_declared_website_host(&parser::host(&website)) {
        return String::new();
    }
    website
}

// ---------------------------------------------------------------- run pipeline

/// Run Steps A-D for one author profile URL.
pub async fn run_lead_pipeline(
    start_url: &str,
    fetcher: &mut PoliteFetcher,
    settings: &Settings,
    options: PipelineOptions<'_>,
) -> PipelineResult {
    let llm_url = options.llm_url.unwrap_or(settings.llm_url.as_str());
    let model1 = options
        .system1_model
        .unwrap_or(settings.lfm_model_system1.as_str());
    let model2 = options
        .system2_model
        .unwrap_or(settings.lfm_model_system2.as_str());
    let max_tokens = options.max_tokens.unwrap_or(settings.lfm_max_tokens);
    let timeout = options.timeout;

    let mut result = PipelineResult {
        source_url: start_url.to_string(),
        lead: empty_lead(),
        ..PipelineResult::default()
    };
    let mut s1_records: Vec<Value> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(start_url.to_string());

    // ---- Step A + Step B on the profile page -------------------------------
    let (profile_text, mut profile_log) =
        fetch_text(fetcher, start_url, settings.browser_fallback).await;
    result.log_lines.push(format!(
        "page=profile url={} status={} browser={} fetch_ms={} chars={} err={}",
        profile_log.url,
        profile_log.status,
        py_bool(profile_log.used_browser),
        profile_log.fetch_latency_ms,
        profile_log.text_chars,
        profile_log.error.as_deref().unwrap_or("-"),
    ));
    if profile_text.is_empty() {
        result.pages.push(profile_log.clone());
        let reason = profile_log
            .error
            .clone()
            .unwrap_or_else(|| "empty page text".to_string());
        result
            .log_lines
            .push(format!("abort=no_text reason={reason}"));
        result.error = Some(reason);
        return result;
    }

    let b_started = Instant::now();
    let s1 =
        dual_llm::system1_triage_extract(&profile_text, llm_url, model1, max_tokens, timeout, None)
            .await;
    let s1_error = error_of(&s1, "error");
    profile_log.s1_latency_ms = elapsed_ms(b_started);
    profile_log.model = model1.to_string();
    profile_log.is_author_profile =
        Some(truthy(s1.get("is_author_profile").unwrap_or(&Value::Null)));
    profile_log.confidence = match s1.get("confidence") {
        Some(value) if truthy(value) => py_str(value),
        _ => String::new(),
    };
    profile_log.error = profile_log.error.take().or(s1_error.clone());
    result.is_author_profile = profile_log.is_author_profile;
    s1_records.push(ground_in_text(
        &dual_llm::normalise_lead(&s1),
        &dual_llm::trim_for_llm(&profile_text, dual_llm::SYSTEM1_MAX_CHARS),
    ));
    result.log_lines.push(format!(
        "step=B page=profile model={model1} latency_ms={} is_author_profile={} confidence={} err={}",
        profile_log.s1_latency_ms,
        py_bool(profile_log.is_author_profile.unwrap_or(false)),
        if profile_log.confidence.is_empty() { "-" } else { &profile_log.confidence },
        s1_error.as_deref().unwrap_or("-"),
    ));

    let profile_confidence = profile_log.confidence.clone();
    result.pages.push(profile_log);

    if let Some(err) = s1_error {
        // A model/transport failure is NOT "this page is not an author":
        // surface it so the caller counts an error instead of dropping it.
        result
            .log_lines
            .push(format!("abort=system1_error reason={err}"));
        result.error = Some(format!("system1: {err}"));
        result.lead = empty_lead();
        finalise_logging(&mut result, &s1_records);
        return result;
    }

    if !truthy(s1.get("is_author_profile").unwrap_or(&Value::Null)) {
        result
            .log_lines
            .push("step=C decision=stop reason=not_author_profile".to_string());
        result.lead = empty_lead();
        finalise_logging(&mut result, &s1_records);
        return result;
    }

    // ---- Step C: escalation ------------------------------------------------
    let mut known = s1_records[0].clone();

    // The profile page never links the author's own domain (AllAuthor keeps it
    // on the microsite), so recover it deterministically before escalation.
    if !truthy(known.get("personal_website").unwrap_or(&Value::Null)) {
        let microsite_website =
            discover_microsite_website(fetcher, start_url, settings.browser_fallback).await;
        result.log_lines.push(format!(
            "step=A2 microsite={} website={}",
            microsite_url(start_url).unwrap_or_else(|| "-".to_string()),
            if microsite_website.is_empty() {
                "-"
            } else {
                &microsite_website
            },
        ));
        result.microsite_website = microsite_website.clone();
        if !microsite_website.is_empty() {
            if let Value::Object(ref mut map) = known {
                map.insert("personal_website".to_string(), json!(microsite_website));
            }
        }
    }

    let needs_url = ["personal_website", "contact_page_url", "state"]
        .iter()
        .any(|field| known.get(*field).map_or(true, |value| value.is_null()));
    let low_confidence = profile_confidence == "low";

    if needs_url || low_confidence {
        result.escalated = true;
        let s2 = dual_llm::system2_next_url(
            &profile_text,
            &known,
            llm_url,
            model2,
            std::cmp::max(64, max_tokens / 2),
            timeout,
        )
        .await;
        let s2_error = error_of(&s2, "error");
        let mut next_url = normalise_next_url(s2.get("next_url").and_then(Value::as_str));
        let mut reason = match s2.get("reason") {
            Some(value) if truthy(value) => py_str(value),
            _ => String::new(),
        };
        if let Some(url) = next_url.clone() {
            if !appears_in_text(
                &url,
                &dual_llm::trim_for_llm(&profile_text, dual_llm::SYSTEM2_MAX_CHARS),
            ) {
                reason = format!("{reason} [rejected not in page text]")
                    .trim()
                    .to_string();
                next_url = None;
            }
        }
        if let Some(url) = next_url.clone() {
            if is_allauthor_host(Some(&url)) {
                reason = format!("{reason} [rejected on-allauthor next_url]")
                    .trim()
                    .to_string();
                next_url = None;
            }
        }
        result.next_url = next_url.clone();
        result.next_url_reason = reason.clone();
        result.log_lines.push(format!(
            "step=C escalated=True model={model2} next_url={} reason={} err={}",
            next_url.as_deref().unwrap_or("-"),
            if reason.is_empty() { "-" } else { &reason },
            s2_error.as_deref().unwrap_or("-"),
        ));

        if is_followable(next_url.as_deref(), &visited) {
            let followed_url = next_url.clone().unwrap();
            let (followed_text, mut followed_log) =
                fetch_text(fetcher, &followed_url, settings.browser_fallback).await;
            followed_log.stage = "followed".to_string();
            result.log_lines.push(format!(
                "page=followed url={} status={} browser={} fetch_ms={} chars={} err={}",
                followed_log.url,
                followed_log.status,
                py_bool(followed_log.used_browser),
                followed_log.fetch_latency_ms,
                followed_log.text_chars,
                followed_log.error.as_deref().unwrap_or("-"),
            ));
            if !followed_text.is_empty() {
                visited.insert(followed_url);
                let fb_started = Instant::now();
                let s1_follow = dual_llm::system1_triage_extract(
                    &followed_text,
                    llm_url,
                    model1,
                    max_tokens,
                    timeout,
                    None,
                )
                .await;
                let s1f_error = error_of(&s1_follow, "error");
                followed_log.s1_latency_ms = elapsed_ms(fb_started);
                followed_log.model = model1.to_string();
                followed_log.is_author_profile = Some(truthy(
                    s1_follow.get("is_author_profile").unwrap_or(&Value::Null),
                ));
                followed_log.confidence = match s1_follow.get("confidence") {
                    Some(value) if truthy(value) => py_str(value),
                    _ => String::new(),
                };
                followed_log.error = followed_log.error.take().or(s1f_error.clone());
                if s1f_error.is_none() {
                    s1_records.push(ground_in_text(
                        &dual_llm::normalise_lead(&s1_follow),
                        &dual_llm::trim_for_llm(&followed_text, dual_llm::SYSTEM1_MAX_CHARS),
                    ));
                }
                result.log_lines.push(format!(
                    "step=B page=followed model={model1} latency_ms={} is_author_profile={} confidence={} err={}",
                    followed_log.s1_latency_ms,
                    py_bool(followed_log.is_author_profile.unwrap_or(false)),
                    if followed_log.confidence.is_empty() { "-" } else { &followed_log.confidence },
                    s1f_error.as_deref().unwrap_or("-"),
                ));
            }
            result.pages.push(followed_log);
        }
    } else {
        result
            .log_lines
            .push("step=C escalated=False reason=all_fields_present_high_confidence".to_string());
    }

    // ---- Step D: synthesis -------------------------------------------------
    result.lead = synthesise_or_single(
        &mut result,
        &s1_records,
        llm_url,
        model2,
        max_tokens,
        timeout,
        true,
    )
    .await;

    // The microsite website was extracted deterministically, not by a model, so
    // it is restored rather than lost if synthesis dropped it.
    if !result.microsite_website.is_empty()
        && !truthy(result.lead.get("personal_website").unwrap_or(&Value::Null))
    {
        let microsite_website = result.microsite_website.clone();
        if let Value::Object(ref mut map) = result.lead {
            map.insert("personal_website".to_string(), json!(microsite_website));
        }
    }

    // ---- Evaluation-only Qwen comparison -----------------------------------
    if settings.lfm_debug_compare {
        let reference = dual_llm::qwen_reference_extract(
            &profile_text,
            llm_url,
            &settings.lfm_debug_model,
            max_tokens,
            timeout.max(90.0),
        )
        .await;
        let diff = dual_llm::diff_leads(&result.lead, &dual_llm::normalise_lead(&reference));
        result
            .log_lines
            .push(format!("debug=qwen_diff {}", py_json_dumps(&diff)));
        result.debug_diff = Some(diff);
    }

    finalise_logging(&mut result, &s1_records);
    result
}

/// Port of `_synthesise_or_single`: Step D merge, falling back to the first record.
async fn synthesise_or_single(
    result: &mut PipelineResult,
    s1_records: &[Value],
    llm_url: &str,
    model2: &str,
    max_tokens: i64,
    timeout: f64,
    run_synthesis: bool,
) -> Value {
    if s1_records.is_empty() {
        return empty_lead();
    }
    if !run_synthesis || s1_records.len() == 1 {
        return s1_records[0].clone();
    }
    let started = Instant::now();
    let mut merged =
        dual_llm::system2_synthesize(s1_records, llm_url, model2, max_tokens, timeout).await;
    result.synthesis_latency_ms = elapsed_ms(started);
    if let Value::Object(ref mut map) = merged {
        map.remove("error");
    }
    result.log_lines.push(format!(
        "step=D synthesis model={model2} records={} latency_ms={}",
        s1_records.len(),
        result.synthesis_latency_ms,
    ));
    dual_llm::normalise_lead(&merged)
}

/// Port of `_finalise_logging`: record null-on-both-sides gaps and the lead.
fn finalise_logging(result: &mut PipelineResult, s1_records: &[Value]) {
    let gaps: Vec<String> = dual_llm::LEAD_FIELDS
        .iter()
        .copied()
        .filter(|field| {
            s1_records
                .iter()
                .all(|record| record.get(*field).map_or(true, |value| value.is_null()))
                && result
                    .lead
                    .get(*field)
                    .map_or(true, |value| value.is_null())
        })
        .map(|field| field.to_string())
        .collect();
    result.null_gaps = gaps.clone();
    result.log_lines.push(format!(
        "null_gaps={}",
        if gaps.is_empty() {
            "(none)".to_string()
        } else {
            gaps.join(",")
        }
    ));
    result
        .log_lines
        .push(format!("final_json={}", py_json_dumps(&result.lead)));
}

// ------------------------------------------------------------------ record map

/// Map the six-field LFM2 lead onto the existing author record shape.
///
/// The deterministic post-processing helpers (personal-host check, state
/// normalisation, social classification) are reused so a model value can never
/// invent a website or a state the downstream rules would have rejected.
pub fn lead_to_record(lead: &Value, source_url: &str, microsite_website: &str) -> Record {
    let lead = dual_llm::normalise_lead(lead);
    let country_raw = lead_str(&lead, "country");
    let raw_state = lead_str(&lead, "state");

    let state_region = if raw_state.is_empty() {
        String::new()
    } else {
        parser::normalize_state_region(&raw_state, &country_raw)
    };

    // Social links -> the four record columns (first value per platform wins).
    let mut social: Record = Record::new();
    for key in ["facebook", "instagram", "x", "linkedin"] {
        social.insert(key.to_string(), json!(""));
    }
    if let Some(Value::Array(links)) = lead.get("social_links") {
        for url in links {
            let key = classify_social(&py_str(url));
            if !key.is_empty() && social.get(&key).and_then(Value::as_str) == Some("") {
                social.insert(key, json!(py_str(url)));
            }
        }
    }

    // Personal website: only accept hosts the existing rules trust. System 1's
    // value wins; the microsite link is the fallback, tagged with its source.
    let personal = lead_str(&lead, "personal_website").trim().to_string();
    let microsite = microsite_website.trim().to_string();
    let mut website_url = String::new();
    let mut website_source = String::new();
    for (candidate, source) in [
        (personal.as_str(), "lfm2_system1"),
        (microsite.as_str(), "allauthor_microsite_contact"),
    ] {
        let lower = candidate.to_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            continue;
        }
        if !parser::is_declared_website_host(&parser::host(candidate)) {
            continue;
        }
        website_url = candidate.to_string();
        website_source = source.to_string();
        break;
    }

    let contact_page_url = lead_str(&lead, "contact_page_url").trim().to_string();
    let handle = author_handle_re()
        .captures(source_url)
        .map(|caps| caps.get(1).unwrap().as_str().to_string())
        .unwrap_or_default();

    let mut empty_contact = Record::new();
    empty_contact.insert("phone".to_string(), json!(""));
    empty_contact.insert("email".to_string(), json!(""));
    let mut email_input = social.clone();
    email_input.insert("email".to_string(), json!(""));

    let mut record = Record::new();
    record.insert("source_url".to_string(), json!(source_url));
    record.insert("handle".to_string(), json!(handle));
    record.insert("name".to_string(), json!(lead_str(&lead, "author_name")));
    record.insert("country_raw".to_string(), json!(country_raw));
    record.insert("country".to_string(), json!(""));
    record.insert("state_region".to_string(), json!(state_region));
    record.insert("phone".to_string(), json!(""));
    record.insert("email".to_string(), json!(""));
    for key in ["facebook", "instagram", "x", "linkedin"] {
        record.insert(
            key.to_string(),
            social.get(key).cloned().unwrap_or(json!("")),
        );
    }
    record.insert("listed_website".to_string(), json!(website_url));
    record.insert("website_source".to_string(), json!(website_source));
    record.insert("website_url".to_string(), json!(website_url));
    record.insert("website_status".to_string(), json!(""));
    record.insert(
        "has_website".to_string(),
        json!(i64::from(has_website_from_url(Some(&website_url)))),
    );
    record.insert("book_title".to_string(), json!(""));
    record.insert("contact".to_string(), json!(select_contact(&empty_contact)));
    record.insert(
        "web_profiles".to_string(),
        json!(format_web_profiles(&social)),
    );
    record.insert(
        "email_or_contact".to_string(),
        json!(select_email_or_contact(&email_input)),
    );
    record.insert("needs_book_lookup".to_string(), json!(1));
    record.insert("review_status".to_string(), json!("pending"));
    record.insert("edited_fields".to_string(), json!("[]"));
    record.insert("notes".to_string(), json!(""));
    record.insert(
        "field_evidence".to_string(),
        json!(py_json_dumps(&Value::Object(lead_field_evidence(
            &lead,
            source_url,
            &website_url,
            &contact_page_url,
            &state_region,
        )))),
    );
    record.insert("http_status".to_string(), json!(200));
    record.insert("is_lead".to_string(), json!(0));
    record.insert("skip_reason".to_string(), json!(""));
    record
}

/// Port of `_lead_field_evidence`: minimal evidence mirroring the parser shape.
fn lead_field_evidence(
    lead: &Value,
    source_url: &str,
    website_url: &str,
    contact_page_url: &str,
    state_region: &str,
) -> Map<String, Value> {
    let _ = lead;
    let check = |status: &str, value: &str, method: &str| -> Vec<Value> {
        vec![parser::make_field_evidence(
            status, source_url, method, value, "", "", "",
        )]
    };
    let mut out = Map::new();
    let website_status = if website_url.is_empty() {
        "not_found"
    } else {
        "found"
    };
    out.insert(
        "website_url".to_string(),
        json!({
            "status": website_status,
            "checks": check(website_status, website_url, "lfm2_system1"),
        }),
    );
    let state_status = if state_region.is_empty() {
        "not_found"
    } else {
        "found"
    };
    out.insert(
        "state_region".to_string(),
        json!({
            "status": state_status,
            "checks": check(state_status, state_region, "lfm2_system1"),
        }),
    );
    let contact_status = if contact_page_url.is_empty() {
        "not_found"
    } else {
        "found"
    };
    out.insert(
        "contact".to_string(),
        json!({
            "status": contact_status,
            "checks": check(contact_status, contact_page_url, "lfm2_system1_contact_page"),
        }),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anchor(href: &str) -> AnchorItem {
        AnchorItem {
            href: href.to_string(),
            text: String::new(),
            title: String::new(),
            html: String::new(),
        }
    }

    #[test]
    fn classify_social_prefers_redirects_then_hosts() {
        assert_eq!(
            classify_social("https://allauthor.com/fb/211004/"),
            "facebook"
        );
        assert_eq!(
            classify_social("https://allauthor.com/insta/9/"),
            "instagram"
        );
        assert_eq!(classify_social("https://www.facebook.com/ada"), "facebook");
        assert_eq!(classify_social("https://x.com/ada"), "x");
        assert_eq!(classify_social("https://example.com/ada"), "");
    }

    #[test]
    fn page_links_block_lists_social_first_then_other() {
        let anchors = vec![
            anchor("https://allauthor.com/fb/1/"),
            anchor("https://allauthor.com/author/ada/"),
            anchor("https://googletagmanager.com/x.js"),
            anchor("https://facebook.com/ada"),
            anchor("https://ada.example.net"),
        ];
        let block = page_links_block(&anchors);
        assert!(block.starts_with(dual_llm::LINKS_HEADING));
        assert!(block.contains("- social: https://allauthor.com/fb/1/"));
        assert!(block.contains("- https://ada.example.net"));
        // AllAuthor, tracker and bare-social hosts are excluded.
        assert!(!block.contains("author/ada"));
        assert!(!block.contains("googletagmanager"));
        assert!(!block.contains("- https://facebook.com/ada"));
    }

    #[test]
    fn ground_in_text_drops_ungrounded_values() {
        let lead = json!({
            "author_name": "Ada Lovelace",
            "country": "USA",
            "state": "Georgia",
            "personal_website": "https://ada.example.net",
            "contact_page_url": "https://allauthor.com/fb/1/",
            "social_links": ["https://allauthor.com/fb/1/", "https://invented.example/"]
        });
        let text = "Ada Lovelace lives in Georgia. See https://ada.example.net and \
                    https://allauthor.com/fb/1/";
        let out = ground_in_text(&lead, text);
        assert_eq!(out["author_name"], "Ada Lovelace");
        assert_eq!(out["country"], Value::Null); // "USA" not in text
        assert_eq!(out["state"], "Georgia");
        assert_eq!(out["personal_website"], "https://ada.example.net");
        assert_eq!(out["contact_page_url"], Value::Null); // allauthor redirect
        assert_eq!(out["social_links"], json!(["https://allauthor.com/fb/1/"]));
    }

    #[test]
    fn normalise_next_url_adds_https_to_bare_hosts() {
        assert_eq!(normalise_next_url(None), None);
        assert_eq!(normalise_next_url(Some("")), None);
        assert_eq!(
            normalise_next_url(Some("  https://x.com/ada ")),
            Some("https://x.com/ada".to_string())
        );
        assert_eq!(
            normalise_next_url(Some("ada.example.net/bio")),
            Some("https://ada.example.net/bio".to_string())
        );
    }

    #[test]
    fn microsite_url_only_matches_allauthor_profiles() {
        assert_eq!(
            microsite_url("https://allauthor.com/author/Ada-Lovelace/"),
            Some("https://ada-lovelace.allauthor.com".to_string())
        );
        assert_eq!(microsite_url("https://example.com/author/ada/"), None);
        assert_eq!(microsite_url("https://allauthor.com/books/"), None);
    }

    #[test]
    fn lead_to_record_maps_and_validates() {
        let lead = json!({
            "author_name": "Ada Lovelace",
            "country": "USA",
            "state": "Georgia",
            "personal_website": "https://ada.example.net",
            "contact_page_url": "",
            "social_links": ["https://allauthor.com/fb/1/"]
        });
        let record = lead_to_record(&lead, "https://allauthor.com/author/ada/", "");
        assert_eq!(record["name"], "Ada Lovelace");
        assert_eq!(record["handle"], "ada");
        assert_eq!(record["state_region"], "Georgia");
        assert_eq!(record["website_url"], "https://ada.example.net");
        assert_eq!(record["website_source"], "lfm2_system1");
        assert_eq!(record["has_website"], 1);
        assert_eq!(record["facebook"], "https://allauthor.com/fb/1/");
        assert_eq!(record["is_lead"], 0);
        // field_evidence is a JSON string, as the schema stores it.
        let evidence: Value =
            serde_json::from_str(record["field_evidence"].as_str().unwrap()).unwrap();
        assert_eq!(evidence["website_url"]["status"], "found");
        assert_eq!(evidence["state_region"]["status"], "found");
    }

    #[test]
    fn lead_to_record_falls_back_to_the_microsite_website() {
        let lead = json!({
            "author_name": "Ada", "country": "USA", "state": "Georgia",
            "personal_website": null, "contact_page_url": null, "social_links": null
        });
        let record = lead_to_record(
            &lead,
            "https://allauthor.com/author/ada/",
            "https://ada.example.net",
        );
        assert_eq!(record["website_url"], "https://ada.example.net");
        assert_eq!(record["website_source"], "allauthor_microsite_contact");
    }
}
