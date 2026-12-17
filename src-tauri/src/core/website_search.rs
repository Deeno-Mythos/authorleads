//! Port of `authorleads/website_search.py`: validate and verify a
//! user-selected author website.
//!
//! `_words` / `_name_matches` are shared with [`super::web_search`], exactly as
//! Python's `web_search` imports them from `website_search`.

use std::net::{IpAddr, ToSocketAddrs};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;
use url::Url;

use rust_scraper::extract_dom;

use super::config::Settings;
use super::fetcher::{FetchOptions, PoliteFetcher};
use super::schema::truthy;
use super::{llm, parser};

/// `website_search._words`: NFKD, drop non-ASCII, lower-case, split on words.
pub(crate) fn words(text: &str) -> Vec<String> {
    fn word_re() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"[a-z0-9]+").unwrap())
    }

    // `unicodedata.normalize("NFKD", text).encode("ascii", "ignore").decode()`
    // then `.lower()`.
    let mut ascii = String::with_capacity(text.len());
    for ch in text.nfkd() {
        if ch.is_ascii() {
            ascii.push(ch.to_ascii_lowercase());
        }
    }
    word_re()
        .find_iter(&ascii)
        .map(|m| m.as_str().to_string())
        .collect()
}

/// `website_search._name_matches`: every significant name word must appear, or
/// a surname plus the initials together.
pub(crate) fn name_matches(name: &str, text: &str) -> bool {
    let expected = words(name);
    let actual = words(text);
    let significant: Vec<&String> = expected.iter().filter(|w| w.chars().count() > 1).collect();
    if significant.len() >= 2 {
        return significant.iter().all(|word| actual.contains(word));
    }

    // Initials are common in author names. Require the surname and the
    // initials together rather than accepting a surname-only match.
    let initials: String = expected
        .iter()
        .filter(|w| w.chars().count() == 1)
        .cloned()
        .collect();
    let surname = significant.first().map(|s| s.as_str()).unwrap_or("");
    let compact_actual: String = actual.concat();
    !initials.is_empty()
        && !surname.is_empty()
        && actual.iter().any(|word| word == surname)
        && compact_actual.contains(&initials)
}

/// `" ".join((text or "").casefold().split())`.
fn normalized_text(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The candidate site could not be safely fetched or verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebsiteVerificationError(pub String);

impl std::fmt::Display for WebsiteVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WebsiteVerificationError {}

/// True for a globally routable address (the ports of `ipaddress.is_global`
/// that matter here: anything private, loopback, link-local, reserved or
/// documentation-only is rejected).
fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (64..=127).contains(&o[1])) // 100.64.0.0/10 (CGNAT)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15
                || o[0] >= 240) // 240.0.0.0/4 + 255.255.255.255
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (s[0] == 0x2001 && s[1] == 0x0db8)) // 2001:db8::/32 documentation
        }
    }
}

/// Port of `validate_candidate_url`: allow only public HTTP(S) sites.
pub fn validate_candidate_url(raw_url: &str) -> Result<String, WebsiteVerificationError> {
    let url = raw_url
        .trim()
        .trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ')'));
    let parsed = Url::parse(url).map_err(|err| {
        let message = err.to_string();
        if message.contains("port") {
            WebsiteVerificationError("The website URL has an invalid port.".to_string())
        } else {
            WebsiteVerificationError("Enter a full http:// or https:// website URL.".to_string())
        }
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(WebsiteVerificationError(
            "Enter a full http:// or https:// website URL.".to_string(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(WebsiteVerificationError(
            "URLs containing credentials are not allowed.".to_string(),
        ));
    }
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if parsed.scheme() == "https" { 443 } else { 80 });
    if port != 80 && port != 443 {
        return Err(WebsiteVerificationError(
            "Only standard HTTP/HTTPS ports are allowed.".to_string(),
        ));
    }

    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = host.trim_end_matches('.');
    if !host.contains('.')
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return Err(WebsiteVerificationError(
            "Local network hostnames are not allowed.".to_string(),
        ));
    }
    if !parser::is_personal_host(host) {
        return Err(WebsiteVerificationError(
            "That domain is a social, retail, or profile service, not a personal website."
                .to_string(),
        ));
    }

    let resolved: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => match (host, port).to_socket_addrs() {
            Ok(addrs) => addrs.map(|addr| addr.ip()).collect(),
            Err(_) => {
                return Err(WebsiteVerificationError(format!(
                    "Could not resolve website host: {host}"
                )))
            }
        },
    };
    if resolved.is_empty() || resolved.iter().any(|ip| !is_global(*ip)) {
        return Err(WebsiteVerificationError(
            "Local, private, or reserved network addresses are not allowed.".to_string(),
        ));
    }
    Ok(url.to_string())
}

