//! Port of `authorleads/dual_llm.py` -- dual LFM2 model layer: System 1
//! triage+extraction, System 2 escalation+synthesis.
//!
//! Both models are served by a *single* llama.cpp router addressed by name
//! through its OpenAI-compatible endpoint (`{llm_url}/v1/chat/completions`).
//! Python used `urllib.request`; this port uses `reqwest`, so every call is
//! `async`. The prompt text, JSON schemas and the null-normalisation rules are
//! reproduced verbatim, so the model sees byte-identical input.
//!
//! Hard rule (mirrors the rest of the pipeline): a model may only return a
//! value that is *explicitly present* in the supplied page text. Anything
//! absent comes back as an empty string from the grammar and is normalised to
//! `None` here -- never guessed, never inferred.

use std::time::Duration;

use serde_json::{json, Map, Value};

use super::schema::{py_str, truthy};
use crate::store::py_json_dumps;

/// Strings a small model may emit to mean "no value present".
pub const NULLISH: [&str; 10] = [
    "",
    "null",
    "none",
    "n/a",
    "na",
    "nil",
    "undefined",
    "-",
    "--",
    "unknown",
];

// --------------------------------------------------------------------------
// Prompt constants (byte-identical to dual_llm.py)
// --------------------------------------------------------------------------

pub const SYSTEM1_PROMPT: &str = concat!(
    "You are a strict information extraction engine for a lead-generation ",
    "crawler working on AllAuthor author profile pages.\n",
    "You are given the clean Markdown text of ONE web page.\n",
    "\n",
    "Do two things in a single answer:\n",
    "1. CLASSIFY: decide whether the page is an author profile page. An author ",
    "profile page is a page about one specific author (their biography, books, ",
    "or contact details). A book listing, a search result page, a shop, a blog ",
    "post or an error page is NOT an author profile.\n",
    "2. EXTRACT exactly these fields:\n",
    "   author_name      - the author's full name, as written.\n",
    "   country          - the author's country, as written on the page.\n",
    "   state            - the author's US state or UK region, as written.\n",
    "   personal_website - a link to the author's OWN website (not social ",
    "media, not a retailer, not a review site).\n",
    "   contact_page_url - a link to a contact page on the author's OWN site ",
    "(never a social profile).\n",
    "   social_links     - every social profile link (facebook, instagram, x / ",
    "twitter, linkedin, tiktok, youtube) found on the page.\n",
    "\n",
    "The page text may end with a \"LINKS ON THIS PAGE:\" list. Every URL in ",
    "that list is present on the page and is the best source for ",
    "personal_website, contact_page_url and social_links. Lines marked ",
    "\"social:\" are the author's own social profiles; use only those for ",
    "social_links.\n",
    "\n",
    "RULES (mandatory):\n",
    "- Use ONLY text that literally appears in the provided page. Copy values ",
    "verbatim.\n",
    "- If a value is not explicitly present, return an EMPTY STRING for it. ",
    "Never guess, infer, expand, or invent emails, states, names or URLs.\n",
    "- Never turn a navigation link, a footer link or another author's link into ",
    "this author's website.\n",
    "- Set confidence to \"low\" when the page is only partly readable, ",
    "ambiguous, or you are unsure of the classification; otherwise \"high\".\n",
    "- Output JSON only. No prose, no explanation, no markdown fences."
);

pub fn system1_schema() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "author_profile_extraction",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "is_author_profile": {"type": "boolean"},
                    "confidence": {"type": "string", "enum": ["high", "low"]},
                    "author_name": {"type": "string"},
                    "country": {"type": "string"},
                    "state": {"type": "string"},
                    "personal_website": {"type": "string"},
                    "contact_page_url": {"type": "string"},
                    "social_links": {"type": "array", "items": {"type": "string"}}
                },
                "required": [
                    "is_author_profile",
                    "confidence",
                    "author_name",
                    "country",
                    "state",
                    "personal_website",
                    "contact_page_url",
                    "social_links"
                ],
                "additionalProperties": false
            }
        }
    })
}

