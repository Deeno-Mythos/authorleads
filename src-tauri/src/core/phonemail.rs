//! Port of the contact-quality predicates in `authorleads/phonemail.py`.
//!
//! Python's `phonenumbers` / `email_validator` trust the *syntax* of the
//! allauthor template filler (`+445551234567` parses as valid E.164) and of
//! placeholder/role mailboxes (`john.doe@example.com`, `admin@…`,
//! `support@webuzo.com`). These predicates reject those artifacts on every
//! extraction path; they are pure string logic and port to Rust without the
//! `pylibphonenumber` / `email-validator` dependencies.
//!
//! Generic greeting/inbox aliases (`hello@`, `info@`, `contact@`) are
//! deliberately NOT rejected -- those are commonly an author's real primary
//! inbox. Only system/administrative mailboxes are.

use std::sync::OnceLock;

use regex::Regex;

/// Telemetry/monitoring domains (e.g. Wix sites embed Sentry DSNs).
pub const TELEMETRY_EMAIL_DOMAINS: &[&str] = &[
    "sentry.io",
    "sentry.wixpress.com",
    "sentry-next.wixpress.com",
    "wixpress.com",
];

/// Reserved/documentation placeholder domains (RFC 2606 plus site-builder defaults).
pub const PLACEHOLDER_EMAIL_DOMAINS: &[&str] = &[
    "example.com",
    "example.org",
    "example.net",
    "example.edu",
    "domain.com",
    "mysite.com",
    "yourdomain.com",
    "your-site.com",
    "test.com",
    "localhost",
    "invalid",
];

/// Hosting/control-panel vendor addresses that leak into a page footer.
pub const PLATFORM_EMAIL_DOMAINS: &[&str] = &["webuzo.com"];

/// Email-system and administrative mailboxes: valid syntax, never an actionable
/// personal contact. Greeting aliases (`hello`, `info`, `contact`) are excluded.
pub const ROLE_LOCAL_PARTS: &[&str] = &[
    "admin",
    "administrator",
    "root",
    "sysadmin",
    "postmaster",
    "webmaster",
    "hostmaster",
    "abuse",
    "noreply",
    "no-reply",
    "no_reply",
    "donotreply",
    "do-not-reply",
    "do_not_reply",
    "mailer-daemon",
    "mailerdaemon",
    "bounce",
    "bounces",
    "notifications",
    "notification",
];

/// Template placeholder local parts ("your name", "example", "john.doe").
pub const PLACEHOLDER_LOCAL_PARTS: &[&str] = &[
    "example",
    "user",
    "username",
    "yourname",
    "your.name",
    "your-email",
    "your.email",
    "name",
    "firstname",
    "lastname",
    "fullname",
    "someone",
    "test",
    "demo",
    "john.doe",
    "jane.doe",
    "email",
    "you",
];

/// Straight-line / repeated-digit dummy numbers that parse as valid E.164
/// (e.g. +445551234567, the allauthor template filler).
pub const FILLER_PHONE_SEQUENCES: &[&str] = &[
    "5551234567",
    "555123456",
    "55512345",
    "1234567890",
    "0123456789",
    "123456789",
    "12345678",
    "1234567",
];

