//! Port of `authorleads/directory.py`: enumeration of author profile handles.
//!
//! allauthor.com exposes a JSON directory endpoint used by its own /authors/
//! page. Each row's HTML cell contains the profile URL, so the handle can be
//! read straight out of the payload without any listing-page pagination.
//!
//! The pure half (payload -> handles, the site country strings, the retry
//! policy) lives at the top; the HTTP half below it goes through
//! [`crate::core::fetch`] instead of shelling out to `rust-scraper.exe`.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::core::config::Settings;
use crate::core::fetch;

pub const ENDPOINT: &str = "https://allauthor.com/getAuthorDirectory.php";

/// The directory's own sort order — newest packages first, matching the site's
/// /authors/ listing.
pub const ORDERBY: &str = "order by package desc, listDateTime desc, addDateTime desc";

/// Bounded retry for the directory endpoint. allauthor rate-limits it, so a
/// single transient failure must not abort the whole run.
pub const RETRY_ATTEMPTS: u32 = 4;
/// Seconds before the first retry (doubles each attempt).
pub const RETRY_BACKOFF: f64 = 2.0;
/// Cap for the exponential backoff.
pub const RETRY_BACKOFF_MAX: f64 = 30.0;
/// How long each backoff slice waits before re-polling `should_continue`.
const RETRY_POLL: f64 = 0.25;

/// Raised when the allauthor directory endpoint cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryError(pub String);

impl std::fmt::Display for DirectoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DirectoryError {}

/// Map our normalized targets onto the site's own country strings.
///
/// Mirrors `COUNTRY_QUERY.get(code, code)` -- an unknown code passes through.
pub fn country_query(code: &str) -> &str {
    match code {
        "USA" => "United States",
        "UK" => "United Kingdom",
        other => other,
    }
}

/// Delay before retry `attempt` (1-based), matching
/// `min(RETRY_BACKOFF * 2 ** (attempt - 1), RETRY_BACKOFF_MAX)`.
pub fn retry_delay(attempt: u32) -> f64 {
    let shift = attempt.saturating_sub(1).min(16);
    (RETRY_BACKOFF * (1u64 << shift) as f64).min(RETRY_BACKOFF_MAX)
}

fn handle_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"https://allauthor\.com/author/([^/"'\\]+)/?"#)
            .expect("static allauthor URL regex is valid")
    })
}

/// Extract the author handles referenced by a directory payload.
pub fn handles_from_payload(payload: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let rows = match payload.get("aaData") {
        Some(Value::Array(rows)) => rows,
        _ => return out,
    };
    for row in rows {
        // `cells = row if isinstance(row, list) else [row]`
        match row {
            Value::Array(cells) => {
                for cell in cells {
                    push_handle(cell, &mut out);
                }
            }
            other => push_handle(other, &mut out),
        }
    }
    out
}

fn push_handle(cell: &Value, out: &mut Vec<String>) {
    let text = match cell {
        Value::String(s) => s,
        _ => return,
    };
    if let Some(caps) = handle_re().captures(text) {
        if let Some(handle) = caps.get(1) {
            out.push(handle.as_str().to_string());
        }
    }
}

/// `int(payload.get("iTotalRecords") or 0)`, returning 0 on any failure.
pub fn total_for_payload(payload: &Value) -> i64 {
    match payload.get("iTotalRecords") {
        None | Some(Value::Null) => 0,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(_)) => 0,
        Some(_) => 0,
    }
}