pub const SYSTEM2_ESCALATION_PROMPT: &str = concat!(
    "You are a navigation planner for a lead-generation crawler that finds ",
    "authors' OWN websites.\n",
    "You are given the clean Markdown text of one AllAuthor page plus the ",
    "fields already extracted from it, some of which are still missing.\n",
    "\n",
    "Choose the SINGLE best URL to visit next to fill the missing fields. ",
    "Prefer, in order: the author's own external website, the author's contact ",
    "page on that external site, then an about or biography page.\n",
    "\n",
    "The page text may end with a \"LINKS ON THIS PAGE:\" list; a URL taken ",
    "from that list is present on the page.\n",
    "\n",
    "RULES:\n",
    "- The next URL MUST be on a host OTHER than allauthor.com. Never return a ",
    "URL on any AllAuthor domain \u{2014} allauthor.com, allauthor.net, or any ",
    "subdomain of either, such as <handle>.allauthor.com. Those are ",
    "auto-generated placeholder pages, not the author's real site.\n",
    "- Return a URL only if it literally appears in the provided page text ",
    "(copy it exactly).\n",
    "- Never invent or construct a URL. Never return a social media, Amazon, ",
    "Goodreads, BookBub or other retailer/review URL.\n",
    "- If the page contains no off-allauthor URL worth visiting, return an ",
    "empty string for next_url.\n",
    "- Output JSON only: {\"next_url\": string, \"reason\": string}."
);

pub fn system2_escalation_schema() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "next_url_choice",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "next_url": {"type": "string"},
                    "reason": {"type": "string"}
                },
                "required": ["next_url", "reason"],
                "additionalProperties": false
            }
        }
    })
}

pub const SYSTEM2_SYNTHESIS_PROMPT: &str = concat!(
    "You merge extracted author lead records into ONE final record.\n",
    "You are given one or more JSON objects extracted from different pages ",
    "about the SAME author (the profile page and, optionally, a followed ",
    "contact or personal website page).\n",
    "\n",
    "Merge them into a single record using the same fields:\n",
    "author_name, country, state, personal_website, contact_page_url, ",
    "social_links.\n",
    "\n",
    "RULES (mandatory):\n",
    "- Keep a value only when it is present in one of the provided records. ",
    "Drop any value that no record supplies.\n",
    "- Prefer the more specific / more complete value when two records ",
    "disagree; union the social_links.\n",
    "- Use an EMPTY STRING for any field that no source supports. Never guess, ",
    "infer or invent.\n",
    "- Output JSON only with exactly these six fields. No prose."
);

pub fn system2_synthesis_schema() -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": "lead_synthesis",
            "strict": true,
            "schema": {
                "type": "object",
                "properties": {
                    "author_name": {"type": "string"},
                    "country": {"type": "string"},
                    "state": {"type": "string"},
                    "personal_website": {"type": "string"},
                    "contact_page_url": {"type": "string"},
                    "social_links": {"type": "array", "items": {"type": "string"}}
                },
                "required": [
                    "author_name",
                    "country",
                    "state",
                    "personal_website",
                    "contact_page_url",
                    "social_links"
                ],
                "additionalProperties": false
            }
        }
    })
}

/// The six lead fields, in output order.
pub const LEAD_FIELDS: [&str; 6] = [
    "author_name",
    "country",
    "state",
    "personal_website",
    "contact_page_url",
    "social_links",
];

/// Content is trimmed to keep System 1/2 inside the router's context window.
pub const SYSTEM1_MAX_CHARS: usize = 1800;
pub const SYSTEM2_MAX_CHARS: usize = 1800;

/// Heading the fetch layer uses when it has to derive text from cached HTML.
pub const LINKS_HEADING: &str = "LINKS ON THIS PAGE:";

