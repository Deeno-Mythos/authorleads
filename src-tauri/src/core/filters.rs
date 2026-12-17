//! Port of `authorleads/filters.py`: country normalisation and the lead
//! decision.
//!
//! Rules:
//!   * Keep only country in {USA, UK}
//!   * Every USA/UK author is saved and tagged via `has_website`
//!     ('Has website' / 'No website'); a listed site never skips a lead.
//!   * Dedupe by source_url -> enforced by UNIQUE(source_url) in SQLite

use serde_json::Value;

use super::schema::has_website_from_url;
use super::Record;

pub const TARGET_COUNTRIES: [&str; 2] = ["USA", "UK"];

const US_ALIASES: [&str; 7] = [
    "united states",
    "united states of america",
    "usa",
    "u.s.a.",
    "us",
    "u.s.",
    "america",
];

const UK_ALIASES: [&str; 9] = [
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

/// Map a published country string to `USA` | `UK` | `OTHER` | `UNKNOWN`.
pub fn normalise_country(raw: &str) -> &'static str {
    let value = raw.trim().to_lowercase();
    if value.is_empty() {
        return "UNKNOWN";
    }
    if US_ALIASES.contains(&value.as_str()) {
        return "USA";
    }
    if UK_ALIASES.contains(&value.as_str()) {
        return "UK";
    }
    "OTHER"
}

/// Return `(is_lead, skip_reason)`. `skip_reason` is `""` when `is_lead == 1`.
pub fn decide(country: &str, _listed_website: &str) -> (i64, String) {
    if !TARGET_COUNTRIES.contains(&country) {
        let shown = if country.is_empty() {
            "UNKNOWN"
        } else {
            country
        };
        return (0, format!("country={shown}"));
    }
    (1, String::new())
}

/// `str(record.get(key) or "")` for the string-ish values a record holds.
fn value_or_empty(record: &Record, key: &str) -> String {
    match record.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Fill `country`, `has_website`, `is_lead` and `skip_reason` in place.
pub fn apply(record: &mut Record) {
    let country = normalise_country(&value_or_empty(record, "country_raw"));

    // `record.get("website_url") or record.get("listed_website") or ""`, stripped.
    let mut website_url = value_or_empty(record, "website_url");
    if website_url.is_empty() {
        website_url = value_or_empty(record, "listed_website");
    }
    let website_url = website_url.trim().to_string();

    let (is_lead, skip_reason) = decide(country, &website_url);
    record.insert("country".into(), Value::String(country.into()));
    record.insert("website_url".into(), Value::String(website_url.clone()));
    record.insert(
        "has_website".into(),
        Value::Number(
            if has_website_from_url(Some(&website_url)) {
                1
            } else {
                0
            }
            .into(),
        ),
    );
    record.insert("is_lead".into(), Value::Number(is_lead.into()));
    record.insert("skip_reason".into(), Value::String(skip_reason));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rec(v: Value) -> Record {
        match v {
            Value::Object(m) => m,
            _ => panic!("record must be a JSON object"),
        }
    }

    #[test]
    fn country_normalisation() {
        assert_eq!(normalise_country("United States"), "USA");
        assert_eq!(normalise_country("United Kingdom"), "UK");
        assert_eq!(normalise_country("USA"), "USA");
        assert_eq!(normalise_country("UK"), "UK");
        assert_eq!(normalise_country("England"), "UK");
        assert_eq!(normalise_country("Scotland"), "UK");
        assert_eq!(normalise_country("Romania"), "OTHER");
        assert_eq!(normalise_country("Australia"), "OTHER");
        assert_eq!(normalise_country(""), "UNKNOWN");
        assert_eq!(normalise_country("   "), "UNKNOWN");
        assert_eq!(normalise_country("united states"), "USA");
    }

    #[test]
    fn lead_decision() {
        assert_eq!(decide("USA", ""), (1, String::new()));
        assert_eq!(decide("UK", ""), (1, String::new()));
        assert_eq!(decide("USA", "https://x.com/a"), (1, String::new()));
        assert_eq!(decide("OTHER", ""), (0, "country=OTHER".to_string()));
        assert_eq!(decide("UNKNOWN", ""), (0, "country=UNKNOWN".to_string()));
        assert_eq!(
            decide("OTHER", "https://a.com"),
            (0, "country=OTHER".to_string())
        );
        assert_eq!(decide("USA", "   "), (1, String::new()));
    }

    #[test]
    fn apply_fills_record() {
        let mut r = rec(json!({"country_raw": "United States", "listed_website": ""}));
        apply(&mut r);
        assert_eq!(r["country"], json!("USA"));
        assert_eq!(r["has_website"], json!(0));
        assert_eq!(r["is_lead"], json!(1));
        assert_eq!(r["skip_reason"], json!(""));

        let mut r2 =
            rec(json!({"country_raw": "United Kingdom", "listed_website": "https://me.com"}));
        apply(&mut r2);
        assert_eq!(r2["country"], json!("UK"));
        assert_eq!(r2["has_website"], json!(1));
        assert_eq!(r2["website_url"], json!("https://me.com"));
        assert_eq!(r2["is_lead"], json!(1));
        assert_eq!(r2["skip_reason"], json!(""));
    }
}