fn rows_in_payload(payload: &Value) -> usize {
    payload
        .get("aaData")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// The request body, in the same key order as the Python dict (so the
/// urlencoded bytes match the sidecar's request exactly).
pub fn form_body(country: &str, start: usize, length: usize) -> Vec<(String, String)> {
    vec![
        ("orderby".to_string(), ORDERBY.to_string()),
        ("genre".to_string(), String::new()),
        ("type".to_string(), "a".to_string()),
        ("country".to_string(), country.to_string()),
        ("start".to_string(), start.to_string()),
        ("length".to_string(), length.to_string()),
    ]
}

fn request_headers(settings: &Settings) -> Vec<(String, String)> {
    vec![
        ("User-Agent".to_string(), settings.user_agent.clone()),
        (
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        ),
        (
            "Accept".to_string(),
            "application/json, text/javascript, */*; q=0.01".to_string(),
        ),
        ("X-Requested-With".to_string(), "XMLHttpRequest".to_string()),
        (
            "Referer".to_string(),
            "https://allauthor.com/authors/".to_string(),
        ),
    ]
}

/// `_post`: one page of the directory (POST + JSON parse).
pub async fn fetch_page(
    settings: &Settings,
    country: &str,
    start: usize,
    length: usize,
) -> Result<Value, DirectoryError> {
    let response = fetch::post_url(
        ENDPOINT,
        Some(&form_body(country, start, length)),
        None,
        request_headers(settings),
        settings.timeout,
        0,
        None,
        true,
    )
    .await;

    if let Some(err) = response.get("error").and_then(|v| v.as_str()) {
        if !err.is_empty() {
            return Err(DirectoryError(format!("directory fetch failed: {err}")));
        }
    }
    let status = response.get("status").and_then(|v| v.as_i64()).unwrap_or(0);
    if status != 200 {
        return Err(DirectoryError(format!("directory returned HTTP {status}")));
    }
    let body = response
        .get("html")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    serde_json::from_str(if body.is_empty() { "{}" } else { body })
        .map_err(|_| DirectoryError(format!("directory returned non-JSON ({status})")))
}

/// `_post_retry`: `fetch_page` with bounded exponential backoff.
///
/// Retries transient failures so a rate-limit blip cannot abort the run. The
/// wait is sliced and polls `should_continue` so Stop/Pause stays responsive.
/// Returns a [`DirectoryError`] only after every attempt has failed.
pub async fn fetch_page_retry(
    settings: &Settings,
    country: &str,
    start: usize,
    length: usize,
    should_continue: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<Value, DirectoryError> {
    let mut last: Option<DirectoryError> = None;
    for attempt in 1..=RETRY_ATTEMPTS {
        match fetch_page(settings, country, start, length).await {
            Ok(payload) => return Ok(payload),
            Err(err) => {
                last = Some(err);
                if attempt >= RETRY_ATTEMPTS {
                    break;
                }
                let delay = retry_delay(attempt);
                let mut remaining = delay;
                while remaining > 0.0 {
                    if let Some(guard) = should_continue {
                        if !guard() {
                            return Err(DirectoryError(
                                "stopped during directory retry".to_string(),
                            ));
                        }
                    }
                    let slice = remaining.min(RETRY_POLL);
                    tokio::time::sleep(Duration::from_secs_f64(slice)).await;
                    remaining -= slice;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| DirectoryError("directory fetch failed".to_string())))
}

/// `iter_handles`: walk every country page and hand back deduped
/// `(handle, country)` pairs, capped by `limit`.
///
/// `throttle` is awaited before each directory request; each yielded handle is
/// processed before the next page so profile and directory requests serialize.
pub async fn enumerate<F, Fut, H, HandleFut>(
    settings: &Settings,
    countries: &[String],
    limit: Option<usize>,
    page_size: usize,
    mut throttle: F,
    should_continue: Option<&(dyn Fn() -> bool + Sync)>,
    mut on_handle: H,
) -> Result<(), DirectoryError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
    H: FnMut(String, String) -> HandleFut,
    HandleFut: Future<Output = ()>,
{
    use std::collections::HashSet;

    let mut seen: HashSet<String> = HashSet::new();
    let mut yielded = 0usize;

    for code in countries {
        let site_country = country_query(code);
        let mut start = 0usize;
        loop {
            if !throttle().await {
                return Ok(());
            }

            let mut batch = page_size;
            if let Some(cap) = limit {
                let remaining = cap.saturating_sub(yielded);
                if remaining == 0 {
                    return Ok(());
                }
                batch = batch.min(remaining);
            }

            let payload =
                fetch_page_retry(settings, site_country, start, batch, should_continue).await?;
            let handles = handles_from_payload(&payload);
            if handles.is_empty() {
                break;
            }

            for handle in &handles {
                if !seen.insert(handle.clone()) {
                    continue;
                }
                if should_continue.is_some_and(|guard| !guard()) {
                    return Ok(());
                }
                on_handle(handle.clone(), code.to_string()).await;
                yielded += 1;
                if let Some(cap) = limit {
                    if yielded >= cap {
                        return Ok(());
                    }
                }
            }

            // Each directory row can repeat its author URL in several cells.
            // Advance by consumed rows, not extracted URL matches, or pages
            // will be skipped when the endpoint duplicates those links.
            start += rows_in_payload(&payload);
            let total = total_for_payload(&payload);
            if start as i64 >= total {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn country_codes_pass_through() {
        assert_eq!(country_query("USA"), "United States");
        assert_eq!(country_query("UK"), "United Kingdom");
        assert_eq!(country_query("Canada"), "Canada");
    }

    #[test]
    fn backoff_doubles_then_caps() {
        assert_eq!(retry_delay(1), 2.0);
        assert_eq!(retry_delay(2), 4.0);
        assert_eq!(retry_delay(3), 8.0);
        assert_eq!(retry_delay(4), 16.0);
        assert_eq!(retry_delay(5), 30.0); // capped
    }

    #[test]
    fn extracts_handles_from_rows() {
        let payload = json!({
            "aaData": [
                ["<a href=\"https://allauthor.com/author/a1/\">x</a>"],
                ["<div data-href='https://allauthor.com/author/a2'>y</div>"],
                ["no handle here"],
                ["<a href=\"https://allauthor.com/books/z\">z</a>"],
            ],
            "iTotalRecords": "2",
        });
        assert_eq!(handles_from_payload(&payload), vec!["a1", "a2"]);
        assert_eq!(total_for_payload(&payload), 2);
    }

    #[test]
    fn tolerates_missing_fields() {
        assert!(handles_from_payload(&json!({})).is_empty());
        assert!(handles_from_payload(&json!({"aaData": null})).is_empty());
        assert_eq!(total_for_payload(&json!({})), 0);
        assert_eq!(total_for_payload(&json!({"iTotalRecords": ""})), 0);
        assert_eq!(total_for_payload(&json!({"iTotalRecords": "nope"})), 0);
    }

    #[test]
    fn form_body_matches_the_python_dict_order() {
        let body = form_body("United States", 100, 50);
        assert_eq!(
            fetch::urlencode(&body),
            "orderby=order+by+package+desc%2C+listDateTime+desc%2C+addDateTime+desc\
             &genre=&type=a&country=United+States&start=100&length=50"
        );
    }

    #[test]
    fn directory_errors_display_their_message() {
        let err = DirectoryError("directory returned HTTP 429".to_string());
        assert_eq!(err.to_string(), "directory returned HTTP 429");
    }
}
