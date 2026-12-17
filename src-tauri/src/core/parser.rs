//! Port of `authorleads/parser.py` -- extract author fields from a cached
//! allauthor.com profile page.
//!
//! Python fed a `rust_scraper.extract_dom` dict into these helpers; the folded
//! build calls [`rust_scraper::extract_dom`] in-process. The Rust `regex` crate
//! has no lookaround, so the two Python patterns that relied on it
//! (`_DOMAIN_RE`'s `(?<![\w@.\-])`/`(?![\w-])` and the `(?<!\w)…(?!\w)` state
//! checks) are reproduced with an explicit boundary check that mirrors the
//! engine's behaviour.
//!
//! Rule 5 discipline is preserved: social hrefs are stored exactly as shown
//! (allauthor.com redirects) and never resolved, and nothing is inferred or
//! invented.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use rust_scraper::{extract_dom, AnchorItem, ExtractOutput};

use super::{config, phonemail, schema, Record};
use crate::store::py_json_dumps;

// ------------------------------------------------------------- social redirects
// Profile contact links look like: https://allauthor.com/fb/211004/
const SOCIAL_KEYS: [&str; 4] = ["facebook", "instagram", "x", "linkedin"];

/// The AllAuthor social-redirect patterns, keyed by record column. Shared with
/// [`super::pipeline`], which classifies the same redirect hrefs.
pub(crate) fn social_patterns() -> &'static [(&'static str, Regex); 4] {
    static P: OnceLock<[(&'static str, Regex); 4]> = OnceLock::new();
    P.get_or_init(|| {
        [
            (
                "facebook",
                Regex::new(r"(?i)^https?://(?:www\.)?allauthor\.com/fb/\d+/?$").unwrap(),
            ),
            (
                "instagram",
                Regex::new(r"(?i)^https?://(?:www\.)?allauthor\.com/insta/\d+/?$").unwrap(),
            ),
            (
                "x",
                Regex::new(r"(?i)^https?://(?:www\.)?allauthor\.com/tw/\d+/?$").unwrap(),
            ),
            (
                "linkedin",
                Regex::new(r"(?i)^https?://(?:www\.)?allauthor\.com/ln/\d+/?$").unwrap(),
            ),
        ]
    })
}

// ------------------------------------------------------------------------ regex
fn bio_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)BIOGRAPHY").unwrap())
}
fn tag_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}
fn ws_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s+").unwrap())
}
fn url_in_bio_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?i)https?://([a-z0-9][a-z0-9\-]{0,62}(?:\.[a-z0-9][a-z0-9\-]{0,62})*\.[a-z]{2,24}(?:/[^\s<>"']*)?)"#)
            .unwrap()
    })
}
/// `_DOMAIN_RE` without the lookbehind/lookahead (checked by hand).
fn domain_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)((?:www\.)?[a-z0-9][a-z0-9\-]{0,62}(?:\.[a-z0-9][a-z0-9\-]{0,62})*\.[a-z]{2,24})",
        )
        .unwrap()
    })
}
fn ownership_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(?:web\s*site|online\s+at|find\s+\w+\s+(?:online\s+)?at|(?:my|her|his|their|your|own)\s+(?:official\s+|personal\s+|author\s+)?site|personal\s+(?:web\s*)?site|visit\s+(?:her|his|them|my|your)?\s*(?:at\b|website|site))",
        )
        .unwrap()
    })
}
fn location_label_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^(?:state|region|location|address)\s*:\s*(.+)$").unwrap())
}
fn residence_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:currently\s+)?(?:lives?|resides?|is based|based|is located|located)\s+(?:in|near|outside|around|on)\s+([^.;!?]{1,120})",
        )
        .unwrap()
    })
}
fn location_trail_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)\s+(?:with|where|who|and|while|working|writing|surrounded|since)\b.*$")
            .unwrap()
    })
}
fn host_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^[a-z][a-z0-9+.\-]*://([^/:?#]+)").unwrap())
}
fn amazon_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?:^|\.)amazon\.[a-z.]+$").unwrap())
}
fn mailto_anywhere_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?i)href\s*=\s*['"]mailto:"#).unwrap())
}
fn handle_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"/author/([^/?#]+)/?").unwrap())
}
fn state_abbrev_after_comma_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?:,\s*|\bstate\s+of\s+)([A-Z]{2})\b").unwrap())
}
fn state_abbrev_zip_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?:,\s*|\bstate\s+of\s+)([A-Z]{2})(?:\s+\d{5}(?:-\d{4})?)?\b").unwrap()
    })
}
fn state_fullmatch_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\s*([A-Z]{2})(?:\s+\d{5}(?:-\d{4})?)?\s*").unwrap())
}
fn region_code_strip_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^(?:US|USA)-").unwrap())
}

fn city_home_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        let pattern = format!(
            r"(?i)\b(?P<city>{})\s+native\b[^.!?]{{0,120}}\b(?:still\s+)?calls?\s+the\s+city\s+home\b",
            us_cities_pattern()
        );
        Regex::new(&pattern).unwrap()
    })
}
fn calls_city_home_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        let pattern = format!(
            r"(?i)\b(?:still\s+)?calls?\s+(?P<city>{})\s+home\b",
            us_cities_pattern()
        );
        Regex::new(&pattern).unwrap()
    })
}