/// Case-insensitive host equality or subdomain match (`host == d || endswith("." + d)`).
fn domain_matches(host: &str, domains: &[&str]) -> bool {
    let host = host.trim().to_lowercase();
    domains
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Split `address` at the last `@` (Python `rpartition("@")`) -> (local, host).
/// `host` is empty when there is no `@`.
fn split_at_last(address: &str) -> (String, String) {
    let trimmed = address.trim();
    match trimmed.rfind('@') {
        Some(i) => (trimmed[..i].to_string(), trimmed[i + 1..].to_string()),
        None => (trimmed.to_string(), String::new()),
    }
}

/// A 32-character hex local part is a Sentry/Wix public key, not a mailbox.
fn is_telemetry_local(local: &str) -> bool {
    local.len() == 32 && local.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn is_telemetry_email(address: &str) -> bool {
    let (local, host) = split_at_last(address);
    if host.is_empty() {
        return false;
    }
    domain_matches(&host, TELEMETRY_EMAIL_DOMAINS) || is_telemetry_local(&local)
}

pub fn is_placeholder_email(address: &str) -> bool {
    let (local, host) = split_at_last(address);
    if host.is_empty() {
        return false;
    }
    domain_matches(&host, PLACEHOLDER_EMAIL_DOMAINS)
        || PLACEHOLDER_LOCAL_PARTS.contains(&local.to_lowercase().as_str())
}

pub fn is_role_email(address: &str) -> bool {
    let (local, host) = split_at_last(address);
    if host.is_empty() {
        return false;
    }
    ROLE_LOCAL_PARTS.contains(&local.to_lowercase().as_str())
}

pub fn is_platform_email(address: &str) -> bool {
    let (_, host) = split_at_last(address);
    !host.is_empty() && domain_matches(&host, PLATFORM_EMAIL_DOMAINS)
}

/// True when an address is telemetry, a placeholder, a role mailbox, or a
/// platform/vendor artifact -- i.e. never an actionable author contact.
pub fn is_rejectable_email(address: &str) -> bool {
    is_telemetry_email(address)
        || is_placeholder_email(address)
        || is_role_email(address)
        || is_platform_email(address)
}

/// True for dummy/placeholder numbers (repeated or straight-line digits).
pub fn is_filler_phone(value: &str) -> bool {
    let digits: Vec<char> = value.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 7 {
        return false;
    }
    // `re.fullmatch(r"(\d)\1{6,}", digits)` -- a single digit repeated 7+ times.
    let first = digits[0];
    if digits.iter().all(|&c| c == first) {
        return true;
    }
    let joined: String = digits.iter().collect();
    if FILLER_PHONE_SEQUENCES
        .iter()
        .any(|seq| joined.ends_with(seq))
    {
        return true;
    }
    // `len(set(digits[-9:])) <= 2`.
    let start = digits.len().saturating_sub(9);
    let mut seen: Vec<char> = Vec::new();
    for &c in &digits[start..] {
        if !seen.contains(&c) {
            seen.push(c);
        }
    }
    seen.len() <= 2
}

// ---------------------------------------------------------------- extraction
//
// Port of the extraction half of `authorleads/phonemail.py`. Python leaned on
// `phonenumbers` (a libphonenumber port) and `email-validator`; this port
// reimplements the subset the scraper needs as pure string logic, matching the
// existing convention in this module. Address validation is syntax-only (never
// a network/DNS check); phone validation is region-aware for US/GB. Carrier
// metadata judgements are out of scope -- the golden fixtures pin the supported
// cases, and on real allauthor profiles contacts are empty anyway.

/// One extraction result. Field order matches the Python `ContactResult`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContactResult {
    pub email: String,
    pub phone: String,
    pub notes: String,
    pub raw_email: String,
    pub raw_phone: String,
    pub email_source: String,
    pub phone_source: String,
}

impl ContactResult {
    /// Ordered `serde_json` object (Python dataclass field order).
    pub fn to_dict(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        map.insert("email".into(), self.email.clone().into());
        map.insert("phone".into(), self.phone.clone().into());
        map.insert("notes".into(), self.notes.clone().into());
        map.insert("raw_email".into(), self.raw_email.clone().into());
        map.insert("raw_phone".into(), self.raw_phone.clone().into());
        map.insert("email_source".into(), self.email_source.clone().into());
        map.insert("phone_source".into(), self.phone_source.clone().into());
        map
    }
}

/// Default fallback regions, in order: `("US", "GB")`.
pub const DEFAULT_REGIONS: [&str; 2] = ["US", "GB"];

fn email_pat(index: usize) -> &'static Regex {
    static P0: OnceLock<Regex> = OnceLock::new();
    static P1: OnceLock<Regex> = OnceLock::new();
    if index == 0 {
        P0.get_or_init(|| {
            Regex::new(
                r"(?i)\b(?:e-?mail)\s*[:\-]\s*([A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,})\b",
            )
            .unwrap()
        })
    } else {
        P1.get_or_init(|| {
            Regex::new(
                r"(?i)\bcontact\s*(?:e-?mail|address)\s*[:\-]\s*([A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,})\b",
            )
            .unwrap()
        })
    }
}