// --------------------------------------------------------------------------
// HTTP client
// --------------------------------------------------------------------------

/// `_completions_url`: normalise a base URL to the chat-completions endpoint.
pub fn completions_url(base_url: &str) -> String {
    let base = base_url.trim();
    let base = if base.is_empty() {
        "http://127.0.0.1:8080"
    } else {
        base
    };
    let url = base.trim_end_matches('/');
    if url.ends_with("/v1/chat/completions") {
        url.to_string()
    } else if url.ends_with("/v1") {
        format!("{url}/chat/completions")
    } else {
        format!("{url}/v1/chat/completions")
    }
}

/// `_models_url`: normalise a base URL to the served-models endpoint.
pub fn models_url(base_url: &str) -> String {
    let base = base_url.trim();
    let base = if base.is_empty() {
        "http://127.0.0.1:8080"
    } else {
        base
    };
    let url = base.trim_end_matches('/');
    if url.ends_with("/v1") {
        format!("{url}/models")
    } else {
        format!("{url}/v1/models")
    }
}

/// A chat error carrying the Python exception name so callers can format the
/// same `"{type(exc).__name__}: {exc}"` message the pipeline logged.
#[derive(Debug, Clone)]
pub struct ChatError {
    pub kind: &'static str,
    pub message: String,
}

impl ChatError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The `f"{type(exc).__name__}: {exc}"` string the Python pipeline logged.
    pub fn python(&self) -> String {
        format!("{}: {}", self.kind, self.message)
    }
}

fn client(timeout: f64) -> Result<reqwest::Client, ChatError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(timeout.max(0.0)))
        .build()
        .map_err(|exc| ChatError::new("URLError", exc.to_string()))
}

