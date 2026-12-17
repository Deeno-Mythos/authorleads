//! Port of `authorleads/schema.py`: spreadsheet columns, the `has_website`
//! rule, and contact / web-profile selection used by the exporter, storage and
//! UI. Kept in one place so the Rust port cannot drift from Python.

use serde_json::{json, Value};

use super::Record;

/// One spreadsheet column. Mirrors `SPREADSHEET_COLUMNS` entries in Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column {
    pub key: &'static str,
    pub label: &'static str,
    pub width: u32,
    pub editable: bool,
}

/// Priority order for social/web profile links.
pub const SOCIAL_PRIORITY: [&str; 4] = ["facebook", "instagram", "x", "linkedin"];

pub const SPREADSHEET_COLUMNS: [Column; 11] = [
    Column {
        key: "name",
        label: "Author Name",
        width: 26,
        editable: true,
    },
    Column {
        key: "book_title",
        label: "Book Title",
        width: 38,
        editable: true,
    },
    Column {
        key: "contact",
        label: "Contact",
        width: 28,
        editable: true,
    },
    Column {
        key: "web_profiles",
        label: "Web_profiles",
        width: 44,
        editable: true,
    },
    Column {
        key: "country",
        label: "Country",
        width: 12,
        editable: true,
    },
    Column {
        key: "state_region",
        label: "State / Region",
        width: 20,
        editable: false,
    },
    Column {
        key: "website_url",
        label: "Website URL",
        width: 38,
        editable: true,
    },
    Column {
        key: "website_status",
        label: "Site status",
        width: 14,
        editable: false,
    },
    Column {
        key: "field_evidence",
        label: "Evidence",
        width: 58,
        editable: false,
    },
    Column {
        key: "source_url",
        label: "Source URL",
        width: 40,
        editable: false,
    },
    Column {
        key: "scraped_at",
        label: "Scraped At",
        width: 24,
        editable: false,
    },
];

/// Column labels in `SPREADSHEET_COLUMNS` order.
pub fn column_labels() -> Vec<&'static str> {
    SPREADSHEET_COLUMNS.iter().map(|c| c.label).collect()
}

/// Column keys in `SPREADSHEET_COLUMNS` order.
pub fn column_keys() -> Vec<&'static str> {
    SPREADSHEET_COLUMNS.iter().map(|c| c.key).collect()
}

/// Deterministic website rule: `true` when a website URL is present.
pub fn has_website_from_url(website_url: Option<&str>) -> bool {
    !website_url.unwrap_or("").trim().is_empty()
}

/// Mirror of Python `str(value)` for the small set of types that reach a record.
/// Arrays/objects fall back to compact JSON (Python would `repr`).
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python truthiness for a JSON value (`None`, `False`, `0`, `""`, `[]`, `{}` are falsy).
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `"" if raw is None else str(raw)` -- the rule used when mapping a record to
/// a spreadsheet cell.
fn row_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(v) => py_str(v),
    }
}

/// `str(record.get(key) or "").strip()` -- falsy (missing/None/""/0/[]) becomes "".
fn trimmed_field(record: &Record, key: &str) -> String {
    match record.get(key) {
        Some(v) if truthy(v) => py_str(v).trim().to_string(),
        _ => String::new(),
    }
}

/// Python `mapping.get("status", "not_checked")` -- absent -> default, present-null -> "None".
fn status_of(mapping: &serde_json::Map<String, Value>) -> String {
    match mapping.get("status") {
        None => "not_checked".to_string(),
        Some(v) => py_str(v),
    }
}

/// Return phone if present, else email if present, else "".
///
/// Never guesses or fabricates a phone number or email address.
pub fn select_contact(record: &Record) -> String {
    let phone = trimmed_field(record, "phone");
    if !phone.is_empty() {
        return phone;
    }
    trimmed_field(record, "email")
}

/// All non-empty social/web profile URLs (FB, IG, X, LinkedIn), in priority order.
pub fn format_web_profiles(record: &Record) -> String {
    let mut urls: Vec<String> = Vec::new();
    for key in SOCIAL_PRIORITY {
        let url = trimmed_field(record, key);
        if !url.is_empty() && !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls.join(" | ")
}

/// Explicit email, else first available social URL, else "".
pub fn select_email_or_contact(record: &Record) -> String {
    let email = trimmed_field(record, "email");
    if !email.is_empty() {
        return email;
    }
    for key in SOCIAL_PRIORITY {
        let url = trimmed_field(record, key);
        if !url.is_empty() {
            return url;
        }
    }
    String::new()
}

/// Take the first `n` characters (Python `s[:n]` is char-based, not byte-based).
fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Render bounded, source-linked evidence for CSV/XLSX exports.
pub fn format_field_evidence(record: &Record) -> String {
    let parsed: Value = match record.get("field_evidence") {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(s)) if s.is_empty() => json!({}),
        Some(Value::String(s)) => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(_) => return String::new(),
        },
        Some(v) => v.clone(),
    };
    let evidence = match parsed {
        Value::Object(map) => map,
        _ => return String::new(),
    };

    let fields = ["website_url", "email", "phone", "contact", "state_region"];
    let mut lines: Vec<String> = Vec::new();
    for field in fields {
        let detail = match evidence.get(field) {
            Some(Value::Object(d)) => d,
            _ => {
                lines.push(format!("{field}: not_checked"));
                continue;
            }
        };
        // Python `detail.get("checks", [])`: absent -> default empty list ->
        // fall through to the status-only line. Present but non-list -> skip.
        let checks = match detail.get("checks") {
            None => {
                lines.push(format!("{field}: {}", status_of(detail)));
                continue;
            }
            Some(Value::Array(c)) => c,
            Some(_) => continue,
        };
        if checks.is_empty() {
            lines.push(format!("{field}: {}", status_of(detail)));
            continue;
        }
        // Python `checks[-3:]` -- the most recent three, in original order.
        let start = checks.len().saturating_sub(3);
        for check in &checks[start..] {
            let check = match check {
                Value::Object(c) => c,
                _ => continue,
            };
            let mut parts = vec![format!("{field}: {}", status_of(check))];
            if let Some(m) = check.get("method") {
                if truthy(m) {
                    parts.push(format!("method={}", py_str(m)));
                }
            }
            if let Some(u) = check.get("source_url") {
                if truthy(u) {
                    parts.push(py_str(u));
                }
            }
            if let Some(v) = check.get("value") {
                if truthy(v) {
                    parts.push(format!("value={}", take_chars(&py_str(v), 180)));
                }
            }
            if let Some(e) = check.get("excerpt") {
                if truthy(e) {
                    parts.push(take_chars(&py_str(e), 180));
                }
            }
            if let Some(err) = check.get("error") {
                if truthy(err) {
                    parts.push(take_chars(&py_str(err), 180));
                }
            }
            lines.push(parts.join(" | "));
        }
    }
    lines.join("\n")
}