/// Port of `verify_candidate_website`: fetch a user-selected URL and verify it
/// with the configured local LLM.
pub async fn verify_candidate_website(
    author_name: &str,
    raw_url: &str,
    fetcher: &mut PoliteFetcher,
    settings: &Settings,
    identity_context: Option<&Map<String, Value>>,
) -> Result<Value, WebsiteVerificationError> {
    let url = validate_candidate_url(raw_url)?;
    let result = fetcher
        .fetch(
            &url,
            FetchOptions {
                use_cache: false,
                follow_redirects: false,
                ..FetchOptions::default()
            },
            None,
        )
        .await;
    if let Some(error) = result.error.as_deref().filter(|e| !e.is_empty()) {
        if (300..400).contains(&result.status) {
            return Err(WebsiteVerificationError(
                "The site redirected. Paste its final URL from the browser address bar."
                    .to_string(),
            ));
        }
        return Err(WebsiteVerificationError(format!(
            "Could not fetch website: {error}"
        )));
    }
    if result.html.is_empty() {
        return Err(WebsiteVerificationError(
            "The website returned an empty page.".to_string(),
        ));
    }

    let dom = extract_dom(&result.html, &url);
    let title = parser::clean(&dom.title);
    let description = parser::clean(&dom.description);
    let page_text: String = parser::clean(&format!("{title} {description} {}", dom.page_text))
        .chars()
        .take(5000)
        .collect();
    if page_text.is_empty() {
        return Err(WebsiteVerificationError(
            "The website has no readable text to verify.".to_string(),
        ));
    }
    if !name_matches(author_name, &page_text) {
        return Ok(json!({
            "verified": false,
            "evidence": "The page does not clearly identify the author by name.",
        }));
    }

    let verification = llm::verify_website_candidate(
        author_name,
        &url,
        &page_text,
        identity_context,
        &settings.llm_url,
        settings.chat_model(),
        llm::VERIFY_TIMEOUT,
    )
    .await;
    if let Some(error) = verification
        .get("error")
        .and_then(|v| v.as_str())
        .filter(|e| !e.is_empty())
    {
        return Err(WebsiteVerificationError(format!(
            "Local LLM verification failed: {error}"
        )));
    }
    let evidence = verification
        .get("evidence")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if verification.get("verified").map(truthy).unwrap_or(false)
        && (evidence.is_empty()
            || !normalized_text(&page_text).contains(&normalized_text(&evidence)))
    {
        return Ok(json!({
            "verified": false,
            "evidence": "The model's cited text could not be matched to the fetched page.",
        }));
    }
    Ok(json!({
        "verified": verification.get("verified").map(truthy).unwrap_or(false),
        "evidence": evidence,
        "url": url,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_folds_accents_and_splits_like_python() {
        assert_eq!(words("José García"), vec!["jose", "garcia"]);
        assert_eq!(
            words("O'Brien-Smith 2nd"),
            vec!["o", "brien", "smith", "2nd"]
        );
        assert!(words("").is_empty());
    }

    #[test]
    fn name_matches_requires_all_words_or_surname_plus_initials() {
        // Two significant words: every one must appear.
        assert!(name_matches("Jane Smith", "about jane smith, author"));
        assert!(!name_matches("Jane Smith", "about jane doe, author"));
        // Initials: surname plus the initials together, not surname alone.
        assert!(name_matches("J. K. Smith", "j k smith writes"));
        assert!(!name_matches("J. K. Smith", "smith writes"));
    }

    #[test]
    fn validate_rejects_non_http_and_local_and_reserved_hosts() {
        assert!(validate_candidate_url("example.com").is_err());
        assert!(validate_candidate_url("ftp://example.com").is_err());
        assert!(validate_candidate_url("http://localhost/").is_err());
        assert!(validate_candidate_url("http://127.0.0.1/").is_err());
        assert!(validate_candidate_url("http://[::1]/").is_err());
        assert!(validate_candidate_url("http://intranet.local/").is_err());
    }

    #[test]
    fn validate_rejects_credentials_and_non_standard_ports() {
        assert!(validate_candidate_url("http://user:pass@example.com/").is_err());
        assert!(validate_candidate_url("http://example.com:8080/").is_err());
    }

    #[test]
    fn validate_rejects_social_and_retail_domains() {
        // `_is_personal_host` rejects these, so the message must be the
        // "not a personal website" one rather than a resolution failure.
        let err = validate_candidate_url("https://www.amazon.com/author/x").unwrap_err();
        assert!(err.0.contains("not a personal website"), "{}", err.0);
    }

    #[test]
    fn is_global_classifies_the_ranges_python_rejects() {
        assert!(is_global("8.8.8.8".parse().unwrap()));
        assert!(!is_global("10.0.0.1".parse().unwrap()));
        assert!(!is_global("192.168.1.1".parse().unwrap()));
        assert!(!is_global("169.254.1.1".parse().unwrap()));
        assert!(!is_global("100.64.0.1".parse().unwrap()));
        assert!(!is_global("::1".parse().unwrap()));
        assert!(!is_global("fe80::1".parse().unwrap()));
        assert!(!is_global("fd00::1".parse().unwrap()));
        assert!(is_global("2001:4860:4860::8888".parse().unwrap()));
    }
}
