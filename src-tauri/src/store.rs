//! Port of `authorleads/db.py` onto `rusqlite`.
//!
//! ## Reconciling the "SQLite is owned by Python" decision
//!
//! `db.py` documents a deliberate Phase-1/2 choice: the sidecar is the single
//! writer so there are no WAL/locking races and the schema lives in exactly one
//! place. Folding the sidecar into the Tauri binary keeps that *invariant* --
//! still exactly one writer, still one schema -- but moves the owner from the
//! Python sidecar to this Rust binary (which now serves `stats`/`query`/`export`
//! directly instead of over the JSON-lines protocol). The schema, migration
//! ladder, merge rules and SQL below are ported verbatim so the on-disk file
//! stays interchangeable with the Python writer during the transition.
//!
//! Everything is serialized through one `Mutex<Connection>`, the exact analogue
//! of Python's `@locked` methods around a single connection.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

use crate::core::schema::{
    format_web_profiles, has_website_from_url, py_str, select_contact, select_email_or_contact,
    truthy,
};
use crate::core::Record;

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS authors (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    source_url       TEXT    NOT NULL UNIQUE,
    handle           TEXT,
    name             TEXT,
    country_raw      TEXT,
    country          TEXT,                 -- USA | UK | OTHER | UNKNOWN
    state_region     TEXT NOT NULL DEFAULT '',
    field_evidence   TEXT NOT NULL DEFAULT '{}',
    phone            TEXT NOT NULL DEFAULT '',   -- E.164, '' if absent/invalid
    email            TEXT NOT NULL DEFAULT '',   -- validated syntax, '' if absent
    facebook         TEXT NOT NULL DEFAULT '',   -- URL exactly as shown on profile
    instagram        TEXT NOT NULL DEFAULT '',
    x                TEXT NOT NULL DEFAULT '',
    linkedin         TEXT NOT NULL DEFAULT '',
    listed_website   TEXT NOT NULL DEFAULT '',   -- real external site only
    website_source   TEXT NOT NULL DEFAULT '',   -- 'link' | 'bio' | ''
    has_website      INTEGER NOT NULL DEFAULT 0, -- 1 when website_url is non-empty
    website_url      TEXT NOT NULL DEFAULT '',   -- listed website URL as shown
    website_status   TEXT NOT NULL DEFAULT '',   -- reachable | unreachable | ''
    book_title       TEXT NOT NULL DEFAULT '',   -- first listed book title
    contact          TEXT NOT NULL DEFAULT '',   -- phone if present, else email
    web_profiles     TEXT NOT NULL DEFAULT '',   -- IG, FB, X, LinkedIn URLs
    email_or_contact TEXT NOT NULL DEFAULT '',   -- email or first social URL
    needs_book_lookup INTEGER NOT NULL DEFAULT 0, -- 1 when no book listed
    review_status    TEXT NOT NULL DEFAULT 'pending', -- pending | done
    edited_fields    TEXT NOT NULL DEFAULT '[]', -- JSON list of manually edited keys
    notes            TEXT NOT NULL DEFAULT '',   -- raw phone text when invalid
    scraped_at       TEXT,
    http_status      INTEGER,
    is_lead          INTEGER NOT NULL DEFAULT 0, -- 1 = passes all filters
    skip_reason      TEXT                       -- '' when is_lead = 1
);

CREATE TABLE IF NOT EXISTS fetch_log (
    source_url  TEXT NOT NULL UNIQUE,
    fetched_at  TEXT,
    http_status INTEGER,
    from_cache  INTEGER NOT NULL DEFAULT 0,
    attempts    INTEGER NOT NULL DEFAULT 0,
    error       TEXT
);

CREATE TABLE IF NOT EXISTS needs_review (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    source_url  TEXT NOT NULL UNIQUE,
    reason      TEXT NOT NULL,
    detail      TEXT,
    created_at  TEXT
);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);

CREATE INDEX IF NOT EXISTS idx_authors_lead    ON authors(is_lead);
CREATE INDEX IF NOT EXISTS idx_authors_country ON authors(country);
CREATE INDEX IF NOT EXISTS idx_authors_name    ON authors(name);
"#;

/// Column order of the `authors` INSERT (drives the positional bind list).
const INSERT_COLS: [&str; 30] = [
    "source_url",
    "handle",
    "name",
    "country_raw",
    "country",
    "state_region",
    "field_evidence",
    "phone",
    "email",
    "facebook",
    "instagram",
    "x",
    "linkedin",
    "listed_website",
    "website_source",
    "has_website",
    "website_url",
    "book_title",
    "website_status",
    "contact",
    "web_profiles",
    "email_or_contact",
    "needs_book_lookup",
    "review_status",
    "edited_fields",
    "notes",
    "scraped_at",
    "http_status",
    "is_lead",
    "skip_reason",
];

