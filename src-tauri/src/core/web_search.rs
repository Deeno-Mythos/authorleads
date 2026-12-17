//! Port of `authorleads/web_search.py`: free, login-free web-search contact
//! enrichment.
//!
//! Queries a public search engine (no account, no API key) for the author's
//! name plus contact keywords, then reads emails, phones and personal-site
//! links from the result pages. A value is accepted only when the author's name
//! (plus author evidence) appears on the page it came from.

use std::collections::HashSet;
use std::sync::OnceLock;

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine;
use regex::Regex;
use serde_json::Value;
use url::Url;

use rust_scraper::extract_dom;

use super::config::Settings;
use super::control::RunControl;
use super::fetch::quote_plus;
use super::fetcher::{FetchOptions, PoliteFetcher};
use super::parser;
use super::phonemail::{extract_contacts_from_html, DEFAULT_REGIONS};
use super::website_search::{name_matches, words};
use super::Record;

const DDG_HTML: &str = "https://html.duckduckgo.com/html/?q=";
const DDG_LITE: &str = "https://lite.duckduckgo.com/lite/?q=";
/// Yahoo wraps each result as `r.search.yahoo.com/.../RU=<url>/...`, which is
/// decodable, so it is a reliable fallback when DuckDuckGo rate-limits.
const YAHOO: &str = "https://search.yahoo.com/search?p=";
/// Bing is geo-localised by IP; force the US market so a US author is not
/// searched against a country-localised result set.
const BING: &str = "https://www.bing.com/search?mkt=en-US&setlang=en&cc=US&q=";
const ENGINES: [&str; 4] = [DDG_HTML, DDG_LITE, YAHOO, BING];

/// Public search engines reject the research-crawler agent with a bot
/// challenge, so the engine queries use a normal desktop-browser agent (the
/// same one the headless-Chrome path sends). Candidate pages are still fetched
/// politely with the configured agent.
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// Search engines themselves are never candidate pages.
const SEARCH_HOST_SUFFIXES: [&str; 4] = ["duckduckgo.com", "bing.com", "google.com", "yahoo.com"];

/// Data brokers / people-search aggregators. They pass `is_personal_host` but
/// their "contact" data is not published by the author, so they are never
/// treated as a source of an author's contacts.
const DATA_BROKER_HOSTS: [&str; 26] = [
    "zoominfo.com",
    "rocketreach.co",
    "rocketreach.com",
    "signalhire.com",
    "apollo.io",
    "leadiq.com",
    "hunter.io",
    "lusha.com",
    "uplead.com",
    "clearbit.com",
    "spokeo.com",
    "whitepages.com",
    "peoplesearchnow.com",
    "truepeoplesearch.com",
    "fastpeoplesearch.com",
    "thatsthem.com",
    "beenverified.com",
    "intelius.com",
    "radaris.com",
    "mylife.com",
    "peekyou.com",
    "cyberbackgroundchecks.com",
    "anywho.com",
    "yellowpages.com",
    "manta.com",
    "crunchbase.com",
];

/// How many candidate pages to open per author (bounded politeness).
const MAX_CANDIDATE_PAGES: usize = 4;
/// Search engines render server-side, so they are fetched on the fast static
/// path with a short timeout. Escalating a rate-limited engine to headless
/// Chrome only multiplies the wait without ever producing result links.
const SEARCH_TIMEOUT: f64 = 15.0;
const SEARCH_RETRIES: u32 = 1;

/// Sequences used as filler in scraped datasets (2147483647 is INT32_MAX).
const FILLER_PHONE_DIGITS: [&str; 5] = [
    "2147483647",
    "1234567890",
    "0123456789",
    "0987654321",
    "5555555555",
];

/// Words that mark a page as an author's own, as opposed to a namesake running
/// some unrelated business.
const AUTHOR_TOKENS: [&str; 17] = [
    "author",
    "authors",
    "authored",
    "book",
    "books",
    "bookbub",
    "novel",
    "novels",
    "publisher",
    "publishing",
    "writer",
    "writing",
    "memoir",
    "fiction",
    "series",
    "reader",
    "readers",
];

/// One accepted value plus the page it was read from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebSearchFinding {
    pub value: String,
    pub raw: String,
    pub source_url: String,
    pub text: String,
}

/// Everything one author's web search produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebSearchFindings {
    pub email: Option<WebSearchFinding>,
    pub phone: Option<WebSearchFinding>,
    pub website_url: Option<WebSearchFinding>,
    pub queries: Vec<String>,
    pub pages_checked: Vec<String>,
    pub errors: Vec<String>,
}