/// First `n` characters (Python slicing counts code points, not bytes).
/// Shared with [`super::llm`], which caps its own prompt snippets the same way.
pub(crate) fn take_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `served_models`: model ids the server advertises (`[]` when it is down).
pub async fn served_models(base_url: &str, timeout: f64) -> Vec<String> {
    let client = match client(timeout) {
        Ok(client) => client,
        Err(_) => return Vec::new(),
    };
    let response = match client.get(models_url(base_url)).send().await {
        Ok(response) => response,
        Err(_) => return Vec::new(),
    };
    let text = match response.text().await {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    let payload: Value = match serde_json::from_str(&text) {
        Ok(payload) => payload,
        Err(_) => return Vec::new(),
    };
    payload
        .get("data")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| match item.get("id") {
                    Some(Value::Null) | None => String::new(),
                    Some(v) => py_str(v),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `router_ready`: true when one router serves BOTH LFM2 models.
pub async fn router_ready(base_url: &str, system1: &str, system2: &str) -> bool {
    let served = served_models(base_url, 2.0).await;
    [system1, system2]
        .iter()
        .all(|name| served.iter().any(|model_id| model_id.contains(name)))
}

/// `_chat`: POST one schema-constrained chat completion; return the parsed JSON.
///
/// Shared with [`super::llm`]: both Python modules spoke the same
/// OpenAI-compatible protocol, so the request builder and error mapping live in
/// one place here.
pub(crate) async fn chat(
    base_url: &str,
    model: &str,
    system: &str,
    user: &str,
    schema: &Value,
    max_tokens: i64,
    timeout: f64,
    extra_body: Option<&Map<String, Value>>,
) -> Result<Value, ChatError> {
    let mut payload = Map::new();
    payload.insert("model".into(), json!(model));
    payload.insert("temperature".into(), json!(0));
    payload.insert("max_tokens".into(), json!(max_tokens));
    payload.insert("response_format".into(), schema.clone());
    payload.insert(
        "messages".into(),
        json!([
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ]),
    );
    if let Some(extra) = extra_body {
        for (key, value) in extra {
            payload.insert(key.clone(), value.clone());
        }
    }

    let response = client(timeout)?
        .post(completions_url(base_url))
        .header("Content-Type", "application/json")
        .json(&Value::Object(payload))
        .send()
        .await
        .map_err(|exc| ChatError::new("URLError", exc.to_string()))?;

    let status = response.status();
    if !status.is_success() {
        let detail = response.text().await.unwrap_or_default();
        return Err(ChatError::new(
            "ValueError",
            format!("HTTP {}: {}", status.as_u16(), take_chars(&detail, 300)),
        ));
    }

    let text = response
        .text()
        .await
        .map_err(|exc| ChatError::new("URLError", exc.to_string()))?;
    let body: Value = serde_json::from_str(&text)
        .map_err(|exc| ChatError::new("JSONDecodeError", exc.to_string()))?;

    let choices = body
        .get("choices")
        .ok_or_else(|| ChatError::new("KeyError", "'choices'"))?;
    let first = choices
        .get(0)
        .ok_or_else(|| ChatError::new("IndexError", "list index out of range"))?;
    let message = first
        .get("message")
        .ok_or_else(|| ChatError::new("KeyError", "'message'"))?;
    let content = message
        .get("content")
        .ok_or_else(|| ChatError::new("KeyError", "'content'"))?;
    // Python: `content = ... or ""` -- falsy content becomes the empty string.
    let content = if truthy(content) {
        py_str(content)
    } else {
        String::new()
    };
    serde_json::from_str(&content).map_err(|exc| ChatError::new("JSONDecodeError", exc.to_string()))
}

// --------------------------------------------------------------------------
// Text helpers
// --------------------------------------------------------------------------

/// `_strip_nav_lines`: drop lines that are essentially a single Markdown link.
pub fn strip_nav_lines(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let stripped = line.trim();
        if stripped.starts_with("- [")
            || stripped.starts_with("* [")
            || stripped.starts_with('[')
            || stripped.starts_with("![")
            || stripped.starts_with("| [")
        {
            let inner = stripped.trim_start_matches(['-', '*', '|', ' ']).trim();
            if inner.starts_with('[') || inner.starts_with("![") {
                // Keep the line only if it carries other prose as well.
                if inner.ends_with(')') && inner.matches("](").count() == 1 {
                    continue;
                }
            }
        }
        kept.push(line);
    }
    let mut cleaned = kept.join("\n");
    while cleaned.contains("\n\n\n") {
        cleaned = cleaned.replace("\n\n\n", "\n\n");
    }
    cleaned.trim().to_string()
}

/// `trim_for_llm`: drop Markdown nav link-lists, then cap the length.
pub fn trim_for_llm(text: &str, max_chars: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let (body, tail_opt) = match text.find(LINKS_HEADING) {
        Some(at) => (&text[..at], Some(&text[at + LINKS_HEADING.len()..])),
        None => (text, None),
    };
    let cleaned = strip_nav_lines(body);
    let links = match tail_opt {
        None => return take_chars(&cleaned, max_chars),
        Some(links) => links,
    };
    let tail = format!("{LINKS_HEADING}{links}");
    let tail = tail.trim().to_string();
    let room = max_chars.saturating_sub(tail.chars().count() + 2);
    let prose = take_chars(&cleaned, room).trim_end().to_string();
    if prose.is_empty() {
        tail
    } else {
        format!("{prose}\n\n{tail}")
    }
}

/// `_to_nullable`: None / nullish / empty -> `None`.
fn to_nullable(value: Option<&Value>) -> Option<String> {
    let value = match value {
        None | Some(Value::Null) => return None,
        Some(value) => value,
    };
    let text = py_str(value).trim().to_string();
    if NULLISH.contains(&text.to_lowercase().as_str()) {
        return None;
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// `_nullable_list`: dedup, drop nullish/empty items; `None` when empty.
fn nullable_list(value: Option<&Value>) -> Option<Vec<String>> {
    let value = match value {
        None | Some(Value::Null) => return None,
        Some(value) => value,
    };
    let items: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::String(_) => vec![value],
        _ => {
            if truthy(value) {
                vec![value]
            } else {
                return None;
            }
        }
    };
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let text = py_str(item).trim().to_string();
        if !text.is_empty()
            && !NULLISH.contains(&text.to_lowercase().as_str())
            && !out.contains(&text)
        {
            out.push(text);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// `normalise_lead`: map a raw model object to the strict six-field shape.
pub fn normalise_lead(raw: &Value) -> Value {
    let get = |key: &str| raw.get(key);
    let mut map = Map::new();
    map.insert(
        "author_name".into(),
        opt_str(to_nullable(get("author_name"))),
    );
    map.insert("country".into(), opt_str(to_nullable(get("country"))));
    map.insert("state".into(), opt_str(to_nullable(get("state"))));
    map.insert(
        "personal_website".into(),
        opt_str(to_nullable(get("personal_website"))),
    );
    map.insert(
        "contact_page_url".into(),
        opt_str(to_nullable(get("contact_page_url"))),
    );
    map.insert(
        "social_links".into(),
        match nullable_list(get("social_links")) {
            Some(items) => json!(items),
            None => Value::Null,
        },
    );
    Value::Object(map)
}

fn opt_str(value: Option<String>) -> Value {
    match value {
        Some(s) => Value::String(s),
        None => Value::Null,
    }
}

/// `{f: None for f in LEAD_FIELDS}` -- the empty lead at the start of a run.
fn empty_lead() -> Map<String, Value> {
    let mut map = Map::new();
    for field in LEAD_FIELDS {
        map.insert(field.to_string(), Value::Null);
    }
    map
}

/// `{is_author_profile: False, confidence: "low", **nulls, error: ...}`.
fn s1_failure(error: Option<String>) -> Value {
    let mut map = Map::new();
    map.insert("is_author_profile".into(), json!(false));
    map.insert("confidence".into(), json!("low"));
    for (key, value) in empty_lead() {
        map.insert(key, value);
    }
    map.insert("error".into(), opt_str(error));
    Value::Object(map)
}

// --------------------------------------------------------------------------
// Step B -- System 1
// --------------------------------------------------------------------------

/// `system1_triage_extract`: classify + extract in one call. Never raises.
pub async fn system1_triage_extract(
    page_text: &str,
    llm_url: &str,
    model: &str,
    max_tokens: i64,
    timeout: f64,
    extra_body: Option<Map<String, Value>>,
) -> Value {
    let trimmed = trim_for_llm(page_text, SYSTEM1_MAX_CHARS);
    if trimmed.is_empty() {
        return s1_failure(Some("empty page text".to_string()));
    }
    let user = format!("PAGE TEXT (Markdown):\n{trimmed}");
    let parsed = match chat(
        llm_url,
        model,
        SYSTEM1_PROMPT,
        &user,
        &system1_schema(),
        max_tokens,
        timeout,
        extra_body.as_ref(),
    )
    .await
    {
        Ok(parsed) => parsed,
        Err(exc) => return s1_failure(Some(exc.python())),
    };
    let mut map = Map::new();
    map.insert(
        "is_author_profile".into(),
        json!(parsed.get("is_author_profile").map(truthy).unwrap_or(false)),
    );
    let confidence = match parsed.get("confidence") {
        Some(value) if truthy(value) => py_str(value).trim().to_lowercase(),
        _ => "low".to_string(),
    };
    map.insert("confidence".into(), json!(confidence));
    let lead = normalise_lead(&parsed);
    for (key, value) in lead.as_object().cloned().unwrap_or_default() {
        map.insert(key, value);
    }
    map.insert("error".into(), Value::Null);
    Value::Object(map)
}

// --------------------------------------------------------------------------
// Step C -- System 2 escalation
// --------------------------------------------------------------------------

/// `system2_next_url`: ask System 2 for the single best URL to follow.
pub async fn system2_next_url(
    page_text: &str,
    known: &Value,
    llm_url: &str,
    model: &str,
    max_tokens: i64,
    timeout: f64,
) -> Value {
    let trimmed = trim_for_llm(page_text, SYSTEM2_MAX_CHARS);
    if trimmed.is_empty() {
        return json!({"next_url": null, "reason": "", "error": "empty page text"});
    }
    let missing: Vec<&str> = LEAD_FIELDS
        .iter()
        .copied()
        .filter(|field| !known.get(field).map(truthy).unwrap_or(false))
        .collect();
    let missing_text = if missing.is_empty() {
        "(none)".to_string()
    } else {
        missing.join(", ")
    };
    let user = format!(
        "Fields already found: {}\nStill missing: {missing_text}\n\nPAGE TEXT (Markdown):\n{trimmed}",
        py_json_dumps(known)
    );
    let parsed = match chat(
        llm_url,
        model,
        SYSTEM2_ESCALATION_PROMPT,
        &user,
        &system2_escalation_schema(),
        max_tokens,
        timeout,
        None,
    )
    .await
    {
        Ok(parsed) => parsed,
        Err(exc) => {
            return json!({"next_url": null, "reason": "", "error": exc.python()});
        }
    };
    let reason = match parsed.get("reason") {
        Some(value) if truthy(value) => py_str(value).trim().to_string(),
        _ => String::new(),
    };
    json!({
        "next_url": opt_str(to_nullable(parsed.get("next_url"))),
        "reason": reason,
        "error": Value::Null,
    })
}

// --------------------------------------------------------------------------
// Step D -- System 2 synthesis
// --------------------------------------------------------------------------

/// `system2_synthesize`: merge System 1 records into one final lead.
pub async fn system2_synthesize(
    records: &[Value],
    llm_url: &str,
    model: &str,
    max_tokens: i64,
    timeout: f64,
) -> Value {
    let mut materialised: Vec<Value> = Vec::new();
    for record in records {
        if record.is_object() {
            let mut map = Map::new();
            for field in LEAD_FIELDS {
                map.insert(
                    field.to_string(),
                    record.get(field).cloned().unwrap_or(Value::Null),
                );
            }
            materialised.push(Value::Object(map));
        }
    }
    if materialised.is_empty() {
        let mut map = empty_lead();
        map.insert("error".into(), json!("no records to merge"));
        return Value::Object(map);
    }
    let user = format!(
        "RECORDS:\n{}",
        serde_json::to_string_pretty(&Value::Array(materialised)).unwrap_or_default()
    );
    let parsed = match chat(
        llm_url,
        model,
        SYSTEM2_SYNTHESIS_PROMPT,
        &user,
        &system2_synthesis_schema(),
        max_tokens,
        timeout,
        None,
    )
    .await
    {
        Ok(parsed) => parsed,
        Err(exc) => {
            let mut map = empty_lead();
            map.insert("error".into(), json!(exc.python()));
            return Value::Object(map);
        }
    };
    let merged = normalise_lead(&parsed);
    let mut map = merged.as_object().cloned().unwrap_or_default();
    map.insert("error".into(), Value::Null);
    Value::Object(map)
}

// --------------------------------------------------------------------------
// Evaluation-only: Qwen3.5-0.8B comparison (NEVER used in the main loop)
// --------------------------------------------------------------------------

/// `qwen_reference_extract`: run the System 1 prompt through the reference model.
pub async fn qwen_reference_extract(
    page_text: &str,
    llm_url: &str,
    model: &str,
    max_tokens: i64,
    timeout: f64,
) -> Value {
    let extra = json!({"chat_template_kwargs": {"enable_thinking": false}});
    let extra = extra.as_object().cloned();
    system1_triage_extract(page_text, llm_url, model, max_tokens, timeout, extra).await
}

/// `diff_leads`: a per-field comparison of two lead dicts (for debug logging).
pub fn diff_leads(a: &Value, b: &Value) -> Value {
    let mut diff = Map::new();
    for field in LEAD_FIELDS {
        let left = a.get(field).cloned().unwrap_or(Value::Null);
        let right = b.get(field).cloned().unwrap_or(Value::Null);
        if left != right {
            let mut item = Map::new();
            item.insert("lfm2".into(), left);
            item.insert("reference".into(), right);
            diff.insert(field.to_string(), Value::Object(item));
        }
    }
    Value::Object(diff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions_and_models_urls_match_python() {
        assert_eq!(
            completions_url(""),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        assert_eq!(
            completions_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        assert_eq!(
            completions_url("http://x/v1"),
            "http://x/v1/chat/completions"
        );
        assert_eq!(
            completions_url("http://x/v1/chat/completions"),
            "http://x/v1/chat/completions"
        );
        assert_eq!(completions_url("http://x/"), "http://x/v1/chat/completions");
        assert_eq!(models_url("http://x"), "http://x/v1/models");
        assert_eq!(models_url("http://x/v1"), "http://x/v1/models");
    }

    #[test]
    fn strip_nav_lines_drops_single_link_lines() {
        assert_eq!(strip_nav_lines("- [Free Books](https://x)"), "");
        assert_eq!(strip_nav_lines("* [Home](/home/)"), "");
        assert_eq!(strip_nav_lines("[Only link](https://x)"), "");
        // A line with extra prose is kept.
        assert_eq!(
            strip_nav_lines("- [Free Books](https://x) read on"),
            "- [Free Books](https://x) read on"
        );
        // Collapses 3+ blank lines down to a single blank line.
        assert_eq!(strip_nav_lines("a\n\n\n\nb"), "a\n\nb");
    }

    #[test]
    fn trim_for_llm_keeps_a_trailing_links_block_whole() {
        let text = "prose line\n\n\n\nLINKS ON THIS PAGE:\n- social: https://fb/x";
        let trimmed = trim_for_llm(text, 200);
        assert!(trimmed.contains("LINKS ON THIS PAGE:"));
        assert!(trimmed.contains("- social: https://fb/x"));
        assert!(trimmed.starts_with("prose line"));
    }

    #[test]
    fn trim_for_llm_caps_without_a_links_block() {
        assert_eq!(trim_for_llm("", 10), "");
        assert_eq!(trim_for_llm("abcdefghij", 4), "abcd");
    }

    #[test]
    fn normalise_lead_maps_nullish_and_dedups_social() {
        let raw = json!({
            "author_name": "  Ada Lovelace ",
            "country": "unknown",
            "state": "",
            "personal_website": "https://ada.example.net",
            "contact_page_url": null,
            "social_links": ["https://fb/x", "https://fb/x", "", "n/a"]
        });
        let lead = normalise_lead(&raw);
        assert_eq!(lead["author_name"], "Ada Lovelace");
        assert_eq!(lead["country"], Value::Null); // "unknown" is nullish
        assert_eq!(lead["state"], Value::Null);
        assert_eq!(lead["personal_website"], "https://ada.example.net");
        assert_eq!(lead["contact_page_url"], Value::Null);
        assert_eq!(lead["social_links"], json!(["https://fb/x"]));
        // Key order matches LEAD_FIELDS.
        let keys: Vec<&str> = lead
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(keys, LEAD_FIELDS.to_vec());
    }

    #[test]
    fn diff_leads_reports_only_changed_fields() {
        let a = json!({"author_name": "Ada", "country": "USA", "social_links": ["x"]});
        let b = json!({"author_name": "Ada", "country": "UK", "social_links": ["x"]});
        let diff = diff_leads(&a, &b);
        assert!(diff.get("author_name").is_none());
        assert_eq!(diff["country"]["lfm2"], "USA");
        assert_eq!(diff["country"]["reference"], "UK");
        assert_eq!(diff.as_object().unwrap().len(), 1);
    }
}