const INSERT_SQL: &str = "\
INSERT INTO authors (
    source_url, handle, name, country_raw, country,
    state_region, field_evidence,
    phone, email, facebook, instagram, x, linkedin,
    listed_website, website_source, has_website, website_url,
    book_title, website_status, contact, web_profiles, email_or_contact,
    needs_book_lookup, review_status, edited_fields, notes,
    scraped_at, http_status, is_lead, skip_reason
) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
ON CONFLICT(source_url) DO UPDATE SET
    handle=excluded.handle, name=excluded.name,
    country_raw=excluded.country_raw, country=excluded.country,
    state_region=excluded.state_region,
    field_evidence=excluded.field_evidence,
    phone=excluded.phone, email=excluded.email,
    facebook=excluded.facebook, instagram=excluded.instagram,
    x=excluded.x, linkedin=excluded.linkedin,
    listed_website=excluded.listed_website,
    website_source=excluded.website_source,
    has_website=excluded.has_website,
    website_url=excluded.website_url,
    book_title=excluded.book_title,
    website_status=excluded.website_status,
    contact=excluded.contact,
    web_profiles=excluded.web_profiles,
    email_or_contact=excluded.email_or_contact,
    needs_book_lookup=excluded.needs_book_lookup,
    review_status=excluded.review_status,
    edited_fields=excluded.edited_fields,
    notes=excluded.notes, scraped_at=excluded.scraped_at,
    http_status=excluded.http_status, is_lead=excluded.is_lead,
    skip_reason=excluded.skip_reason
";

/// Editable columns for `update_author` -- mirrors `Store._EDITABLE_FIELDS`.
const EDITABLE_FIELDS: [&str; 13] = [
    "name",
    "book_title",
    "contact",
    "web_profiles",
    "email_or_contact",
    "phone",
    "country",
    "state_region",
    "has_website",
    "website_url",
    "notes",
    "review_status",
    "needs_book_lookup",
];

/// `datetime.now(timezone.utc).replace(microsecond=0).isoformat()`.
pub fn utcnow() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

/// Howard Hinnant's days-from-civil inverse (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `json.dumps(obj, ensure_ascii=False)` with Python's default separators
/// (`", "` / `": "`). Needed so `field_evidence` / `edited_fields` written by
/// Rust are byte-identical to the Python writer's output.
pub(crate) fn py_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_json_dumps).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap(),
                        py_json_dumps(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

// ---------------------------------------------------------------- sql helpers

fn json_to_sql(value: Option<&Value>) -> SqlValue {
    match value {
        None | Some(Value::Null) => SqlValue::Null,
        Some(Value::Bool(b)) => SqlValue::Integer(*b as i64),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Null
            }
        }
        Some(Value::String(s)) => SqlValue::Text(s.clone()),
        Some(other) => SqlValue::Text(other.to_string()),
    }
}

fn sql_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
    }
}

fn query_records(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> rusqlite::Result<Vec<Record>> {
    let mut stmt = conn.prepare(sql)?;
    // `Statement::column_names()` yields an iterator as of rusqlite 0.43
    // (it used to return a slice).
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut record = Map::new();
        for (i, name) in names.iter().enumerate() {
            record.insert(name.clone(), sql_to_json(row.get_ref(i)?));
        }
        out.push(record);
    }
    Ok(out)
}