fn is_search_host(host: &str) -> bool {
    SEARCH_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

fn is_data_broker(host: &str) -> bool {
    DATA_BROKER_HOSTS
        .iter()
        .any(|broker| host == *broker || host.ends_with(&format!(".{broker}")))
}

/// Reject filler/placeholder numbers that pass syntax but are not real.
fn plausible_phone(e164: &str) -> bool {
    let digits: String = e164.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return false;
    }
    if FILLER_PHONE_DIGITS
        .iter()
        .any(|filler| digits.contains(filler))
    {
        return false;
    }
    let national = if digits.starts_with('1') && digits.len() == 11 {
        &digits[1..]
    } else {
        &digits[..]
    };
    let distinct: HashSet<char> = national.chars().collect();
    if national.len() >= 7 && distinct.len() == 1 {
        return false;
    }
    true
}

/// `re.sub(r"[^a-z0-9]", "", (text or "").lower())`.
fn slug(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// `urlparse(url).path or ""`.
fn path(url: &str) -> String {
    Url::parse(url)
        .map(|u| u.path().to_string())
        .unwrap_or_default()
}

/// `urllib.parse.unquote`: percent-decode without turning `+` into a space.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The first value of `key` in a `&`-separated query string (`parse_qs`-lite).
fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.split_once('=') {
            Some(parts) => parts,
            None => (pair, ""),
        };
        if percent_decode(name).replace('+', " ") == key {
            return Some(percent_decode(value).replace('+', " "));
        }
    }
    None
}

/// Turn a search-engine result link into the real destination URL.
fn unwrap_result_url(href: &str) -> String {
    let mut href = href.trim().to_string();
    if href.is_empty() {
        return String::new();
    }
    if href.starts_with("//") {
        href = format!("https:{href}");
    }
    let parsed = match Url::parse(&href) {
        Ok(parsed) => parsed,
        Err(_) => return href,
    };
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let query = parsed.query().unwrap_or("");
    if host.ends_with("duckduckgo.com") {
        return query_param(query, "uddg").unwrap_or_default();
    }
    if host.ends_with("yahoo.com") {
        // Yahoo: r.search.yahoo.com/.../RU=<percent-encoded-url>/RK=...
        fn ru_re() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| Regex::new(r"[?&/]RU=([^/&]+)").unwrap())
        }
        return match ru_re().captures(&href) {
            Some(caps) => percent_decode(&caps[1]),
            None => String::new(),
        };
    }
    if host.ends_with("bing.com") {
        // Bing wraps the destination as `?u=a1<base64url(url)>`.
        let wrapped = query_param(query, "u").unwrap_or_default();
        if let Some(encoded) = wrapped.strip_prefix("a1") {
            let padding = "=".repeat((4 - encoded.len() % 4) % 4);
            return match URL_SAFE.decode(format!("{encoded}{padding}")) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => String::new(),
            };
        }
        return String::new();
    }
    href
}

fn host_is_author_domain(host: &str, name_slug: &str) -> bool {
    !name_slug.is_empty() && slug(host).contains(name_slug)
}

/// Evidence the page belongs to this author rather than a namesake.
fn page_supports_author(name: &str, book_title: &str, host: &str, page_text: &str) -> bool {
    let page_words: HashSet<String> = words(page_text).into_iter().collect();
    let distinctive: Vec<String> = words(book_title)
        .into_iter()
        .filter(|word| word.chars().count() > 3)
        .collect();
    if !distinctive.is_empty() && distinctive.iter().any(|word| page_words.contains(word)) {
        return true;
    }
    if !host_is_author_domain(host, &slug(name)) {
        return false;
    }
    AUTHOR_TOKENS
        .iter()
        .any(|token| page_words.contains(*token))
}

/// Rank personal-site links from a results page, best guess first.
fn candidate_pages(html: &str, base_url: &str, author_name: &str) -> Vec<String> {
    let dom = extract_dom(html, base_url);
    let name_slug = slug(author_name);
    let mut scored: Vec<(i32, usize, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (order, anchor) in dom.anchors.iter().enumerate() {
        let href = unwrap_result_url(&anchor.href);
        if href.is_empty() {
            continue;
        }
        let lower = href.to_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            continue;
        }
        let host = parser::host(&href);
        if host.is_empty()
            || is_search_host(&host)
            || is_data_broker(&host)
            || !parser::is_personal_host(&host)
        {
            continue;
        }
        if !seen.insert(href.clone()) {
            continue;
        }
        let mut score = 0;
        if !name_slug.is_empty() && slug(&host).contains(&name_slug) {
            score -= 3;
        }
        if !name_slug.is_empty() && slug(&path(&href)).contains(&name_slug) {
            score -= 2;
        }
        if !name_slug.is_empty() && slug(&anchor.text).contains(&name_slug) {
            score -= 2;
        }
        scored.push((score, order, href));
    }
    scored.sort();
    scored.into_iter().map(|(_, _, href)| href).collect()
}