/// Map a record to a list of strings in `SPREADSHEET_COLUMNS` order.
pub fn record_to_spreadsheet_row(record: &Record) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(SPREADSHEET_COLUMNS.len());
    for col in SPREADSHEET_COLUMNS {
        match col.key {
            "contact" => {
                let val = trimmed_field(record, "contact");
                out.push(if val.is_empty() {
                    select_contact(record)
                } else {
                    val
                });
            }
            "web_profiles" => {
                let val = trimmed_field(record, "web_profiles");
                out.push(if val.is_empty() {
                    format_web_profiles(record)
                } else {
                    val
                });
            }
            "field_evidence" => out.push(format_field_evidence(record)),
            key => out.push(row_str(record.get(key))),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(v: Value) -> Record {
        match v {
            Value::Object(m) => m,
            _ => panic!("record must be a JSON object"),
        }
    }

    #[test]
    fn has_website_rule() {
        assert!(!has_website_from_url(None));
        assert!(!has_website_from_url(Some("")));
        assert!(!has_website_from_url(Some("   ")));
        assert!(has_website_from_url(Some("https://me.com")));
    }

    #[test]
    fn contact_prefers_phone_then_email() {
        assert_eq!(
            select_contact(&rec(json!({"phone": "+15551230000"}))),
            "+15551230000"
        );
        assert_eq!(select_contact(&rec(json!({"email": "a@b.com"}))), "a@b.com");
        assert_eq!(
            select_contact(&rec(json!({"phone": "+15551230000", "email": "a@b.com"}))),
            "+15551230000"
        );
        assert_eq!(select_contact(&rec(json!({}))), "");
    }

    #[test]
    fn web_profiles_priority_order() {
        let r = rec(json!({
            "linkedin": "https://li/x",
            "facebook": "https://fb/x",
            "instagram": "https://ig/x",
        }));
        assert_eq!(
            format_web_profiles(&r),
            "https://fb/x | https://ig/x | https://li/x"
        );
    }

    #[test]
    fn email_or_contact_falls_back_to_social() {
        assert_eq!(
            select_email_or_contact(&rec(
                json!({"email": "a@b.com", "facebook": "https://fb/x"})
            )),
            "a@b.com"
        );
        assert_eq!(
            select_email_or_contact(&rec(json!({"facebook": "https://fb/x"}))),
            "https://fb/x"
        );
        assert_eq!(select_email_or_contact(&rec(json!({}))), "");
    }

    #[test]
    fn spreadsheet_row_order_and_mapping() {
        let r = rec(json!({
            "name": "Ada",
            "book_title": "Notes",
            "email": "ada@writersite.net",
            "country": "UK",
            "website_url": "https://ada.example.net",
            "source_url": "https://allauthor.com/author/ada/",
            "scraped_at": "2026-01-01T00:00:00",
        }));
        let row = record_to_spreadsheet_row(&r);
        assert_eq!(row.len(), SPREADSHEET_COLUMNS.len());
        assert_eq!(row[0], "Ada");
        assert_eq!(row[1], "Notes");
        assert_eq!(row[2], "ada@writersite.net"); // contact falls back to email
        assert_eq!(row[4], "UK");
        assert_eq!(row[6], "https://ada.example.net");
    }

    #[test]
    fn field_evidence_renders_recent_checks() {
        let evidence = json!({
            "email": {"status": "found", "checks": [
                {"status": "miss", "method": "profile"},
                {"status": "found", "method": "mailto", "source_url": "https://x", "value": "a@b.com"}
            ]},
            "phone": {"status": "not_checked"}
        })
        .to_string();
        let out = format_field_evidence(&rec(json!({"field_evidence": evidence})));
        assert!(out.contains("email: found | method=mailto | https://x | value=a@b.com"));
        assert!(out.contains("phone: not_checked"));
    }

    #[test]
    fn field_evidence_tolerates_garbage() {
        assert_eq!(
            format_field_evidence(&rec(json!({"field_evidence": "not json"}))),
            ""
        );
        assert_eq!(
            format_field_evidence(&rec(json!({"field_evidence": "[1,2]"}))),
            ""
        );
        assert_eq!(
            format_field_evidence(&rec(json!({"field_evidence": true}))),
            ""
        );
    }
}