// ------------------------------------------------------------------------- data
const US_STATE_ABBREVIATIONS: &[(&str, &str)] = &[
    ("AL", "Alabama"),
    ("AK", "Alaska"),
    ("AZ", "Arizona"),
    ("AR", "Arkansas"),
    ("CA", "California"),
    ("CO", "Colorado"),
    ("CT", "Connecticut"),
    ("DE", "Delaware"),
    ("FL", "Florida"),
    ("GA", "Georgia"),
    ("HI", "Hawaii"),
    ("ID", "Idaho"),
    ("IL", "Illinois"),
    ("IN", "Indiana"),
    ("IA", "Iowa"),
    ("KS", "Kansas"),
    ("KY", "Kentucky"),
    ("LA", "Louisiana"),
    ("ME", "Maine"),
    ("MD", "Maryland"),
    ("MA", "Massachusetts"),
    ("MI", "Michigan"),
    ("MN", "Minnesota"),
    ("MS", "Mississippi"),
    ("MO", "Missouri"),
    ("MT", "Montana"),
    ("NE", "Nebraska"),
    ("NV", "Nevada"),
    ("NH", "New Hampshire"),
    ("NJ", "New Jersey"),
    ("NM", "New Mexico"),
    ("NY", "New York"),
    ("NC", "North Carolina"),
    ("ND", "North Dakota"),
    ("OH", "Ohio"),
    ("OK", "Oklahoma"),
    ("OR", "Oregon"),
    ("PA", "Pennsylvania"),
    ("RI", "Rhode Island"),
    ("SC", "South Carolina"),
    ("SD", "South Dakota"),
    ("TN", "Tennessee"),
    ("TX", "Texas"),
    ("UT", "Utah"),
    ("VT", "Vermont"),
    ("VA", "Virginia"),
    ("WA", "Washington"),
    ("WV", "West Virginia"),
    ("WI", "Wisconsin"),
    ("WY", "Wyoming"),
];

const US_CITY_TO_STATE: &[(&str, &str)] = &[
    ("atlanta", "Georgia"),
    ("austin", "Texas"),
    ("baltimore", "Maryland"),
    ("boston", "Massachusetts"),
    ("chicago", "Illinois"),
    ("cleveland", "Ohio"),
    ("columbus", "Ohio"),
    ("denver", "Colorado"),
    ("detroit", "Michigan"),
    ("honolulu", "Hawaii"),
    ("indianapolis", "Indiana"),
    ("las vegas", "Nevada"),
    ("los angeles", "California"),
    ("miami", "Florida"),
    ("minneapolis", "Minnesota"),
    ("nashville", "Tennessee"),
    ("new orleans", "Louisiana"),
    ("new york city", "New York"),
    ("philadelphia", "Pennsylvania"),
    ("phoenix", "Arizona"),
    ("richmond", "Virginia"),
    ("sacramento", "California"),
    ("san diego", "California"),
    ("san francisco", "California"),
    ("seattle", "Washington"),
    ("salt lake city", "Utah"),
    ("tampa", "Florida"),
];

const UK_REGIONS: [&str; 4] = ["Northern Ireland", "England", "Scotland", "Wales"];

const US_COUNTRY_KEYS: [&str; 7] = [
    "united states",
    "united states of america",
    "usa",
    "u.s.a.",
    "us",
    "u.s.",
    "america",
];
const UK_COUNTRY_KEYS: [&str; 9] = [
    "united kingdom",
    "uk",
    "u.k.",
    "great britain",
    "britain",
    "england",
    "scotland",
    "wales",
    "northern ireland",
];

fn us_state_names() -> &'static [&'static str] {
    static N: OnceLock<Vec<&'static str>> = OnceLock::new();
    N.get_or_init(|| {
        let mut names: Vec<&'static str> = US_STATE_ABBREVIATIONS.iter().map(|(_, n)| *n).collect();
        names.sort();
        names.dedup();
        names.sort_by(|a, b| b.len().cmp(&a.len()));
        names
    })
}

fn us_cities_pattern() -> &'static str {
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| {
        let mut cities: Vec<&str> = US_CITY_TO_STATE.iter().map(|(c, _)| *c).collect();
        cities.sort_by(|a, b| b.len().cmp(&a.len()));
        cities
            .iter()
            .map(|c| regex::escape(c))
            .collect::<Vec<_>>()
            .join("|")
    })
}