fn queries(author_name: &str, book_title: &str) -> Vec<String> {
    let mut queries = vec![format!("\"{author_name}\" author email contact")];
    if words(book_title)
        .iter()
        .any(|word| word.chars().count() > 3)
    {
        queries.push(format!("\"{author_name}\" \"{book_title}\" email"));
    }
    queries
}

/// True when `html` actually carries organic result links (otherwise it is a
/// bot-challenge or an interstitial, so trying the next engine is better).
fn looks_like_results(html: &str) -> bool {
    let low = html.to_lowercase();
    low.contains("result__a")
        || low.contains("uddg=")
        || low.contains("r.search.yahoo.com")
        || low.contains("b_algo")
        || low.contains("ck/a?")
}

/// Fetch a results page; try each engine in turn. Returns `(html, url)`.
async fn fetch_results(
    query: &str,
    fetcher: &mut PoliteFetcher,
    settings: &Settings,
) -> (String, String) {
    let timeout = settings.timeout.min(SEARCH_TIMEOUT);
    for base in ENGINES {
        let url = format!("{base}{}", quote_plus(query));
        let res = fetcher
            .fetch(
                &url,
                FetchOptions {
                    browser_fallback: false,
                    browser: Some("never".to_string()),
                    timeout: Some(timeout),
                    retries: Some(SEARCH_RETRIES),
                    user_agent: Some(BROWSER_UA.to_string()),
                    ..FetchOptions::default()
                },
                None,
            )
            .await;
        if res.error.is_some() || res.html.is_empty() || !looks_like_results(&res.html) {
            continue;
        }
        return (res.html, url);
    }
    (String::new(), String::new())
}