fn phone_pat(index: usize) -> &'static Regex {
    static P0: OnceLock<Regex> = OnceLock::new();
    static P1: OnceLock<Regex> = OnceLock::new();
    if index == 0 {
        P0.get_or_init(|| {
            Regex::new(
                r"(?i)\b(?:phone|mobile|tel|telephone|cell)\s*(?:number|no\.?|#)?\s*[:\-]\s*(\+?[\d][\d\s().\-]{6,}\d)",
            )
            .unwrap()
        })
    } else {
        P1.get_or_init(|| {
            Regex::new(
                r"(?i)\bcontact\s*(?:number|phone|no\.?)\s*[:\-]\s*(\+?[\d][\d\s().\-]{6,}\d)",
            )
            .unwrap()
        })
    }
}

fn plain_email_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\b([A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,})\b").unwrap())
}

fn mailto_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?i)href\s*=\s*["']mailto:([^"'?#]+)"#).unwrap())
}

fn tel_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?i)href\s*=\s*["']tel:([^"'?#]+)"#).unwrap())
}

pub(crate) fn json_ld_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?is)<script\b[^>]*type\s*=\s*['"]application/ld\+json['"][^>]*>(.*?)</script\s*>"#,
        )
        .unwrap()
    })
}

fn obfuscated_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)([A-Z0-9._%+\-]+)\s*(?:\[at\]|\(at\)|\{at\}|\s+at\s+)\s*([A-Z0-9\-]+(?:(?:\s*(?:\[dot\]|\(dot\)|\{dot\}|\s+dot\s+)\s*)[A-Z0-9\-]+)+)",
        )
        .unwrap()
    })
}

fn dot_word_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)\s*(?:\[dot\]|\(dot\)|\{dot\}|\s+dot\s+)\s*").unwrap())
}

fn phone_candidate_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\+?[\d][\d\s().\-]{6,}\d").unwrap())
}

/// Decode the handful of HTML entities that can hide an address (`&#64;`,
/// `&amp;`, `&colon;`, ...). Mirrors `html.unescape` for the entities seen in
/// profile markup.
pub fn html_unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text.as_bytes()[i] == b'&' {
            if let Some(rel) = text[i..].find(';') {
                if let Some(ch) = decode_entity(&text[i + 1..i + rel]) {
                    out.push(ch);
                    i += rel + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        "colon" => Some(':'),
        "dot" => Some('.'),
        "commat" | "at" | "#64" => Some('@'),
        other => {
            let (radix, digits) = if let Some(hex) = other
                .strip_prefix("#x")
                .or_else(|| other.strip_prefix("#X"))
            {
                (16, hex)
            } else if let Some(dec) = other.strip_prefix('#') {
                (10, dec)
            } else {
                return None;
            };
            u32::from_str_radix(digits, radix)
                .ok()
                .and_then(char::from_u32)
        }
    }
}

/// `A-Za-z0-9.!#$%&'*+/=?^_`{|}~-` -- the atext set `email-validator` accepts.
fn is_atext(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '.' | '!'
                | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '/'
                | '='
                | '?'
                | '^'
                | '_'
                | '`'
                | '{'
                | '|'
                | '}'
                | '~'
                | '-'
        )
}

/// Port of `validate_email_syntax`: syntax-only validation, then the
/// placeholder/role/platform gatekeeper. Returns the normalised address
/// (local preserved, domain lowercased) or `""`.
pub fn validate_email_syntax(address: &str) -> String {
    let address = address.trim();
    if address.is_empty() {
        return String::new();
    }
    let at = match address.rfind('@') {
        Some(i) => i,
        None => return String::new(),
    };
    let local = &address[..at];
    let domain = &address[at + 1..];
    if local.is_empty() || local.len() > 64 || domain.is_empty() {
        return String::new();
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return String::new();
    }
    if !local.chars().all(is_atext) {
        return String::new();
    }
    if !valid_domain(domain) {
        return String::new();
    }
    let normalized = format!("{}@{}", local, domain.to_lowercase());
    if is_rejectable_email(&normalized) {
        return String::new();
    }
    normalized
}