fn query_one(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> rusqlite::Result<Option<Record>> {
    Ok(query_records(conn, sql, params)?.into_iter().next())
}

fn scalar_count(conn: &Connection, sql: &str) -> rusqlite::Result<i64> {
    conn.query_row(sql, [], |row| row.get::<_, i64>(0))
}

fn text(s: &str) -> SqlValue {
    SqlValue::Text(s.to_string())
}

/// `m.get(key)` when truthy, as a string (mirrors `str(x) if x else None`).
fn or_str(map: &Record, key: &str) -> Option<String> {
    match map.get(key) {
        Some(v) if truthy(v) => Some(py_str(v)),
        _ => None,
    }
}

fn str_field(map: &Record, key: &str) -> Option<String> {
    map.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

/// Python `previous.get("checks", [])` narrowed to a list (else empty).
fn checks_of(value: &Value) -> Vec<Value> {
    match value {
        Value::Object(o) => match o.get("checks") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// `previous.get("status", "not_checked")` as a raw JSON value.
fn status_default(mapping: &Value) -> Value {
    mapping
        .get("status")
        .cloned()
        .unwrap_or_else(|| json!("not_checked"))
}

/// Port of `Store._parse_edited_fields`: the JSON list of manually-edited keys.
/// Shared with [`crate::core::runner`], which must never overwrite a field the
/// user edited by hand.
pub(crate) fn parse_edited_fields(raw: Option<&str>) -> Vec<String> {
    let raw = match raw {
        Some(s) if !s.is_empty() => s,
        _ => return Vec::new(),
    };
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(items)) => items.iter().map(py_str).collect(),
        _ => Vec::new(),
    }
}

/// Parse a JSON object, falling back to an empty map (mirrors the try/except).
fn parse_json_obj(raw: Option<&str>) -> Map<String, Value> {
    match raw.and_then(|s| serde_json::from_str::<Value>(s).ok()) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// Thin SQLite wrapper. One instance per process; all access is serialized.
pub struct Store {
    pub db_path: PathBuf,
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(db_path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-16000;",
        )?;
        conn.execute_batch(SCHEMA)?;
        Self::migrate(&conn)?;
        Ok(Self {
            db_path: db_path.to_path_buf(),
            conn: Mutex::new(conn),
        })
    }

    /// Add new columns to an existing `authors` table without dropping data.
    fn migrate(conn: &Connection) -> rusqlite::Result<()> {
        let existing: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(authors)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            rows.filter_map(|r| r.ok()).collect()
        };

        let migrations: [(&str, &str); 13] = [
            ("state_region", "TEXT NOT NULL DEFAULT ''"),
            ("field_evidence", "TEXT NOT NULL DEFAULT '{}'"),
            ("has_website", "INTEGER NOT NULL DEFAULT 0"),
            ("website_url", "TEXT NOT NULL DEFAULT ''"),
            ("website_status", "TEXT NOT NULL DEFAULT ''"),
            ("book_title", "TEXT NOT NULL DEFAULT ''"),
            ("contact", "TEXT NOT NULL DEFAULT ''"),
            ("web_profiles", "TEXT NOT NULL DEFAULT ''"),
            ("email_or_contact", "TEXT NOT NULL DEFAULT ''"),
            ("needs_book_lookup", "INTEGER NOT NULL DEFAULT 0"),
            ("review_status", "TEXT NOT NULL DEFAULT 'pending'"),
            ("edited_fields", "TEXT NOT NULL DEFAULT '[]'"),
            ("notes", "TEXT NOT NULL DEFAULT ''"),
        ];
        let mut added_cols: Vec<String> = Vec::new();
        for (col, ddl) in migrations {
            if !existing.iter().any(|c| c == col) {
                conn.execute(&format!("ALTER TABLE authors ADD COLUMN {col} {ddl}"), [])?;
                added_cols.push(col.to_string());
            }
        }

        let mut unchecked = Map::new();
        for field in ["website_url", "email", "phone", "contact", "state_region"] {
            unchecked.insert(
                field.to_string(),
                json!({"status": "not_checked", "checks": []}),
            );
        }
        conn.execute(
            "UPDATE authors SET field_evidence=? \
             WHERE field_evidence IS NULL OR TRIM(field_evidence) IN ('', '{}')",
            [text(&py_json_dumps(&Value::Object(unchecked)))],
        )?;

        if !added_cols.is_empty() {
            let rows = query_records(
                conn,
                "SELECT source_url, phone, email, facebook, instagram, x, linkedin, \
                 listed_website, website_url, has_website, \
                 book_title, contact, web_profiles, email_or_contact, needs_book_lookup, \
                 country, is_lead, skip_reason FROM authors",
                &[],
            )?;
            for d in rows {
                let w_url = or_str(&d, "website_url")
                    .or_else(|| or_str(&d, "listed_website"))
                    .unwrap_or_default();
                let has_site = if !added_cols.iter().any(|c| c == "has_website") {
                    if truthy(d.get("has_website").unwrap_or(&Value::Null)) {
                        1
                    } else {
                        0
                    }
                } else if has_website_from_url(Some(&w_url)) {
                    1
                } else {
                    0
                };
                let contact_val = or_str(&d, "contact").unwrap_or_else(|| select_contact(&d));
                let wp_val = or_str(&d, "web_profiles").unwrap_or_else(|| format_web_profiles(&d));
                let eoc =
                    or_str(&d, "email_or_contact").unwrap_or_else(|| select_email_or_contact(&d));
                let book = or_str(&d, "book_title").unwrap_or_default();
                let needs_lookup = if book.trim().is_empty() {
                    1
                } else if truthy(d.get("needs_book_lookup").unwrap_or(&Value::Null)) {
                    1
                } else {
                    0
                };
                conn.execute(
                    "UPDATE authors SET website_url=?, has_website=?, \
                     contact=?, web_profiles=?, email_or_contact=?, needs_book_lookup=? \
                     WHERE source_url=?",
                    rusqlite::params![
                        w_url,
                        has_site,
                        contact_val,
                        wp_val,
                        eoc,
                        needs_lookup,
                        str_field(&d, "source_url").unwrap_or_default(),
                    ],
                )?;
            }
        }

        // Earlier builds treated numbers embedded in CSS/JavaScript as page
        // text phone numbers. Remove only those unedited values, retaining the
        // original value and excerpt as rejected evidence for review.
        let rows = query_records(
            conn,
            "SELECT source_url, phone, email, facebook, instagram, x, linkedin, \
             contact, email_or_contact, field_evidence, edited_fields \
             FROM authors WHERE phone <> ''",
            &[],
        )?;
        for mut row in rows {
            if parse_edited_fields(str_field(&row, "edited_fields").as_deref())
                .iter()
                .any(|field| field == "phone")
            {
                continue;
            }
            let mut evidence = parse_json_obj(str_field(&row, "field_evidence").as_deref());
            let Some(phone_evidence) = evidence
                .get_mut("phone")
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            let Some(checks) = phone_evidence
                .get_mut("checks")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            let mut rejected = false;
            for check in checks {
                let Some(check) = check.as_object_mut() else {
                    continue;
                };
                if check.get("status").and_then(Value::as_str) == Some("found")
                    && check.get("method").and_then(Value::as_str) == Some("page_text")
                {
                    check.insert("status".into(), json!("failed"));
                    check.insert(
                        "method".into(),
                        json!("phone_validation"),
                    );
                    check.insert(
                        "error".into(),
                        json!("Ignored: number came from untrusted page text (often embedded code)."),
                    );
                    rejected = true;
                }
            }
            if !rejected {
                continue;
            }
            phone_evidence.insert("status".into(), json!("failed"));
            row.insert("phone".into(), json!(""));
            row.insert("field_evidence".into(), json!(py_json_dumps(&Value::Object(evidence))));
            row.insert("contact".into(), json!(select_contact(&row)));
            row.insert("email_or_contact".into(), json!(select_email_or_contact(&row)));
            conn.execute(
                "UPDATE authors SET phone='', contact=?, email_or_contact=?, field_evidence=? \
                 WHERE source_url=?",
                rusqlite::params![
                    str_field(&row, "contact").unwrap_or_default(),
                    str_field(&row, "email_or_contact").unwrap_or_default(),
                    str_field(&row, "field_evidence").unwrap_or_default(),
                    str_field(&row, "source_url").unwrap_or_default(),
                ],
            )?;
        }
        Ok(())
    }

    // ------------------------------------------------------------- upserts

    /// Insert or replace one parsed profile. Returns `true` if a row changed.
    ///
    /// Manual edits recorded in `edited_fields` are never overwritten by a
    /// re-scrape.
    pub fn save_author(&self, rec: &Record) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().expect("store mutex");
        let mut payload = rec.clone();

        payload
            .entry("state_region".to_string())
            .or_insert(json!(""));
        payload
            .entry("field_evidence".to_string())
            .or_insert(json!("{}"));

        let w_url = or_str(&payload, "website_url")
            .or_else(|| or_str(&payload, "listed_website"))
            .unwrap_or_default()
            .trim()
            .to_string();
        payload
            .entry("website_url".to_string())
            .or_insert(json!(w_url.clone()));
        let site = has_website_from_url(Some(&w_url));
        payload
            .entry("has_website".to_string())
            .or_insert(json!(if site { 1 } else { 0 }));
        let hw = truthy(payload.get("has_website").unwrap());
        payload.insert("has_website".to_string(), json!(if hw { 1 } else { 0 }));

        payload.entry("book_title".to_string()).or_insert(json!(""));
        payload
            .entry("website_status".to_string())
            .or_insert(json!(""));
        // Compute the derived fields before mutating `payload`: `.entry().or_insert()`
        // takes a mutable borrow, so the immutable borrow inside the argument would
        // otherwise conflict (E0502).
        let contact = select_contact(&payload);
        let web_profiles = format_web_profiles(&payload);
        let email_or_contact = select_email_or_contact(&payload);
        payload
            .entry("contact".to_string())
            .or_insert(json!(contact));
        payload
            .entry("web_profiles".to_string())
            .or_insert(json!(web_profiles));
        payload
            .entry("email_or_contact".to_string())
            .or_insert(json!(email_or_contact));
        let book = or_str(&payload, "book_title").unwrap_or_default();
        payload
            .entry("needs_book_lookup".to_string())
            .or_insert(json!(if book.trim().is_empty() { 1 } else { 0 }));
        payload
            .entry("review_status".to_string())
            .or_insert(json!("pending"));
        payload
            .entry("edited_fields".to_string())
            .or_insert(json!("[]"));
        let nbl = truthy(payload.get("needs_book_lookup").unwrap());
        payload.insert(
            "needs_book_lookup".to_string(),
            json!(if nbl { 1 } else { 0 }),
        );

        let source_url = str_field(rec, "source_url").unwrap_or_default();
        let existing = query_one(
            &conn,
            "SELECT * FROM authors WHERE source_url=?",
            &[text(&source_url)],
        )?;

        if let Some(ex) = existing {
            let edited = parse_edited_fields(str_field(&ex, "edited_fields").as_deref());
            let previous_evidence = parse_json_obj(str_field(&ex, "field_evidence").as_deref());
            let incoming_evidence =
                parse_json_obj(str_field(&payload, "field_evidence").as_deref());

            let mut field_names: Vec<String> = previous_evidence.keys().cloned().collect();
            for k in incoming_evidence.keys() {
                if !field_names.contains(k) {
                    field_names.push(k.clone());
                }
            }
            let mut merged: Map<String, Value> = Map::new();
            for field_name in field_names {
                let previous = previous_evidence
                    .get(&field_name)
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let incoming = incoming_evidence
                    .get(&field_name)
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if edited.contains(&field_name) {
                    merged.insert(field_name, previous);
                    continue;
                }
                let mut checks: Vec<Value> = checks_of(&previous)
                    .into_iter()
                    .chain(checks_of(&incoming))
                    .filter(|item| item.is_object())
                    .collect();
                if checks.len() > 12 {
                    checks = checks.split_off(checks.len() - 12);
                }
                let found = checks
                    .iter()
                    .any(|c| c.get("status").and_then(|s| s.as_str()) == Some("found"));
                let status = if found {
                    json!("found")
                } else if incoming.get("status").and_then(|s| s.as_str()) == Some("not_checked") {
                    status_default(&previous)
                } else {
                    incoming
                        .get("status")
                        .cloned()
                        .unwrap_or_else(|| status_default(&previous))
                };
                merged.insert(field_name, json!({"status": status, "checks": checks}));
            }
            payload.insert(
                "field_evidence".to_string(),
                json!(py_json_dumps(&Value::Object(merged))),
            );

            if !edited.is_empty() {
                for field_name in &edited {
                    if let Some(v) = ex.get(field_name) {
                        payload.insert(field_name.clone(), v.clone());
                    }
                }
                if edited.iter().any(|f| f == "book_title") {
                    let nbl_ex = ex.get("needs_book_lookup").cloned().unwrap_or(json!(0));
                    payload.insert("needs_book_lookup".to_string(), nbl_ex);
                }
                payload.insert(
                    "edited_fields".to_string(),
                    json!(py_json_dumps(&json!(edited))),
                );
            }
        }

        let values: Vec<SqlValue> = INSERT_COLS
            .iter()
            .map(|k| json_to_sql(payload.get(*k)))
            .collect();
        let changed = conn.execute(INSERT_SQL, rusqlite::params_from_iter(values.iter()))?;
        Ok(changed > 0)
    }

    /// Apply manual inline edits and mark edited fields as protected.
    pub fn update_author(
        &self,
        source_url: &str,
        updates: &Record,
    ) -> rusqlite::Result<Option<Record>> {
        let conn = self.conn.lock().expect("store mutex");
        let row = match query_one(
            &conn,
            "SELECT * FROM authors WHERE source_url=?",
            &[text(source_url)],
        )? {
            Some(r) => r,
            None => return Ok(None),
        };

        let mut edited = parse_edited_fields(str_field(&row, "edited_fields").as_deref());
        let mut cols: Map<String, Value> = Map::new();

        for (key, val) in updates {
            if !EDITABLE_FIELDS.contains(&key.as_str()) {
                continue;
            }
            if key == "needs_book_lookup" || key == "has_website" {
                cols.insert(key.clone(), json!(if truthy(val) { 1 } else { 0 }));
            } else if key == "review_status" {
                let raw = if truthy(val) {
                    py_str(val)
                } else {
                    "pending".to_string()
                };
                let status = raw.trim().to_lowercase();
                cols.insert(
                    key.clone(),
                    json!(if status == "pending" || status == "done" {
                        status
                    } else {
                        "pending".to_string()
                    }),
                );
            } else {
                let s = if val.is_null() {
                    String::new()
                } else {
                    py_str(val).trim().to_string()
                };
                cols.insert(key.clone(), json!(s));
            }

            if key != "needs_book_lookup" && !edited.contains(key) {
                edited.push(key.clone());
            }
        }

        if cols.contains_key("website_url") {
            let website_url = or_str(&cols, "website_url")
                .unwrap_or_default()
                .trim()
                .to_string();
            cols.insert("listed_website".to_string(), json!(website_url.clone()));
            cols.insert(
                "website_source".to_string(),
                json!(if website_url.is_empty() { "" } else { "manual" }),
            );
            cols.insert(
                "has_website".to_string(),
                json!(if website_url.is_empty() { 0 } else { 1 }),
            );
            if !edited.iter().any(|f| f == "has_website") {
                edited.push("has_website".to_string());
            }
        }

        let mut field_evidence = parse_json_obj(str_field(&row, "field_evidence").as_deref());
        let manual_fields = ["website_url", "state_region", "contact"];
        let mut touched_manual = false;
        for field_name in manual_fields {
            let raw_value = cols.get(field_name);
            let raw_value = match raw_value {
                Some(v) => v.clone(),
                None => continue,
            };
            touched_manual = true;
            let value = py_str(&raw_value).trim().to_string();
            let status = if value.is_empty() {
                "not_found"
            } else {
                "found"
            };
            let previous = field_evidence
                .get(field_name)
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut checks = checks_of(&previous);
            checks.push(json!({
                "status": status,
                "source_url": source_url,
                "method": "manual",
                "value": value,
                "excerpt": value,
            }));
            field_evidence.insert(
                field_name.to_string(),
                json!({"status": status, "checks": checks}),
            );
        }
        if touched_manual {
            cols.insert(
                "field_evidence".to_string(),
                json!(py_json_dumps(&Value::Object(field_evidence))),
            );
        }

        // Pasting/entering a book title clears needs_book_lookup automatically.
        if cols.contains_key("book_title") && !cols.contains_key("needs_book_lookup") {
            let book = or_str(&cols, "book_title").unwrap_or_default();
            if !book.is_empty() {
                cols.insert("needs_book_lookup".to_string(), json!(0));
            }
        }

        if cols.is_empty() {
            return Ok(Some(row));
        }

        cols.insert(
            "edited_fields".to_string(),
            json!(py_json_dumps(&json!(edited))),
        );
        let assignments: Vec<String> = cols.keys().map(|k| format!("{k}=?")).collect();
        let mut params: Vec<SqlValue> = cols.values().map(|v| json_to_sql(Some(v))).collect();
        params.push(text(source_url));
        conn.execute(
            &format!(
                "UPDATE authors SET {} WHERE source_url=?",
                assignments.join(", ")
            ),
            rusqlite::params_from_iter(params.iter()),
        )?;
        query_one(
            &conn,
            "SELECT * FROM authors WHERE source_url=?",
            &[text(source_url)],
        )
    }

    pub fn log_fetch(
        &self,
        source_url: &str,
        http_status: Option<i64>,
        from_cache: bool,
        attempts: i64,
        error: Option<&str>,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("store mutex");
        conn.execute(
            "INSERT INTO fetch_log (source_url, fetched_at, http_status, from_cache, attempts, error) \
             VALUES (?,?,?,?,?,?) \
             ON CONFLICT(source_url) DO UPDATE SET \
                 fetched_at=excluded.fetched_at, http_status=excluded.http_status, \
                 from_cache=excluded.from_cache, attempts=excluded.attempts, error=excluded.error",
            rusqlite::params![source_url, utcnow(), http_status, if from_cache { 1 } else { 0 }, attempts, error],
        )?;
        Ok(())
    }

    pub fn add_needs_review(
        &self,
        source_url: &str,
        reason: &str,
        detail: &str,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("store mutex");
        conn.execute(
            "INSERT INTO needs_review (source_url, reason, detail, created_at) VALUES (?,?,?,?) \
             ON CONFLICT(source_url) DO UPDATE SET reason=excluded.reason, detail=excluded.detail",
            rusqlite::params![source_url, reason, detail, utcnow()],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------- queries

    pub fn has_author(&self, source_url: &str) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().expect("store mutex");
        let row = query_one(
            &conn,
            "SELECT 1 FROM authors WHERE source_url=?",
            &[text(source_url)],
        )?;
        Ok(row.is_some())
    }

    pub fn get_author(&self, source_url: &str) -> rusqlite::Result<Option<Record>> {
        let conn = self.conn.lock().expect("store mutex");
        query_one(
            &conn,
            "SELECT * FROM authors WHERE source_url=?",
            &[text(source_url)],
        )
    }

    pub fn save_verified_website(
        &self,
        source_url: &str,
        website_url: &str,
        evidence: &str,
    ) -> rusqlite::Result<Option<Record>> {
        let conn = self.conn.lock().expect("store mutex");
        let row = match query_one(
            &conn,
            "SELECT edited_fields, field_evidence FROM authors WHERE source_url=?",
            &[text(source_url)],
        )? {
            Some(r) => r,
            None => return Ok(None),
        };
        let mut edited = parse_edited_fields(str_field(&row, "edited_fields").as_deref());
        for field in ["website_url", "has_website"] {
            if !edited.iter().any(|f| f == field) {
                edited.push(field.to_string());
            }
        }
        let mut field_evidence = parse_json_obj(str_field(&row, "field_evidence").as_deref());
        let detail = field_evidence
            .get("website_url")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut checks = checks_of(&detail);
        checks.push(json!({
            "status": "found",
            "source_url": website_url,
            "method": "llm_verified",
            "value": website_url,
            "excerpt": evidence.chars().take(300).collect::<String>(),
        }));
        let start = checks.len().saturating_sub(12);
        let checks: Vec<Value> = checks[start..].to_vec();
        field_evidence.insert(
            "website_url".to_string(),
            json!({"status": "found", "checks": checks}),
        );

        conn.execute(
            "UPDATE authors SET listed_website=?, website_source='llm_verified', \
             website_url=?, has_website=1, edited_fields=?, field_evidence=? WHERE source_url=?",
            rusqlite::params![
                website_url,
                website_url,
                py_json_dumps(&json!(edited)),
                py_json_dumps(&Value::Object(field_evidence)),
                source_url,
            ],
        )?;
        query_one(
            &conn,
            "SELECT * FROM authors WHERE source_url=?",
            &[text(source_url)],
        )
    }

    pub fn author_urls(&self) -> rusqlite::Result<std::collections::HashSet<String>> {
        let conn = self.conn.lock().expect("store mutex");
        let rows = query_records(&conn, "SELECT source_url FROM authors", &[])?;
        Ok(rows
            .iter()
            .filter_map(|r| str_field(r, "source_url"))
            .collect())
    }

    /// True if `source_url` is missing or needs re-processing.
    pub fn needs_rescrape(&self, source_url: &str) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().expect("store mutex");
        let row = query_one(
            &conn,
            "SELECT is_lead, skip_reason, needs_book_lookup FROM authors WHERE source_url=?",
            &[text(source_url)],
        )?;
        let row = match row {
            Some(r) => r,
            None => return Ok(true),
        };
        if or_str(&row, "skip_reason")
            .unwrap_or_default()
            .contains("has_website")
        {
            return Ok(true);
        }
        Ok(row
            .get("needs_book_lookup")
            .map(|v| v.as_i64() == Some(1))
            .unwrap_or(false))
    }

    pub fn stats(&self) -> rusqlite::Result<Record> {
        let conn = self.conn.lock().expect("store mutex");
        let total = scalar_count(&conn, "SELECT COUNT(*) FROM authors")?;
        let leads = scalar_count(&conn, "SELECT COUNT(*) FROM authors WHERE is_lead=1")?;
        let no_website = scalar_count(
            &conn,
            "SELECT COUNT(*) FROM authors WHERE is_lead=1 AND has_website=0",
        )?;
        let has_website = scalar_count(
            &conn,
            "SELECT COUNT(*) FROM authors WHERE is_lead=1 AND has_website=1",
        )?;
        let legacy_skipped = scalar_count(
            &conn,
            "SELECT COUNT(*) FROM authors WHERE skip_reason LIKE '%has_website%'",
        )?;
        let missing = scalar_count(
            &conn,
            "SELECT COUNT(*) FROM fetch_log f WHERE f.error IS NULL AND NOT EXISTS (SELECT 1 FROM authors a WHERE a.source_url = f.source_url)",
        )?;
        let needs_book_lookup = scalar_count(
            &conn,
            "SELECT COUNT(*) FROM authors WHERE needs_book_lookup=1",
        )?;
        let errors = scalar_count(
            &conn,
            "SELECT COUNT(*) FROM fetch_log WHERE error IS NOT NULL",
        )?;
        let fetched = scalar_count(&conn, "SELECT COUNT(*) FROM fetch_log")?;
        let review = scalar_count(&conn, "SELECT COUNT(*) FROM needs_review")?;

        let mut by_country = Map::new();
        for r in query_records(
            &conn,
            "SELECT country, COUNT(*) n FROM authors GROUP BY country ORDER BY n DESC",
            &[],
        )? {
            by_country.insert(
                py_str(r.get("country").unwrap_or(&Value::Null)),
                r.get("n").cloned().unwrap_or(json!(0)),
            );
        }

        let mut out = Map::new();
        out.insert("profiles_scraped".into(), json!(total));
        out.insert("leads_found".into(), json!(leads));
        out.insert("no_website_count".into(), json!(no_website));
        out.insert("has_website_count".into(), json!(has_website));
        out.insert("legacy_skipped_website".into(), json!(legacy_skipped));
        out.insert("missing_authors".into(), json!(missing));
        out.insert("needs_book_lookup_count".into(), json!(needs_book_lookup));
        out.insert("errors".into(), json!(errors));
        out.insert("fetch_attempts".into(), json!(fetched));
        out.insert("needs_review".into(), json!(review));
        out.insert("skipped_has_website".into(), json!(has_website));
        out.insert("by_country".into(), Value::Object(by_country));
        Ok(out)
    }

    pub fn leads(
        &self,
        search: &str,
        country: &str,
        website_filter: &str,
        limit: i64,
        offset: i64,
    ) -> rusqlite::Result<Vec<Record>> {
        let conn = self.conn.lock().expect("store mutex");
        let mut sql = String::from("SELECT * FROM authors WHERE is_lead=1");
        let mut args: Vec<SqlValue> = Vec::new();
        if !country.is_empty() {
            sql.push_str(" AND country=?");
            args.push(text(country));
        }
        if website_filter == "no_website" {
            sql.push_str(" AND has_website=0");
        } else if website_filter == "has_website" {
            sql.push_str(" AND has_website=1");
        }
        if !search.is_empty() {
            sql.push_str(
                " AND (name LIKE ? OR source_url LIKE ? OR email LIKE ? OR book_title LIKE ?)",
            );
            let like = format!("%{search}%");
            for _ in 0..4 {
                args.push(text(&like));
            }
        }
        sql.push_str(" ORDER BY has_website, country, name LIMIT ? OFFSET ?");
        args.push(SqlValue::Integer(limit));
        args.push(SqlValue::Integer(offset));
        query_records(&conn, &sql, &args)
    }

    pub fn all_authors(
        &self,
        search: &str,
        country: &str,
        limit: i64,
        offset: i64,
    ) -> rusqlite::Result<Vec<Record>> {
        let conn = self.conn.lock().expect("store mutex");
        let mut sql = String::from("SELECT * FROM authors WHERE 1=1");
        let mut args: Vec<SqlValue> = Vec::new();
        if !country.is_empty() {
            sql.push_str(" AND country=?");
            args.push(text(country));
        }
        if !search.is_empty() {
            sql.push_str(" AND (name LIKE ? OR source_url LIKE ?)");
            let like = format!("%{search}%");
            args.push(text(&like));
            args.push(text(&like));
        }
        sql.push_str(" ORDER BY is_lead DESC, country, name LIMIT ? OFFSET ?");
        args.push(SqlValue::Integer(limit));
        args.push(SqlValue::Integer(offset));
        query_records(&conn, &sql, &args)
    }

    /// Delete all rows from all tables without dropping the schema.
    pub fn reset_all(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("store mutex");
        conn.execute("DELETE FROM authors", [])?;
        conn.execute("DELETE FROM fetch_log", [])?;
        conn.execute("DELETE FROM needs_review", [])?;
        conn.execute("DELETE FROM meta", [])?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().expect("store mutex");
        conn.execute(
            "INSERT INTO meta (key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str, default: Option<&str>) -> rusqlite::Result<Option<String>> {
        let conn = self.conn.lock().expect("store mutex");
        let row = query_one(&conn, "SELECT value FROM meta WHERE key=?", &[text(key)])?;
        Ok(row
            .and_then(|r| str_field(&r, "value"))
            .or_else(|| default.map(|s| s.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_json_dumps_matches_python_separators() {
        let v = json!({"status": "found", "checks": []});
        assert_eq!(py_json_dumps(&v), r#"{"status": "found", "checks": []}"#);
        assert_eq!(py_json_dumps(&json!(["a", "b"])), r#"["a", "b"]"#);
        assert_eq!(py_json_dumps(&json!(null)), "null");
        assert_eq!(py_json_dumps(&json!(1)), "1");
    }

    #[test]
    fn utcnow_is_iso_utc() {
        let now = utcnow();
        assert_eq!(now.len(), 25); // 2026-12-11T05:00:00+00:00
        assert!(now.ends_with("+00:00"));
    }
}