/// Search the open web for the author's published contact details.
pub async fn find_author_contacts(
    record: &Record,
    fetcher: &mut PoliteFetcher,
    settings: &Settings,
    controller: &dyn RunControl,
    report_progress: Option<&(dyn Fn(&str, &str, &str) + Sync)>,
) -> WebSearchFindings {
    let mut findings = WebSearchFindings::default();
    let progress = |phase: &str, url: &str, message: &str| {
        if let Some(callback) = report_progress {
            callback(phase, url, message);
        }
    };

    let name = record
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return findings;
    }
    let book_title = record
        .get("book_title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let name_slug = slug(&name);

    let mut results_html = String::new();
    let mut results_url = String::new();
    for query in queries(&name, &book_title) {
        if !controller.should_continue() {
            return findings;
        }
        findings.queries.push(query.clone());
        progress(
            "Searching the web",
            "",
            &format!("Querying a search engine for {name}"),
        );
        let (html, url) = fetch_results(&query, fetcher, settings).await;
        if !html.is_empty() {
            results_html = html;
            results_url = url;
            break;
        }
        findings
            .errors
            .push(format!("no results for query: {query}"));
    }
    if results_html.is_empty() {
        return findings;
    }

    let candidates = candidate_pages(&results_html, &results_url, &name);
    for candidate in candidates.into_iter().take(MAX_CANDIDATE_PAGES) {
        if !controller.should_continue() {
            break;
        }
        progress(
            "Checking web result",
            &candidate,
            "Reading a public page found by search",
        );
        let res = fetcher
            .fetch(
                &candidate,
                FetchOptions {
                    browser_fallback: settings.browser_fallback,
                    retries: Some(SEARCH_RETRIES),
                    ..FetchOptions::default()
                },
                None,
            )
            .await;
        if let Some(error) = res.error.as_deref().filter(|e| !e.is_empty()) {
            findings.errors.push(format!("{candidate}: {error}"));
            continue;
        }
        if res.html.is_empty() {
            findings.errors.push(format!("{candidate}: empty response"));
            continue;
        }
        let dom = extract_dom(&res.html, &candidate);
        let page_text = parser::clean(&dom.page_text);
        let host = parser::host(&candidate);
        // The name must appear on the page, plus evidence that the page belongs
        // to this author, so a namesake is never mistaken for the author.
        if page_text.is_empty()
            || !name_matches(&name, &page_text)
            || !page_supports_author(&name, &book_title, &host, &page_text)
        {
            continue;
        }
        findings.pages_checked.push(candidate.clone());

        if findings.website_url.is_none() && host_is_author_domain(&host, &name_slug) {
            findings.website_url = Some(WebSearchFinding {
                value: candidate.clone(),
                raw: candidate.clone(),
                source_url: candidate.clone(),
                text: page_text.clone(),
            });
        }

        let contacts = extract_contacts_from_html(&res.html, &page_text, &DEFAULT_REGIONS);
        if findings.email.is_none() && !contacts.email.is_empty() {
            findings.email = Some(WebSearchFinding {
                value: contacts.email.clone(),
                raw: if contacts.raw_email.is_empty() {
                    contacts.email.clone()
                } else {
                    contacts.raw_email.clone()
                },
                source_url: candidate.clone(),
                text: page_text.clone(),
            });
        }
        // The loose page-text matcher reads raw JS bundles too, where numbers
        // like a webpack chunk look like a US phone. For web search only
        // explicitly-labelled numbers are trustworthy.
        if findings.phone.is_none()
            && !contacts.phone.is_empty()
            && contacts.phone_source != "page_text"
            && plausible_phone(&contacts.phone)
        {
            findings.phone = Some(WebSearchFinding {
                value: contacts.phone.clone(),
                raw: if contacts.raw_phone.is_empty() {
                    contacts.phone.clone()
                } else {
                    contacts.raw_phone.clone()
                },
                source_url: candidate.clone(),
                text: page_text.clone(),
            });
        }
        if findings.email.is_some() && findings.phone.is_some() {
            break;
        }
    }

    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_duckduckgo_and_bing_and_yahoo_result_links() {
        assert_eq!(
            unwrap_result_url("https://duckduckgo.com/l/?uddg=https%3A%2F%2Fjane.com%2Fx"),
            "https://jane.com/x"
        );
        // Bing wraps as ?u=a1<base64url>.
        let bing = "https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9qYW5lLmNvbS8";
        assert_eq!(unwrap_result_url(bing), "https://jane.com/");
        assert_eq!(
            unwrap_result_url("https://r.search.yahoo.com/x/RU=https%3A%2F%2Fjane.com%2F/RK=1"),
            "https://jane.com/"
        );
        // A plain link passes through untouched.
        assert_eq!(
            unwrap_result_url("https://jane.com/about"),
            "https://jane.com/about"
        );
    }

    #[test]
    fn plausible_phone_rejects_filler_and_repeated_digits() {
        assert!(plausible_phone("+12125551234"));
        assert!(!plausible_phone("+12147483647"));
        assert!(!plausible_phone("+15555555555"));
        assert!(!plausible_phone("+11111111111"));
        assert!(!plausible_phone(""));
    }

    #[test]
    fn looks_like_results_detects_the_engine_markers() {
        assert!(looks_like_results(
            "<a class=\"result__a\" href=\"uddg=x\">"
        ));
        assert!(looks_like_results("<li class=\"b_algo\">"));
        assert!(!looks_like_results(
            "<html>please verify you are human</html>"
        ));
    }

    #[test]
    fn queries_include_the_book_title_only_when_distinctive() {
        assert_eq!(
            queries("Jane Smith", ""),
            vec!["\"Jane Smith\" author email contact".to_string()]
        );
        let with_book = queries("Jane Smith", "The Long Road");
        assert_eq!(with_book.len(), 2);
        assert!(with_book[1].contains("\"The Long Road\""));
    }

    #[test]
    fn candidate_pages_prefers_name_matching_hosts_and_skips_brokers() {
        let html = r#"
            <a href="https://spokeo.com/jane-smith">Spokeo</a>
            <a href="https://other.com/x">Other</a>
            <a href="https://janesmith.com/about">Jane's site</a>
            <a href="https://duckduckgo.com/help">DuckDuckGo</a>
        "#;
        let ranked = candidate_pages(html, "https://www.bing.com/search?q=x", "Jane Smith");
        assert_eq!(
            ranked,
            vec![
                "https://janesmith.com/about".to_string(),
                "https://other.com/x".to_string()
            ]
        );
    }

    #[test]
    fn page_supports_author_needs_book_word_or_own_domain_plus_author_word() {
        assert!(page_supports_author(
            "Jane Smith",
            "The Long Road",
            "randomsite.com",
            "The Long Road is a memoir by Jane Smith"
        ));
        // Own domain + an author token is enough when no book word is present.
        assert!(page_supports_author(
            "Jane Smith",
            "",
            "janesmith.com",
            "Jane Smith is an author"
        ));
        // A namesake's unrelated business is rejected.
        assert!(!page_supports_author(
            "Jane Smith",
            "",
            "janesmith.com",
            "Jane Smith runs a plumbing company"
        ));
    }
}