fn valid_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return false;
        }
    }
    // Top-level label must be alphabetic and at least two characters.
    let tld = labels[labels.len() - 1];
    tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

fn rstrip_punct(value: &str) -> String {
    value.trim_end_matches(['.', ',', ';', ')']).to_string()
}

/// Port of `extract_emails`: published addresses, decoding `[at]`/`[dot]`
/// obfuscations, rejecting telemetry/placeholder/role/platform addresses.
pub fn extract_emails(text: &str) -> Vec<String> {
    let decoded = html_unescape(text);
    let obf = obfuscated_re();
    let dot = dot_word_re();
    let decoded = obf
        .replace_all(&decoded, |caps: &regex::Captures| {
            let g1 = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let g2 = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            format!("{}@{}", g1, dot.replace_all(g2, "."))
        })
        .into_owned();

    let mut found: Vec<String> = Vec::new();
    let push = |value: &str, found: &mut Vec<String>| {
        let value = rstrip_punct(value);
        if !value.is_empty() && !is_rejectable_email(&value) && !found.contains(&value) {
            found.push(value);
        }
    };
    for pat in [email_pat(0), email_pat(1)] {
        for caps in pat.captures_iter(&decoded) {
            push(&caps[1], &mut found);
        }
    }
    for caps in plain_email_re().captures_iter(&decoded) {
        push(&caps[1], &mut found);
    }
    found
}

/// Port of `extract_phones`: explicitly-labelled phone strings, in order.
pub fn extract_phones(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for pat in [phone_pat(0), phone_pat(1)] {
        for caps in pat.captures_iter(text) {
            let value = rstrip_punct(&caps[1]);
            if !value.is_empty() && !is_filler_phone(&value) && !found.contains(&value) {
                found.push(value);
            }
        }
    }
    found
}

/// Plausibility gate for an already-international number (`+`-prefixed).
fn plausible_e164(digits: &str) -> bool {
    (7..=15).contains(&digits.len()) && !digits.starts_with('0')
}