fn lookup(map: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    map.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

// ------------------------------------------------------------------- primitives
/// `_clean`: collapse whitespace runs (Python `\s+`) to a single space, strip.
pub fn clean(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    ws_re().replace_all(text, " ").trim().to_string()
}

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn char_slice(s: &str, start: usize, end: usize) -> String {
    s.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `re.search(r"(?<!\w){needle}(?!\w)", hay, re.I)` without lookaround.
fn contains_word(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let hay = hay.to_lowercase();
    let needle = needle.to_lowercase();
    let mut from = 0;
    while let Some(pos) = hay[from..].find(&needle) {
        let abs = from + pos;
        let end = abs + needle.len();
        let before_ok = abs == 0 || !is_word_char(hay[..abs].chars().next_back().unwrap());
        let after_ok = end >= hay.len() || !is_word_char(hay[end..].chars().next().unwrap());
        if before_ok && after_ok {
            return true;
        }
        from = abs + 1;
    }
    false
}

/// Port of `extract_name`.
pub fn extract_name(dom: &ExtractOutput) -> String {
    clean(&dom.name)
}

/// Port of `extract_country`: the raw published string, `""` when absent.
pub fn extract_country(dom: &ExtractOutput) -> String {
    clean(&dom.country)
}

/// Port of `extract_book_title`.
pub fn extract_book_title(dom: &ExtractOutput) -> String {
    clean(&dom.book_title)
}

/// Port of `_host`: scheme stripped, lowercased, `www.` removed.
pub fn host(url: &str) -> String {
    match host_re().captures(url.trim()) {
        Some(caps) => {
            let h = caps[1].to_lowercase();
            match h.strip_prefix("www.") {
                Some(stripped) => stripped.to_string(),
                None => h,
            }
        }
        None => String::new(),
    }
}

/// Port of `_is_personal_host`: true when `host` could be an author's own site.
pub fn is_personal_host(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if amazon_re().is_match(host) {
        return false;
    }
    for blocked in config::NON_PERSONAL_HOSTS {
        if host == *blocked || host.ends_with(&format!(".{blocked}")) {
            return false;
        }
    }
    if host.split('.').any(|label| label == "allauthor") {
        return false;
    }
    true
}

/// Author-profile platforms trusted only for an author-*declared* website link.
const DECLARED_WEBSITE_HOSTS: [&str; 2] = ["bookbub.com", "goodreads.com"];

/// True when `host` is acceptable for an author-declared website link. Shared
/// with [`super::pipeline`], which applies the same rule to model output.
pub(crate) fn is_declared_website_host(host: &str) -> bool {
    if is_personal_host(host) {
        return true;
    }
    DECLARED_WEBSITE_HOSTS
        .iter()
        .any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

// ------------------------------------------------------------------ field evidence
/// Port of `make_field_evidence`: a bounded, source-linked evidence record.
#[allow(clippy::too_many_arguments)]
pub fn make_field_evidence(
    status: &str,
    source_url: &str,
    method: &str,
    value: &str,
    raw_value: &str,
    text: &str,
    error: &str,
) -> Value {
    let mut excerpt = String::new();
    for candidate in [raw_value, value] {
        let candidate = clean(candidate);
        if candidate.is_empty() {
            continue;
        }
        let hay = text.to_lowercase();
        let needle = candidate.to_lowercase();
        if let Some(byte_at) = hay.find(&needle) {
            let match_at = hay[..byte_at].chars().count();
            let start = match_at.saturating_sub(70);
            let end = match_at + needle.chars().count() + 70;
            let end = end.min(text.chars().count());
            excerpt = clean(&char_slice(text, start, end));
            break;
        }
    }
    let mut map = Map::new();
    map.insert("status".into(), json!(status));
    map.insert("source_url".into(), json!(source_url));
    map.insert("method".into(), json!(method));
    map.insert(
        "value".into(),
        json!(if !value.is_empty() { value } else { raw_value }),
    );
    map.insert("excerpt".into(), json!(excerpt));
    if !error.is_empty() {
        map.insert("error".into(), json!(take_chars(error, 250)));
    }
    Value::Object(map)
}

// -------------------------------------------------------------------- state/region
fn country_kind(country: &str) -> Option<&'static str> {
    let key = clean(country).to_lowercase();
    if US_COUNTRY_KEYS.contains(&key.as_str()) {
        Some("us")
    } else if UK_COUNTRY_KEYS.contains(&key.as_str()) {
        Some("uk")
    } else {
        None
    }
}

fn strip_location_trail(raw: &str) -> String {
    location_trail_re()
        .replace_all(raw, "")
        .trim_matches(|c| c == ' ' || c == ',')
        .to_string()
}

/// Port of `extract_current_state_region`: a US state / UK region only from
/// clear current-residence wording.
pub fn extract_current_state_region(text: &str, country: &str) -> String {
    let is_us = match country_kind(country) {
        Some("us") => true,
        Some("uk") => false,
        _ => return String::new(),
    };
    let text = clean(text);

    for caps in residence_re().captures_iter(&text) {
        let location = strip_location_trail(&clean(&caps[1]));
        if is_us {
            for state in us_state_names() {
                if contains_word(&location, state) {
                    return state.to_string();
                }
            }
            for caps in calls_city_home_re().captures_iter(&location) {
                if let Some(state) = lookup(US_CITY_TO_STATE, &caps["city"].to_lowercase()) {
                    return state.to_string();
                }
            }
            if let Some(abbr) = state_abbrev_after_comma_re().captures(&location) {
                if let Some(state) = lookup(US_STATE_ABBREVIATIONS, &abbr[1].to_uppercase()) {
                    return state.to_string();
                }
            }
        } else {
            for region in UK_REGIONS {
                if contains_word(&location, region) {
                    return region.to_string();
                }
            }
        }
    }

    if is_us {
        for pattern in [city_home_re(), calls_city_home_re()] {
            for caps in pattern.captures_iter(&text) {
                if let Some(state) = lookup(US_CITY_TO_STATE, &caps["city"].to_lowercase()) {
                    return state.to_string();
                }
            }
        }
    }
    String::new()
}

/// Port of `normalize_state_region`: map a free-text mention to its canonical
/// name, validated against `country` (used on unconstrained model output).
pub fn normalize_state_region(raw: &str, country: &str) -> String {
    let value = clean(raw);
    if value.is_empty() {
        return String::new();
    }
    match country_kind(country) {
        Some("us") => {
            for state in us_state_names() {
                if contains_word(&value, state) {
                    return state.to_string();
                }
            }
            if let Some(caps) = Regex::new(r"(?i)^\s*([A-Za-z]{2})\s*$")
                .unwrap()
                .captures(&value)
            {
                if let Some(state) = lookup(US_STATE_ABBREVIATIONS, &caps[1].to_uppercase()) {
                    return state.to_string();
                }
            }
            lookup(US_CITY_TO_STATE, &value.to_lowercase())
                .unwrap_or("")
                .to_string()
        }
        Some("uk") => {
            for region in UK_REGIONS {
                if contains_word(&value, region) {
                    return region.to_string();
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn walk_json(value: &Value, out: &mut Vec<Value>) {
    match value {
        Value::Object(map) => {
            out.push(value.clone());
            for child in map.values() {
                walk_json(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk_json(child, out);
            }
        }
        _ => {}
    }
}

fn json_ld_objects(html: &str) -> Vec<Value> {
    let mut items = Vec::new();
    for caps in phonemail::json_ld_re().captures_iter(html) {
        let raw = phonemail::html_unescape(caps[1].trim());
        if let Ok(data) = serde_json::from_str::<Value>(&raw) {
            walk_json(&data, &mut items);
        }
    }
    items
}

/// Port of `extract_structured_state_region`.
pub fn extract_structured_state_region(html: &str, country: &str) -> String {
    let country_key = clean(country).to_lowercase();
    let known_us = US_COUNTRY_KEYS.contains(&country_key.as_str());
    let known_uk = UK_COUNTRY_KEYS.contains(&country_key.as_str());
    for item in json_ld_objects(html) {
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        let region = match obj.get("addressRegion") {
            Some(Value::String(s)) => clean(s),
            _ => continue,
        };
        let mut is_us = known_us;
        let is_uk = known_uk;
        if !(is_us || is_uk) {
            let mut address_country = obj.get("addressCountry").cloned();
            if let Some(Value::Object(m)) = &address_country {
                address_country = m.get("name").cloned().or_else(|| m.get("@id").cloned());
            }
            let country_value = clean(&value_to_str(&address_country)).to_lowercase();
            is_us = ["us", "usa", "united states", "united states of america"]
                .contains(&country_value.as_str());
        }
        if is_us {
            let region_code = region_code_strip_re()
                .replace(&region.to_uppercase(), "")
                .to_string();
            if let Some(state) = lookup(US_STATE_ABBREVIATIONS, &region_code) {
                return state.to_string();
            }
            for state in us_state_names() {
                if region.to_lowercase() == state.to_lowercase() {
                    return state.to_string();
                }
            }
        } else if let Some(region_name) = UK_REGIONS
            .iter()
            .find(|c| region.to_lowercase() == c.to_lowercase())
        {
            return region_name.to_string();
        }
    }
    String::new()
}

fn value_to_str(value: &Option<Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(v) => schema::py_str(v),
    }
}

/// Port of `extract_state_region`.
pub fn extract_state_region(dom: &ExtractOutput, country: &str, html: &str) -> String {
    let location_kind = match country_kind(country) {
        Some(k) => k,
        None => return String::new(),
    };

    // (raw_location, explicit_label)
    let mut candidates: Vec<(String, bool)> = Vec::new();
    for text in &dom.li_texts {
        let text = clean(text);
        if let Some(caps) = location_label_re().captures(&text) {
            candidates.push((caps[1].to_string(), true));
        }
    }
    for text in &dom.address_texts {
        let text = clean(text);
        if !text.is_empty() {
            candidates.push((text, true));
        }
    }

    let bio = extract_bio_text(html);
    let current_region = extract_current_state_region(&bio, country);
    if !current_region.is_empty() {
        return current_region;
    }
    for caps in residence_re().captures_iter(&bio) {
        candidates.push((caps[1].to_string(), false));
    }

    for (raw_location, explicit_label) in candidates {
        let location = strip_location_trail(&clean(&raw_location));
        if location.is_empty() {
            continue;
        }
        if location_kind == "us" {
            for state in us_state_names() {
                if contains_word(&location, state) {
                    return state.to_string();
                }
            }
            let abbreviation_text = if explicit_label {
                location.clone()
            } else {
                raw_location.clone()
            };
            let mut abbreviation = state_abbrev_zip_re()
                .captures(&abbreviation_text)
                .map(|c| c[1].to_string());
            if explicit_label && abbreviation.is_none() {
                abbreviation = state_fullmatch_re()
                    .captures(&abbreviation_text)
                    .map(|c| c[1].to_string());
            }
            if let Some(abbr) = abbreviation {
                return lookup(US_STATE_ABBREVIATIONS, &abbr.to_uppercase())
                    .unwrap_or("")
                    .to_string();
            }
        } else {
            for region in UK_REGIONS {
                if contains_word(&location, region) {
                    return region.to_string();
                }
            }
        }
    }
    String::new()
}

// -------------------------------------------------------------------------- social
/// Port of `extract_social`: the four redirect URLs exactly as shown.
pub fn extract_social(dom: &ExtractOutput) -> Map<String, Value> {
    let mut out: Map<String, Value> = Map::new();
    for key in SOCIAL_KEYS {
        out.insert(key.to_string(), json!(""));
    }
    for anchor in &dom.anchors {
        let href = clean(&anchor.href);
        if href.is_empty() {
            continue;
        }
        for (key, pat) in social_patterns() {
            if pat.is_match(&href) && out[*key].as_str().unwrap_or("").is_empty() {
                out.insert((*key).to_string(), json!(href));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------- bio
/// Port of `_extract_bio_text`: the text after BIOGRAPHY, tags stripped.
pub fn extract_bio_text(html: &str) -> String {
    let m = match bio_re().find(html) {
        Some(m) => m,
        None => return String::new(),
    };
    let end_chars = html[..m.end()].chars().count();
    let mut chunk = char_slice(html, end_chars, end_chars + 8000);
    for stop in [
        "page-menu",
        "bookListingTab",
        "id=\"contactUsTab\"",
        "heading-box",
    ] {
        if let Some(idx) = chunk.find(stop) {
            if idx > 0 {
                chunk = chunk[..idx].to_string();
            }
        }
    }
    clean(&tag_re().replace_all(&chunk, " "))
}

fn bio_has_ownership_cue(bio: &str, start: usize, end: usize) -> bool {
    let left = char_slice(bio, start.saturating_sub(70), start);
    let right = char_slice(bio, end, end + 45);
    ownership_re().is_match(&left) || ownership_re().is_match(&right)
}

/// All boundary-valid `_DOMAIN_RE` matches as `(raw_domain, char_start, char_end)`.
fn domain_matches(bio: &str) -> Vec<(String, usize, usize)> {
    let mut hits = Vec::new();
    let re = domain_re();
    let mut from = 0;
    while from <= bio.len() {
        let m = match re.find_at(bio, from) {
            Some(m) => m,
            None => break,
        };
        let start = m.start();
        let end = m.end();
        let before_ok = start == 0 || !is_domain_before(bio[..start].chars().next_back().unwrap());
        let after_ok = end >= bio.len() || !is_domain_after(bio[end..].chars().next().unwrap());
        if before_ok && after_ok {
            hits.push((
                m.as_str().to_string(),
                bio[..start].chars().count(),
                bio[..end].chars().count(),
            ));
            from = end;
        } else {
            // Mirror the engine: retry one character later.
            from = start + bio[start..].chars().next().unwrap().len_utf8();
        }
    }
    hits
}

/// The Python lookbehind `(?<![\w@.\-])`.
fn is_domain_before(c: char) -> bool {
    is_word_char(c) || c == '@' || c == '.'
}

/// The Python lookahead `(?![\w-])`.
fn is_domain_after(c: char) -> bool {
    is_word_char(c) || c == '-'
}

/// Port of `extract_website` -> `(url, source)`, `("", "")` when none.
pub fn extract_website(dom: &ExtractOutput, html: &str) -> (String, String) {
    // 1) A real outbound link on the profile is the strongest signal.
    for anchor in &dom.anchors {
        let href = clean(&anchor.href);
        if !is_http(&href) {
            continue;
        }
        if is_personal_host(&host(&href)) {
            return (href, "link".to_string());
        }
    }

    // 2) / 3) Biography free-text.
    let bio = extract_bio_text(html);
    if !bio.is_empty() {
        for caps in url_in_bio_re().captures_iter(&bio) {
            let group = caps.get(1).unwrap().as_str();
            let full = caps.get(0).unwrap().as_str();
            let trimmed = group.trim_end_matches(['.', ',', ';', ')']);
            let full_url = if full.to_lowercase().starts_with("https://") {
                format!("https://{trimmed}")
            } else {
                format!("http://{trimmed}")
            };
            if is_personal_host(&host(&full_url)) {
                return (full_url, "bio".to_string());
            }
        }

        for (raw_dom, start, end) in domain_matches(&bio) {
            let h = host(&format!("https://{raw_dom}"));
            if !is_personal_host(&h) {
                continue;
            }
            if raw_dom.to_lowercase().starts_with("www.") || bio_has_ownership_cue(&bio, start, end)
            {
                return (
                    format!("https://{}", raw_dom.to_lowercase()),
                    "bio".to_string(),
                );
            }
        }
    }

    // Keep the author's own AllAuthor microsite as a usable website link.
    for anchor in &dom.anchors {
        let href = clean(&anchor.href);
        if !is_http(&href) {
            continue;
        }
        let h = host(&href);
        if h.ends_with(".allauthor.com") && h != "media.allauthor.com" {
            return (href, "allauthor_microsite".to_string());
        }
    }

    (String::new(), String::new())
}

fn is_http(href: &str) -> bool {
    let lower = href.to_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn anchor_is_declared_website(anchor: &AnchorItem) -> bool {
    let title = clean(&anchor.title).to_lowercase();
    if title.contains("website") {
        return true;
    }
    anchor.html.to_lowercase().contains("fa-globe")
}

/// Port of `extract_microsite_website`: an external site linked from a microsite.
pub fn extract_microsite_website(html: &str, microsite_url: &str) -> String {
    let dom = extract_dom(html, microsite_url);

    let resolve = |anchor: &AnchorItem| -> String {
        let href = clean(&anchor.href);
        if href.is_empty() {
            return String::new();
        }
        let lower = href.to_lowercase();
        if lower.starts_with("mailto:") || lower.starts_with("tel:") {
            return String::new();
        }
        urljoin(microsite_url, &href)
    };

    // 1. The website the author themselves declared (globe icon).
    let primary: &[AnchorItem] = if !dom.social_icon_anchors.is_empty() {
        &dom.social_icon_anchors
    } else {
        &dom.anchors
    };
    for anchor in primary {
        if !anchor_is_declared_website(anchor) {
            continue;
        }
        let url = resolve(anchor);
        if !url.is_empty() && is_declared_website_host(&host(&url)) {
            return url;
        }
    }

    // 2. Otherwise accept any external personal-website link.
    let mut preferred: Vec<&AnchorItem> = Vec::new();
    preferred.extend(dom.info_anchors.iter());
    preferred.extend(dom.contact_anchors.iter());
    if preferred.is_empty() {
        preferred.extend(dom.anchors.iter());
    }
    for anchor in preferred {
        let url = resolve(anchor);
        if !url.is_empty() && is_personal_host(&host(&url)) {
            return url;
        }
    }
    String::new()
}

/// `urllib.parse.urljoin` for the absolute/root-relative cases a microsite link
/// uses. Falls back to `href` unchanged when it carries a scheme or is not a
/// plain relative reference.
fn urljoin(base: &str, href: &str) -> String {
    if href.contains("://") || href.starts_with("//") {
        return href.to_string();
    }
    if let Some(rest) = base.splitn(2, "://").nth(1) {
        let scheme = &base[..base.len() - rest.len() - 3];
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if href.starts_with('/') {
            return format!("{scheme}://{authority}{href}");
        }
        // Relative path: replace the final segment of the base path.
        let base_path = match rest.find(['?', '#']) {
            Some(i) => &rest[..i],
            None => rest,
        };
        let dir = match base_path.rfind('/') {
            Some(i) => &base_path[..=i],
            None => "/",
        };
        return format!("{scheme}://{authority}{dir}{href}");
    }
    href.to_string()
}

// -------------------------------------------------------------------- parse_profile
/// Port of `parse_profile`. Every field is present; missing values are empty.
pub fn parse_profile(html: &str, source_url: &str) -> Record {
    let dom = extract_dom(html, source_url);

    let name = extract_name(&dom);
    let country_raw = extract_country(&dom);
    let mut state_region = extract_state_region(&dom, &country_raw, html);
    let mut state_region_method = "profile_biography";
    if state_region.is_empty() {
        state_region = extract_structured_state_region(html, &country_raw);
        if !state_region.is_empty() {
            state_region_method = "profile_json_ld_address";
        }
    }
    let book_title = extract_book_title(&dom);
    let social = extract_social(&dom);
    let (listed_website, website_source) = extract_website(&dom, html);

    let page_text = clean(&dom.page_text);
    let contacts =
        phonemail::extract_contacts_from_html(html, &page_text, &phonemail::DEFAULT_REGIONS);

    let phone_status = if !contacts.phone.is_empty() {
        "found"
    } else if !contacts.raw_phone.is_empty() {
        "failed"
    } else {
        "not_found"
    };
    let phone_method = match contacts.phone_source.as_str() {
        "json_ld" => "profile_json_ld",
        "tel" => "profile_tel",
        "labelled_text" | "page_text" => "profile_text",
        _ => {
            if !contacts.raw_phone.is_empty() && contacts.phone.is_empty() {
                "phone_validation"
            } else {
                "profile_html"
            }
        }
    };

    let email_status = if !contacts.email.is_empty() {
        "found"
    } else if !contacts.raw_email.is_empty() {
        "failed"
    } else {
        "not_found"
    };
    let mut email_method = match contacts.email_source.as_str() {
        "mailto" => "profile_mailto",
        "json_ld" => "profile_json_ld",
        "obfuscated_text" => "profile_obfuscated_text",
        "labelled_text" | "page_text" => "profile_text",
        _ => "",
    }
    .to_string();
    if email_method.is_empty() && contacts.raw_email.contains('@') {
        email_method = if mailto_anywhere_re().is_match(html) {
            "profile_mailto"
        } else {
            "profile_text"
        }
        .to_string();
        if contacts.email.is_empty() {
            email_method = "email_validation".to_string();
        }
    } else if email_method.is_empty() {
        email_method = "profile_html".to_string();
    }

    let website_is_microsite = website_source == "allauthor_microsite";
    let website_status = if website_is_microsite {
        "not_checked"
    } else if !listed_website.is_empty() {
        "found"
    } else {
        "not_found"
    };
    let website_method = match website_source.as_str() {
        "link" => "profile_link",
        "bio" => "profile_biography",
        "allauthor_microsite" => "profile_microsite_link",
        _ => "profile_html",
    };

    let state_region_status = if state_region.is_empty() {
        "not_found"
    } else {
        "found"
    };

    let mut field_evidence: Map<String, Value> = Map::new();
    field_evidence.insert(
        "website_url".into(),
        json!({
            "status": website_status,
            "checks": [make_field_evidence(website_status, source_url, website_method, &listed_website, "", &page_text, "")],
        }),
    );
    field_evidence.insert(
        "email".into(),
        json!({
            "status": email_status,
            "checks": [make_field_evidence(email_status, source_url, &email_method, &contacts.email, &contacts.raw_email, &page_text, "")],
        }),
    );
    field_evidence.insert(
        "phone".into(),
        json!({
            "status": phone_status,
            "checks": [make_field_evidence(phone_status, source_url, phone_method, &contacts.phone, &contacts.raw_phone, &page_text, "")],
        }),
    );
    field_evidence.insert(
        "state_region".into(),
        json!({
            "status": state_region_status,
            "checks": [make_field_evidence(state_region_status, source_url, state_region_method, &state_region, "", &page_text, "")],
        }),
    );

    // The contact-selection helpers read plain records; build the small inputs.
    let contact_input: Record = {
        let mut m = Map::new();
        m.insert("phone".into(), json!(contacts.phone));
        m.insert("email".into(), json!(contacts.email));
        m
    };
    let contact = schema::select_contact(&contact_input);
    let web_profiles = schema::format_web_profiles(&social);
    let email_or_contact_input: Record = {
        let mut m = Map::new();
        m.insert("email".into(), json!(contacts.email));
        for (k, v) in &social {
            m.insert(k.clone(), v.clone());
        }
        m
    };
    let email_or_contact = schema::select_email_or_contact(&email_or_contact_input);

    let handle = handle_re()
        .captures(source_url)
        .map(|c| c[1].to_string())
        .unwrap_or_default();

    let has_website = i64::from(schema::has_website_from_url(Some(&listed_website)));
    let needs_book_lookup = if book_title.is_empty() { 1 } else { 0 };

    let mut record: Record = Map::new();
    record.insert("source_url".into(), json!(source_url));
    record.insert("handle".into(), json!(handle));
    record.insert("name".into(), json!(name));
    record.insert("country_raw".into(), json!(country_raw));
    record.insert("country".into(), json!(""));
    record.insert("state_region".into(), json!(state_region));
    record.insert(
        "field_evidence".into(),
        json!(py_json_dumps(&Value::Object(field_evidence))),
    );
    record.insert("phone".into(), json!(contacts.phone));
    record.insert("email".into(), json!(contacts.email));
    record.insert("facebook".into(), social["facebook"].clone());
    record.insert("instagram".into(), social["instagram"].clone());
    record.insert("x".into(), social["x"].clone());
    record.insert("linkedin".into(), social["linkedin"].clone());
    record.insert("listed_website".into(), json!(listed_website));
    record.insert("website_source".into(), json!(website_source));
    record.insert("website_url".into(), json!(listed_website));
    record.insert("website_status".into(), json!(""));
    record.insert("has_website".into(), json!(has_website));
    record.insert("book_title".into(), json!(book_title));
    record.insert("contact".into(), json!(contact));
    record.insert("web_profiles".into(), json!(web_profiles));
    record.insert("email_or_contact".into(), json!(email_or_contact));
    record.insert("needs_book_lookup".into(), json!(needs_book_lookup));
    record.insert("review_status".into(), json!("pending"));
    record.insert("edited_fields".into(), json!("[]"));
    record.insert("notes".into(), json!(contacts.notes));
    record.insert("http_status".into(), json!(200));
    record.insert("is_lead".into(), json!(0));
    record.insert("skip_reason".into(), json!(""));
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_domain(text: &str) -> String {
        domain_matches(text)
            .first()
            .map(|(d, _, _)| d.clone())
            .unwrap_or_default()
    }

    #[test]
    fn domain_regex_matches_python() {
        assert_eq!(first_domain("myrettarobens.com"), "myrettarobens.com");
        assert_eq!(
            first_domain("visit www.mysite.co.uk now"),
            "www.mysite.co.uk"
        );
        assert_eq!(first_domain("see blog.example.com"), "blog.example.com");
        assert_eq!(first_domain("com"), "");
        assert_eq!(first_domain("myretta"), "");
        assert_eq!(first_domain("version 1.2 released"), "");
        assert_eq!(first_domain("mail me at bob@example.com"), "");
    }

    #[test]
    fn personal_host_matches_python() {
        assert!(!is_personal_host("lloydlofthouse.allauthor.com"));
        assert!(!is_personal_host("allauthor.com"));
        assert!(!is_personal_host("media.allauthor.com"));
        assert!(!is_personal_host("facebook.com"));
        assert!(!is_personal_host("smile.amazon.com"));
        assert!(!is_personal_host("amazon.ca"));
        assert!(!is_personal_host("www.amazon.com.au"));
        assert!(is_personal_host("myrettarobens.com"));
        assert!(is_personal_host("www.mysite.co.uk"));
        assert!(!is_personal_host(""));
    }

    #[test]
    fn host_and_clean_match_python() {
        assert_eq!(host("https://MySite.com/path"), "mysite.com");
        assert_eq!(host("https://www.mysite.com/"), "mysite.com");
        assert_eq!(host("mysite.com"), "");
        assert_eq!(clean("  Kath\nleen  Stone "), "Kath leen Stone");
        assert_eq!(clean(""), "");
    }

    #[test]
    fn social_patterns_match_python() {
        let pats = social_patterns();
        let lookup = |k: &str| pats.iter().find(|(n, _)| *n == k).unwrap().1.clone();
        assert!(lookup("facebook").is_match("https://allauthor.com/fb/211004/"));
        assert!(lookup("x").is_match("https://allauthor.com/tw/91166/"));
        assert!(lookup("instagram").is_match("https://allauthor.com/insta/16056/"));
        assert!(lookup("linkedin").is_match("https://allauthor.com/ln/211004/"));
        assert!(!lookup("facebook").is_match("https://www.facebook.com/allauthorpage"));
        assert!(!lookup("x").is_match("https://x.com/someone"));
    }

    #[test]
    fn name_country_state_helpers_match_python() {
        let html = r#"
        <html><body>
        <h1 class="product_title" itemprop="name">Jane Doe <i class="AuthorBadgeLarge"></i></h1>
        <ul class="profileinfo">
          <li>Country: <span itemprop='nationality'>United Kingdom</span></li>
          <li>Books: <span>3</span></li>
        </ul>
        </body></html>
        "#;
        let dom = extract_dom(html, "https://allauthor.com/author/janedoe/");
        assert_eq!(extract_name(&dom), "Jane Doe");
        assert_eq!(extract_country(&dom), "United Kingdom");
        assert_eq!(extract_state_region(&dom, "United Kingdom", html), "");

        let labeled = extract_dom("<ul><li>State: CA</li></ul>", "");
        let address = extract_dom("<address>Los Angeles, CA 90001</address>", "");
        assert_eq!(
            extract_state_region(&address, "United States", ""),
            "California"
        );
        assert_eq!(
            extract_state_region(&labeled, "United States", ""),
            "California"
        );

        let us_html = r#"
        <html><body>
        <div>BIOGRAPHY</div>
        <p class="author-desc">She lives in Virginia Beach, VA with her family.</p>
        <div class="page-menu">Books</div>
        </body></html>
        "#;
        let us = extract_dom(us_html, "");
        assert_eq!(
            extract_state_region(&us, "United States", us_html),
            "Virginia"
        );

        assert_eq!(
            extract_current_state_region(
                "Author Abigail Aaronson is based in Georgia—she is an Atlanta native who still calls the city home.",
                "USA"
            ),
            "Georgia"
        );
        assert_eq!(
            extract_current_state_region(
                "Abigail is an Atlanta native who still calls the city home.",
                "USA"
            ),
            "Georgia"
        );
        assert_eq!(
            extract_current_state_region("She was born in Georgia and now lives in London.", "USA"),
            ""
        );
        assert_eq!(
            extract_current_state_region("She is based in Georgia.", "UNKNOWN"),
            ""
        );

        let uk_html = r#"
        <html><body>
        <div>BIOGRAPHY</div>
        <p class="author-desc">He resides in Cardiff, Wales with his family.</p>
        <div class="page-menu">Books</div>
        </body></html>
        "#;
        let uk = extract_dom(uk_html, "");
        assert_eq!(
            extract_state_region(&uk, "United Kingdom", uk_html),
            "Wales"
        );

        let history_html = r#"
        <html><body>
        <div>BIOGRAPHY</div>
        <p class="author-desc">She was born in Texas and later moved abroad.</p>
        <div class="page-menu">Books</div>
        </body></html>
        "#;
        let history = extract_dom(history_html, "");
        assert_eq!(
            extract_state_region(&history, "United States", history_html),
            ""
        );
    }

    #[test]
    fn structured_and_json_ld_region_match_python() {
        assert_eq!(
            extract_structured_state_region(
                r#"<script type="application/ld+json">
                {"address":{"addressCountry":"US","addressRegion":"US-CA"}}
                </script>"#,
                ""
            ),
            "California"
        );
    }

    #[test]
    fn parse_profile_matches_the_python_test_suite() {
        let html = r#"
        <html><body>
        <h1 class="product_title" itemprop="name">Jane Doe <i class="AuthorBadgeLarge"></i></h1>
        <ul class="profileinfo">
          <li>Country: <span itemprop='nationality'>United Kingdom</span></li>
          <li>Books: <span>3</span></li>
        </ul>
        <p>Contact Author on:<span>
          <a href="https://allauthor.com/fb/111/">Facebook</a>,
          <a href="https://allauthor.com/tw/111/">Twitter</a>
        </span></p>
        </body></html>
        "#;
        let rec = parse_profile(html, "https://allauthor.com/author/janedoe/");
        assert_eq!(rec["phone"], "");
        assert_eq!(rec["email"], "");
        assert_eq!(rec["listed_website"], "");
        assert_eq!(rec["handle"], "janedoe");
        assert_eq!(rec["facebook"], "https://allauthor.com/fb/111/");
        assert_eq!(rec["x"], "https://allauthor.com/tw/111/");
        assert_eq!(rec["instagram"], "");
        let evidence: Value =
            serde_json::from_str(rec["field_evidence"].as_str().unwrap()).unwrap();
        assert_eq!(evidence["website_url"]["status"], "not_found");
        assert_eq!(evidence["email"]["status"], "not_found");
        assert_eq!(
            evidence["email"]["checks"][0]["source_url"],
            "https://allauthor.com/author/janedoe/"
        );

        let location_record = parse_profile(
            r#"
            <html><body>
            <h1 class="product_title">Test Author</h1>
            <ul><li>Country: <span itemprop='nationality'>United States</span></li></ul>
            <div>BIOGRAPHY</div>
            <p class="author-desc">She lives in Virginia Beach, VA with her family.</p>
            <div class="page-menu">Books</div>
            </body></html>
            "#,
            "https://allauthor.com/author/test/",
        );
        assert_eq!(location_record["state_region"], "Virginia");

        let structured_location = parse_profile(
            r#"
            <html><body>
            <h1 class="product_title">Structured Author</h1>
            <ul><li>Country: <span itemprop='nationality'>United States</span></li></ul>
            <script type="application/ld+json">
            {"@type":"Person","address":{"@type":"PostalAddress","addressRegion":"CA"}}
            </script>
            </body></html>
            "#,
            "https://allauthor.com/author/structured/",
        );
        assert_eq!(structured_location["state_region"], "California");
        let ev: Value =
            serde_json::from_str(structured_location["field_evidence"].as_str().unwrap()).unwrap();
        assert_eq!(
            ev["state_region"]["checks"][0]["method"],
            "profile_json_ld_address"
        );

        let contact_html = r#"
        <html><body>
        <h1 class="product_title">Contact Author</h1>
        <a href="mailto:writer@janedoe.net">Email</a>
        <p>Message me on WhatsApp at +1 (518) 760-5516.</p>
        </body></html>
        "#;
        let contact_rec =
            parse_profile(contact_html, "https://allauthor.com/author/contactauthor/");
        assert_eq!(contact_rec["email"], "writer@janedoe.net");
        assert_eq!(contact_rec["phone"], "+15187605516");
        let cev: Value =
            serde_json::from_str(contact_rec["field_evidence"].as_str().unwrap()).unwrap();
        assert_eq!(cev["email"]["status"], "found");
        assert_eq!(cev["phone"]["status"], "found");
        assert_eq!(cev["email"]["checks"][0]["method"], "profile_mailto");

        let bio_url = parse_profile(
            r#"
            <html><body>
            <h1 class="product_title">Pat Adeff</h1>
            <div>BIOGRAPHY</div>
            <p>She loves coffee. https://www.patadeff.com</p>
            <div id="bookListingTab"></div>
            </body></html>
            "#,
            "https://allauthor.com/author/patadeff/",
        );
        assert_eq!(bio_url["listed_website"], "https://www.patadeff.com");

        let bio_pub = parse_profile(
            r#"
            <html><body>
            <h1 class="product_title">Kathleen Stone</h1>
            <div>BIOGRAPHY</div>
            <p>Her work has appeared in Apolloslyre.com, Trails.com, Livestrong.com.</p>
            <div id="bookListingTab"></div>
            </body></html>
            "#,
            "https://allauthor.com/author/kstone/",
        );
        assert_eq!(bio_pub["listed_website"], "");
    }
}