/// Normalise a *national* digit string for a known region to E.164.
fn national_to_e164(digits: &str, region: &str) -> Option<String> {
    match region {
        "US" => {
            if digits.len() == 10 {
                Some(format!("+1{digits}"))
            } else if digits.len() == 11 && digits.starts_with('1') {
                Some(format!("+{digits}"))
            } else {
                None
            }
        }
        "GB" => {
            if digits.len() == 11 && digits.starts_with('0') {
                Some(format!("+44{}", &digits[1..]))
            } else if digits.len() == 10 {
                Some(format!("+44{digits}"))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Port of `normalize_phone`: returns `(e164, notes)`. Filler numbers are
/// dropped entirely; an unparseable value keeps the raw text in `notes`.
pub fn normalize_phone(raw: &str, regions: &[&str]) -> (String, String) {
    let candidate = raw.trim();
    if candidate.is_empty() {
        return (String::new(), String::new());
    }
    if is_filler_phone(candidate) {
        return (String::new(), String::new());
    }
    let digits: String = candidate.chars().filter(|c| c.is_ascii_digit()).collect();
    if candidate.starts_with('+') {
        if plausible_e164(&digits) {
            return (format!("+{digits}"), String::new());
        }
    } else {
        for region in regions {
            if let Some(e164) = national_to_e164(&digits, region) {
                return (e164, String::new());
            }
        }
    }
    (String::new(), candidate.to_string())
}

fn normalize_phone_default(raw: &str) -> (String, String) {
    normalize_phone(raw, &DEFAULT_REGIONS)
}

/// Port of `extract_contacts`: pull phone/email out of rendered page text.
pub fn extract_contacts(page_text: &str) -> ContactResult {
    let mut out = ContactResult::default();

    let emails = extract_emails(page_text);
    if let Some(first) = emails.first() {
        out.raw_email = first.clone();
        out.email = validate_email_syntax(first);
        if !out.email.is_empty() {
            out.email_source = if plain_email_re().find(page_text).is_none() {
                "obfuscated_text".to_string()
            } else if [email_pat(0), email_pat(1)]
                .iter()
                .any(|p| p.find(page_text).is_some())
            {
                "labelled_text".to_string()
            } else {
                "page_text".to_string()
            };
        }
    }

    let phones = extract_phones(page_text);
    if let Some(first) = phones.first() {
        out.raw_phone = first.clone();
        let (e164, notes) = normalize_phone_default(first);
        out.phone = e164;
        out.notes = notes;
        out.phone_source = "labelled_text".to_string();
    }

    out
}

fn walk_json(value: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            out.push(value.clone());
            for child in map.values() {
                walk_json(child, out);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                walk_json(child, out);
            }
        }
        _ => {}
    }
}

fn json_ld_objects(html: &str) -> Vec<serde_json::Value> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    for caps in json_ld_re().captures_iter(html) {
        let raw = html_unescape(caps[1].trim());
        if let Ok(data) = serde_json::from_str::<serde_json::Value>(&raw) {
            let mut walked = Vec::new();
            walk_json(&data, &mut walked);
            items.extend(walked);
        }
    }
    items
}

fn json_ld_contacts(html: &str, regions: &[&str]) -> ContactResult {
    let mut out = ContactResult::default();
    for item in json_ld_objects(html) {
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        if out.email.is_empty() {
            if let Some(serde_json::Value::String(raw_email)) = obj.get("email") {
                let candidate = extract_emails(raw_email)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| raw_email.trim().to_string());
                if !is_rejectable_email(&candidate) {
                    out.raw_email = candidate;
                    out.email = validate_email_syntax(&out.raw_email);
                    if !out.email.is_empty() {
                        out.email_source = "json_ld".to_string();
                    }
                }
            }
        }
        if out.phone.is_empty() {
            let raw_phone =
                obj.get("telephone")
                    .or_else(|| obj.get("phone"))
                    .and_then(|v| match v {
                        serde_json::Value::String(s) => Some(s.clone()),
                        _ => None,
                    });
            if let Some(raw_phone) = raw_phone {
                out.raw_phone = raw_phone.trim().to_string();
                let (phone, notes) = normalize_phone(&out.raw_phone, regions);
                out.phone = phone;
                out.notes = notes;
                if !out.phone.is_empty() {
                    out.phone_source = "json_ld".to_string();
                }
            }
        }
        if !out.email.is_empty() && !out.phone.is_empty() {
            return out;
        }
    }
    out
}

/// Port of `extract_contacts_from_html`: mailto:, tel:, JSON-LD, labelled text
/// and a page-text fallback, in that priority order.
pub fn extract_contacts_from_html(html: &str, page_text: &str, regions: &[&str]) -> ContactResult {
    let mut out = ContactResult::default();

    for caps in mailto_re().captures_iter(html) {
        let raw = caps[1].trim().to_string();
        let valid = validate_email_syntax(&raw);
        if !valid.is_empty() && !is_rejectable_email(&valid) {
            out.raw_email = raw;
            out.email = valid;
            out.email_source = "mailto".to_string();
            break;
        }
    }

    for caps in tel_re().captures_iter(html) {
        let raw = caps[1].trim().to_string();
        let (e164, notes) = normalize_phone(&raw, regions);
        if !e164.is_empty() {
            out.raw_phone = raw;
            out.phone = e164;
            out.phone_source = "tel".to_string();
            break;
        }
        if !notes.is_empty() && out.notes.is_empty() {
            out.raw_phone = raw;
            out.notes = notes;
        }
    }

    if out.email.is_empty() || (out.phone.is_empty() && out.notes.is_empty()) {
        let structured = json_ld_contacts(html, regions);
        if out.email.is_empty() && !structured.email.is_empty() {
            out.email = structured.email;
            out.raw_email = structured.raw_email;
            out.email_source = structured.email_source;
        }
        if out.phone.is_empty() {
            if !structured.phone.is_empty() {
                out.phone = structured.phone;
                out.raw_phone = structured.raw_phone;
                out.phone_source = structured.phone_source;
            } else if out.notes.is_empty() && !structured.notes.is_empty() {
                out.notes = structured.notes;
                out.raw_phone = structured.raw_phone;
            }
        }
    }

    if out.email.is_empty() || (out.phone.is_empty() && out.notes.is_empty()) {
        let text_res = extract_contacts(page_text);
        if out.email.is_empty() && !text_res.email.is_empty() {
            out.email = text_res.email;
            out.raw_email = text_res.raw_email;
            out.email_source = text_res.email_source;
        }
        if out.phone.is_empty() {
            if !text_res.phone.is_empty() {
                out.phone = text_res.phone;
                out.raw_phone = text_res.raw_phone;
                out.notes = String::new();
                out.phone_source = text_res.phone_source;
            } else if out.notes.is_empty() && !text_res.notes.is_empty() {
                out.notes = text_res.notes;
                out.raw_phone = text_res.raw_phone;
            }
        }
    }

    // Fallback on personal websites: plain email in the page text.
    if out.email.is_empty() && !page_text.is_empty() {
        for caps in plain_email_re().captures_iter(page_text) {
            let valid = validate_email_syntax(&caps[1]);
            if !valid.is_empty() && !is_rejectable_email(&valid) {
                out.raw_email = caps[1].to_string();
                out.email = valid;
                out.email_source = "page_text".to_string();
                break;
            }
        }
    }

    // Fallback: scan the page text for a phone-shaped number valid for a region.
    if out.phone.is_empty() && !page_text.is_empty() {
        if let Some((raw, e164)) = first_phone_in_text(page_text, regions) {
            out.raw_phone = raw;
            out.phone = e164;
            out.notes = String::new();
            out.phone_source = "page_text".to_string();
            return out;
        }
    }

    out
}

/// The `PhoneNumberMatcher` fallback: the first `region`-valid number in text.
fn first_phone_in_text(text: &str, regions: &[&str]) -> Option<(String, String)> {
    for m in phone_candidate_re().find_iter(text) {
        let raw = m.as_str();
        let start = m.start();
        let end = m.end();
        if start > 0 {
            let prev = text[..start].chars().next_back().unwrap();
            if prev.is_ascii_digit() {
                continue;
            }
        }
        if end < text.len() {
            let next = text[end..].chars().next().unwrap();
            if next.is_ascii_digit() {
                continue;
            }
        }
        let (e164, _notes) = normalize_phone(raw, regions);
        if !e164.is_empty() {
            return Some((raw.to_string(), e164));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_placeholders_and_roles() {
        assert!(is_rejectable_email("john.doe@example.com"));
        assert!(is_rejectable_email("admin@author-site.com"));
        assert!(is_rejectable_email("support@webuzo.com"));
        assert!(is_rejectable_email("noreply@author-site.com"));
        assert!(is_rejectable_email("webmaster@writer.net"));
    }

    #[test]
    fn keeps_generic_author_inboxes() {
        // Real author inboxes -- must stay valid.
        assert!(!is_rejectable_email("hello@author-site.com"));
        assert!(!is_rejectable_email("contact@commonpath.com"));
        assert!(!is_rejectable_email("info@writersite.net"));
        assert!(!is_rejectable_email("ada@writersite.net"));
    }

    #[test]
    fn rejects_telemetry_addresses() {
        assert!(is_rejectable_email("8c40e3f4abcd@sentry.io"));
        assert!(is_rejectable_email(
            "deadbeefdeadbeefdeadbeefdeadbeef@somesite.com"
        )); // 32 hex
        assert!(is_rejectable_email("a@wixpress.com"));
        assert!(!is_rejectable_email(
            "deadbeefdeadbeefdeadbeefdeadbeeg@somesite.com"
        )); // 31 hex + g
    }

    #[test]
    fn phone_filler_detection() {
        assert!(is_filler_phone("+445551234567"));
        assert!(is_filler_phone("555-123-4567"));
        assert!(is_filler_phone("1111111"));
        assert!(!is_filler_phone("+15551230000"));
        assert!(!is_filler_phone(""));
        assert!(!is_filler_phone("12345")); // too short to judge
    }
}
