//! Rust scrape orchestration, using the same SQLite store and JSON event
//! shapes as the Python sidecar.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;

use super::config::Settings;
use super::control::RunControl;
use super::directory;
use super::events::Emitter;
use super::fetcher::{FetchOptions, PoliteFetcher};
use super::{
    filters, llm, parser, phonemail, pipeline, robots::RobotsRules, schema, web_search, Record,
};
use crate::store::{utcnow, Store};
use url::Url;

#[derive(Debug, Default, Serialize)]
pub struct RunState {
    pub pages: usize,
    pub leads: usize,
    pub errors: usize,
    pub skipped: usize,
    pub cached: usize,
    pub stopped: bool,
    pub paused: bool,
    pub handles_done: usize,
    pub handles_total: usize,
    pub current_name: String,
    pub current_url: String,
    pub current_phase: String,
    pub current_message: String,
    pub found_fields: Vec<String>,
}

impl RunState {
    fn snapshot(&self) -> Value {
        json!({
            "pages": self.pages,
            "leads": self.leads,
            "errors": self.errors,
            "skipped": self.skipped,
            "cached": self.cached,
            "stopped": self.stopped,
            "paused": self.paused,
            "handles_done": self.handles_done,
            "handles_total": self.handles_total,
            "current_name": self.current_name,
            "current_url": self.current_url,
            "current_phase": self.current_phase,
            "current_message": self.current_message,
            "found_fields": self.found_fields,
        })
    }
}

pub fn profile_url(handle: &str) -> String {
    format!("https://allauthor.com/author/{handle}/")
}

/// Refresh stored contact and website fields using the same enrichment path as
/// a scrape. Manually edited fields remain protected by the store merge rules.
pub async fn enrich_existing(
    settings: Settings,
    store: Arc<Store>,
    emitter: Arc<dyn Emitter>,
    control: Arc<dyn RunControl>,
    all_authors: bool,
) -> Result<Value, String> {
    let rows = if all_authors {
        store.all_authors("", "", 1_000_000, 0)
    } else {
        store.leads("", "", "all", 1_000_000, 0)
    }
    .map_err(|e| e.to_string())?;
    let targets: Vec<_> = rows
        .into_iter()
        .filter(|record| {
            all_authors
                || ["email", "phone"].iter().any(|field| {
                    record
                        .get(*field)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .is_empty()
                })
                || record
                    .get("website_url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .contains(".allauthor.com/")
        })
        .collect();
    let total = targets.len();
    let fetcher = AsyncMutex::new(PoliteFetcher::with_controller(&settings, control.clone()));
    let state = Mutex::new(RunState::default());
    let mut enriched = 0;
    for (idx, mut record) in targets.into_iter().enumerate() {
        if !control.should_continue() {
            break;
        }
        let before = record.clone();
        let name = record
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let source_url = record
            .get("source_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let edited =
            crate::store::parse_edited_fields(record.get("edited_fields").and_then(Value::as_str));
        let cached = fetcher
            .lock()
            .await
            .read_cache(&source_url)
            .unwrap_or_default();
        if !cached.is_empty() {
            let parsed = parser::parse_profile(&cached, &source_url);
            for field in [
                "state_region",
                "email",
                "phone",
                "listed_website",
                "website_source",
                "website_url",
            ] {
                if edited.iter().any(|item| item == field)
                    || !record
                        .get(field)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .is_empty()
                {
                    continue;
                }
                if let Some(value) = parsed
                    .get(field)
                    .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                {
                    record.insert(field.into(), value.clone());
                }
            }
            if !edited.iter().any(|item| item == "has_website") {
                let website = record
                    .get("website_url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                record.insert(
                    "has_website".into(),
                    json!(if schema::has_website_from_url(Some(website)) {
                        1
                    } else {
                        0
                    }),
                );
            }
            for field in ["state_region", "email", "phone", "website_url"] {
                if edited.iter().any(|item| item == field) {
                    continue;
                }
                if let Some(parsed_evidence) = parsed
                    .get("field_evidence")
                    .and_then(Value::as_str)
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                    .and_then(|value| value.get(field).cloned())
                    .and_then(|value| value.get("checks").cloned())
                    .and_then(|value| value.as_array().cloned())
                {
                    for check in parsed_evidence {
                        append_evidence(&mut record, field, check);
                    }
                }
            }
        }
        {
            let mut progress = state.lock().unwrap_or_else(|e| e.into_inner());
            progress.current_name = name;
            progress.current_url = source_url.clone();
            progress.current_phase = "Checking author contact pages".into();
            progress.current_message = format!("Enriching saved profile ({}/{total})", idx + 1);
            progress.handles_done = idx;
            progress.handles_total = total;
        }
        if record
            .get("website_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains(".allauthor.com/")
            && !record
                .get("website_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .contains("media.allauthor.com")
        {
            discover_microsite_website(&mut record, &settings, &fetcher, control.as_ref()).await;
        }
        if all_authors
            || record
                .get("email")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            || record
                .get("phone")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        {
            enrich_personal_website(
                &mut record,
                &settings,
                &fetcher,
                &state,
                emitter.as_ref(),
                control.as_ref(),
            )
            .await;
        }
        if settings.web_search_enabled && control.should_continue() {
            let mut fetcher = fetcher.lock().await;
            let findings = web_search::find_author_contacts(
                &record,
                &mut fetcher,
                &settings,
                control.as_ref(),
                None,
            )
            .await;
            let edited = crate::store::parse_edited_fields(
                record.get("edited_fields").and_then(Value::as_str),
            );
            for (field, finding) in [
                ("email", findings.email),
                ("phone", findings.phone),
                ("website_url", findings.website_url),
            ] {
                if let Some(found) = finding {
                    if edited.iter().any(|item| item == field)
                        || !record
                            .get(field)
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .is_empty()
                    {
                        continue;
                    }
                    record.insert(field.into(), json!(found.value));
                    if field == "website_url" {
                        record.insert("website_source".into(), json!("web_search"));
                        record.insert("has_website".into(), json!(1));
                    }
                    append_evidence(
                        &mut record,
                        field,
                        parser::make_field_evidence(
                            "found",
                            &found.source_url,
                            "web_search",
                            &found.value,
                            &found.raw,
                            &found.text,
                            "",
                        ),
                    );
                }
            }
        }
        record.insert("contact".into(), json!(schema::select_contact(&record)));
        record.insert(
            "email_or_contact".into(),
            json!(schema::select_email_or_contact(&record)),
        );
        if record != before {
            store.save_author(&record).map_err(|e| e.to_string())?;
            emitter.record(Value::Object(record.clone()));
            enriched += 1;
        }
        {
            let mut progress = state.lock().unwrap_or_else(|e| e.into_inner());
            progress.handles_done = idx + 1;
            progress.found_fields = found_field_labels(&record);
        }
        progress(&state, emitter.as_ref());
    }
    let mut stats = store.stats().map_err(|e| e.to_string())?;
    stats.extend(
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    Ok(json!({"checked": total, "enriched": enriched, "stats": Value::Object(stats)}))
}

/// Enumerate and process profiles until the list ends or the run is stopped.
pub async fn run(
    settings: Settings,
    store: Arc<Store>,
    emitter: Arc<dyn Emitter>,
    limit: Option<usize>,
    countries: Vec<String>,
    control: Arc<dyn RunControl>,
    rescrape_missing: bool,
) -> Result<Value, String> {
    settings.ensure_dirs().map_err(|e| e.to_string())?;
    let fetcher = Arc::new(AsyncMutex::new(PoliteFetcher::with_controller(
        &settings,
        control.clone(),
    )));
    let state = Arc::new(Mutex::new(RunState {
        // An unlimited directory crawl has no fixed total. Keep the bar
        // indeterminate instead of presenting the first processed page as 100%.
        handles_total: limit.unwrap_or(0),
        ..RunState::default()
    }));
    {
        let mut initial = state.lock().unwrap_or_else(|e| e.into_inner());
        initial.current_phase = "Enumerating author directory".into();
        initial.current_url = directory::ENDPOINT.into();
        initial.current_message = format!(
            "Fetching author handles for {} (directory timeout {:.0}s; up to {} attempts)",
            countries.join(", "),
            settings.timeout,
            directory::RETRY_ATTEMPTS,
        );
    }
    emitter.emit(
        "start",
        json!({
            "delay": settings.delay,
            "concurrency": settings.concurrency,
            "user_agent": settings.user_agent,
            "limit": limit,
            "countries": countries,
            "db": settings.db_path(),
        }),
    );
    emitter.emit(
        "log",
        json!({
            "level": "info",
            "message": format!(
                "enumerating author directory for {} ({}s request timeout)",
                countries.join(", "),
                settings.timeout,
            )
        }),
    );
    progress(&state, emitter.as_ref());

    let enum_control = Arc::clone(&control);
    let should_continue = move || enum_control.should_continue();
    let handle_state = Arc::clone(&state);
    let handle_settings = Arc::new(settings.clone());
    let handle_store = Arc::clone(&store);
    let handle_fetcher = Arc::clone(&fetcher);
    let handle_emitter = Arc::clone(&emitter);
    let handle_control = Arc::clone(&control);
    let enumeration_error = directory::enumerate(
        &settings,
        &countries,
        limit,
        100,
        {
            let fetcher = Arc::clone(&fetcher);
            move || {
                let fetcher = Arc::clone(&fetcher);
                async move { fetcher.lock().await.throttle(None).await }
            }
        },
        Some(&should_continue),
        move |handle, _country| {
            let state = Arc::clone(&handle_state);
            let settings = Arc::clone(&handle_settings);
            let store = Arc::clone(&handle_store);
            let fetcher = Arc::clone(&handle_fetcher);
            let emitter = Arc::clone(&handle_emitter);
            let control = Arc::clone(&handle_control);
            async move {
                if !control.should_continue() {
                    state.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
                    return;
                }
                while control.is_paused() && control.should_continue() {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                if !control.should_continue() {
                    state.lock().unwrap_or_else(|e| e.into_inner()).stopped = true;
                    return;
                }

                let url = profile_url(&handle);
                {
                    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                    s.current_name = handle.clone();
                    s.current_url = url.clone();
                    s.current_phase = "Fetching AllAuthor profile".into();
                    s.current_message = format!("Loading {url}");
                    s.found_fields.clear();
                }
                progress(&state, emitter.as_ref());
                if let Err(message) = process_one(
                    &handle,
                    &url,
                    &settings,
                    store.as_ref(),
                    fetcher.as_ref(),
                    &state,
                    emitter.as_ref(),
                    control.as_ref(),
                    rescrape_missing,
                )
                .await
                {
                    {
                        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                        s.errors += 1;
                        s.handles_done += 1;
                        s.current_phase = "Profile processing failed".into();
                        s.current_message = message.clone();
                    }
                    emitter.error(&message, &url, Value::Null);
                    progress(&state, emitter.as_ref());
                }
            }
        },
    )
    .await
    .err();

    if let Some(err) = enumeration_error {
        let message = format!("directory enumeration stopped: {err}");
        state.lock().unwrap_or_else(|e| e.into_inner()).errors += 1;
        emitter.error(&message, "", Value::Null);
    }

    let mut stats = store.stats().map_err(|e| e.to_string())?;
    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
    s.stopped |= !control.should_continue();
    s.paused = control.is_paused();
    if let Value::Object(run) = s.snapshot() {
        stats.extend(run);
    }
    let stats = Value::Object(stats);
    emitter.done(stats.clone());
    Ok(stats)
}

async fn process_one(
    handle: &str,
    url: &str,
    settings: &Settings,
    store: &Store,
    fetcher: &AsyncMutex<PoliteFetcher>,
    state: &Arc<Mutex<RunState>>,
    emitter: &dyn Emitter,
    control: &dyn RunControl,
    rescrape_missing: bool,
) -> Result<(), String> {
    let already_done = if rescrape_missing {
        !store.needs_rescrape(url).map_err(|e| e.to_string())?
    } else {
        store.has_author(url).map_err(|e| e.to_string())?
    };
    if already_done {
        {
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            s.skipped += 1;
            s.handles_done += 1;
            s.current_phase = "Already stored — skipping (resume)".into();
            s.current_message = format!("{handle} is already saved; continuing");
            s.found_fields.clear();
        }
        progress(state, emitter);
        return Ok(());
    }

    report_phase(
        state,
        emitter,
        "Fetching AllAuthor profile",
        url,
        "Preparing page request",
    );
    let on_progress = |message: &str| {
        report_phase(state, emitter, "Fetching AllAuthor profile", url, message);
    };
    let fetched = fetcher
        .lock()
        .await
        .fetch(
            url,
            FetchOptions {
                browser_fallback: settings.browser_fallback,
                // One HTTP attempt, then the existing browser fallback. Four
                // 30-second retries can leave a profile appearing frozen.
                retries: Some(0),
                ..FetchOptions::default()
            },
            Some(&on_progress),
        )
        .await;
    if fetched.error.as_deref() == Some("stopped") {
        return Ok(());
    }
    if let Some(error) = fetched.error.as_deref().filter(|e| !e.is_empty()) {
        store
            .log_fetch(
                url,
                Some(fetched.status),
                fetched.from_cache,
                fetched.attempts,
                Some(error),
            )
            .map_err(|e| e.to_string())?;
        return Err(error.to_string());
    }
    if fetched.html.is_empty() {
        let message = "empty response".to_string();
        store
            .log_fetch(
                url,
                Some(fetched.status),
                fetched.from_cache,
                fetched.attempts,
                Some(&message),
            )
            .map_err(|e| e.to_string())?;
        return Err(message);
    }

    let mut record = if settings.lfm_pipeline_enabled {
        let mut fetcher = fetcher.lock().await;
        let pipeline_result = pipeline::run_lead_pipeline(
            url,
            &mut fetcher,
            settings,
            pipeline::PipelineOptions::default(),
        )
        .await;
        if let Some(error) = pipeline_result.error {
            store
                .log_fetch(
                    url,
                    Some(fetched.status),
                    fetched.from_cache,
                    fetched.attempts,
                    Some(&error),
                )
                .map_err(|e| e.to_string())?;
            return Err(error);
        }
        if pipeline_result.is_author_profile == Some(false) {
            store
                .log_fetch(
                    url,
                    Some(fetched.status),
                    fetched.from_cache,
                    fetched.attempts,
                    Some("not_author_profile"),
                )
                .map_err(|e| e.to_string())?;
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            s.skipped += 1;
            s.handles_done += 1;
            s.current_phase = "Not an author profile".into();
            s.current_message = "System 1 classified this page as not an author profile".into();
            drop(s);
            progress(state, emitter);
            return Ok(());
        }
        pipeline::lead_to_record(
            &pipeline_result.lead,
            url,
            &pipeline_result.microsite_website,
        )
    } else {
        parser::parse_profile(&fetched.html, url)
    };

    if settings.lfm_pipeline_enabled {
        let dom = rust_scraper::extract_dom(&fetched.html, url);
        let profile_text = parser::clean(&dom.page_text);
        let book = parser::extract_book_title(&dom);
        if !book.is_empty() {
            record.insert("book_title".into(), json!(book));
            record.insert("needs_book_lookup".into(), json!(0));
        }
        for (key, value) in parser::extract_social(&dom) {
            if !value.as_str().unwrap_or("").is_empty() {
                record.entry(key).or_insert(value);
            }
        }
        let contacts = phonemail::extract_contacts_from_html(
            &fetched.html,
            &profile_text,
            &phonemail::DEFAULT_REGIONS,
        );
        if !contacts.email.is_empty() {
            record.insert("email".into(), json!(contacts.email));
            append_evidence(
                &mut record,
                "email",
                parser::make_field_evidence(
                    "found",
                    url,
                    &contacts.email_source,
                    &contacts.email,
                    &contacts.raw_email,
                    &profile_text,
                    "",
                ),
            );
        }
        if !contacts.phone.is_empty() {
            record.insert("phone".into(), json!(contacts.phone));
            append_evidence(
                &mut record,
                "phone",
                parser::make_field_evidence(
                    "found",
                    url,
                    &contacts.phone_source,
                    &contacts.phone,
                    &contacts.raw_phone,
                    &profile_text,
                    "",
                ),
            );
        }
    }

    if control.should_continue() && !settings.lfm_pipeline_enabled {
        discover_microsite_website(&mut record, settings, fetcher, control).await;
    }
    if control.should_continue()
        && settings.scrape_personal_websites
        && record.get("has_website").and_then(Value::as_i64) == Some(1)
    {
        enrich_personal_website(&mut record, settings, fetcher, state, emitter, control).await;
    }

    let edited =
        crate::store::parse_edited_fields(record.get("edited_fields").and_then(Value::as_str));
    let needs_email = record
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
        && !edited.iter().any(|field| field == "email");
    let needs_phone = record
        .get("phone")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
        && !edited.iter().any(|field| field == "phone");
    let needs_site = record
        .get("website_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
        && !edited.iter().any(|field| field == "website_url");
    if settings.web_search_enabled
        && (needs_email || needs_phone || needs_site)
        && control.should_continue()
    {
        let callback = |phase: &str, page_url: &str, message: &str| {
            {
                let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                s.current_phase = phase.to_string();
                s.current_url = page_url.to_string();
                s.current_message = message.to_string();
            }
            progress(state, emitter);
        };
        let mut fetcher = fetcher.lock().await;
        let findings = web_search::find_author_contacts(
            &record,
            &mut fetcher,
            settings,
            control,
            Some(&callback),
        )
        .await;
        if let Some(site) = findings.website_url.filter(|_| needs_site) {
            record.insert("website_url".into(), json!(site.value));
            record.insert("listed_website".into(), json!(site.value));
            record.insert("website_source".into(), json!("web_search"));
            record.insert("has_website".into(), json!(1));
            append_evidence(
                &mut record,
                "website_url",
                parser::make_field_evidence(
                    "found",
                    &site.source_url,
                    "web_search",
                    &site.value,
                    "",
                    &site.text,
                    "",
                ),
            );
        }
        if let Some(email) = findings.email.filter(|_| needs_email) {
            let valid = phonemail::validate_email_syntax(&email.value);
            if !valid.is_empty() {
                record.insert("email".into(), json!(valid));
                append_evidence(
                    &mut record,
                    "email",
                    parser::make_field_evidence(
                        "found",
                        &email.source_url,
                        "web_search",
                        &valid,
                        &email.raw,
                        &email.text,
                        "",
                    ),
                );
            }
        }
        if let Some(phone) = findings.phone.filter(|_| needs_phone) {
            record.insert("phone".into(), json!(phone.value));
            append_evidence(
                &mut record,
                "phone",
                parser::make_field_evidence(
                    "found",
                    &phone.source_url,
                    "web_search",
                    &phone.value,
                    &phone.raw,
                    &phone.text,
                    "",
                ),
            );
        }
    }

    filters::apply(&mut record);
    record.insert("contact".into(), json!(schema::select_contact(&record)));
    record.insert(
        "web_profiles".into(),
        json!(schema::format_web_profiles(&record)),
    );
    record.insert(
        "email_or_contact".into(),
        json!(schema::select_email_or_contact(&record)),
    );
    record.insert("scraped_at".into(), json!(utcnow()));
    record.insert("http_status".into(), json!(fetched.status));
    let _ = store.save_author(&record).map_err(|e| e.to_string())?;
    store
        .log_fetch(
            url,
            Some(fetched.status),
            fetched.from_cache,
            fetched.attempts,
            None,
        )
        .map_err(|e| e.to_string())?;

    {
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        s.pages += 1;
        s.handles_done += 1;
        s.cached += usize::from(fetched.from_cache);
        s.leads += usize::from(record.get("is_lead").and_then(Value::as_i64) == Some(1));
        s.current_name = record
            .get("name")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or(handle)
            .to_string();
        s.current_url = url.to_string();
        s.current_phase = "Author saved".into();
        s.found_fields = found_field_labels(&record);
        s.current_message = if s.found_fields.is_empty() {
            "No website, email, phone, or state/region found on checked pages".into()
        } else {
            format!("Found: {}", s.found_fields.join(", "))
        };
    }
    emitter.record(Value::Object(record));
    progress(state, emitter);
    Ok(())
}

async fn robots_for(
    url: &str,
    settings: &Settings,
    fetcher: &AsyncMutex<PoliteFetcher>,
) -> Result<RobotsRules, String> {
    let mut robots_url = Url::parse(url).map_err(|e| e.to_string())?;
    robots_url.set_path("/robots.txt");
    robots_url.set_query(None);
    robots_url.set_fragment(None);
    let robots_url = robots_url.to_string();
    let response = fetcher
        .lock()
        .await
        .fetch(
            &robots_url,
            FetchOptions {
                use_cache: false,
                browser_fallback: false,
                browser: Some("never".into()),
                ..FetchOptions::default()
            },
            None,
        )
        .await;
    if response.status == 404 {
        return Ok(RobotsRules::parse(std::iter::empty::<&str>()));
    }
    if let Some(error) = response.error.filter(|e| !e.is_empty()) {
        return Err(error);
    }
    if response.html.is_empty() {
        return Err(format!("robots.txt HTTP {}", response.status));
    }
    let rules = RobotsRules::parse(response.html.lines());
    let delay = rules
        .crawl_delay(&settings.user_agent)
        .or_else(|| rules.crawl_delay("*"))
        .unwrap_or(0) as f64;
    if delay > 0.0 {
        fetcher.lock().await.set_minimum_delay(delay);
    }
    Ok(rules)
}

async fn discover_microsite_website(
    record: &mut Record,
    settings: &Settings,
    fetcher: &AsyncMutex<PoliteFetcher>,
    control: &dyn RunControl,
) {
    let microsite = record
        .get("website_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let host = parser::host(&microsite);
    if !host.ends_with(".allauthor.com") || host == "media.allauthor.com" {
        return;
    }
    let edited =
        crate::store::parse_edited_fields(record.get("edited_fields").and_then(Value::as_str));
    if edited
        .iter()
        .any(|field| field == "website_url" || field == "has_website")
    {
        return;
    }

    let mut html = fetcher
        .lock()
        .await
        .read_cache(&microsite)
        .unwrap_or_default();
    if html.is_empty() {
        let rules = match robots_for(&microsite, settings, fetcher).await {
            Ok(rules) => rules,
            Err(error) => {
                append_evidence(
                    record,
                    "website_url",
                    parser::make_field_evidence(
                        "failed",
                        &microsite,
                        "microsite_robots_fetch",
                        "",
                        "",
                        "",
                        &error,
                    ),
                );
                return;
            }
        };
        if !rules.can_fetch(&settings.user_agent, &microsite) {
            append_evidence(
                record,
                "website_url",
                parser::make_field_evidence(
                    "failed",
                    &microsite,
                    "robots_policy",
                    "",
                    "",
                    "",
                    "Microsite access disallowed by robots.txt",
                ),
            );
            return;
        }
        let result = fetcher
            .lock()
            .await
            .fetch(&microsite, FetchOptions::default(), None)
            .await;
        if result.error.is_none() {
            html = result.html;
        }
    }
    if html.is_empty() || !control.should_continue() {
        return;
    }
    let website = parser::extract_microsite_website(&html, &microsite);
    if website.is_empty() {
        return;
    }
    record.insert("website_url".into(), json!(website));
    record.insert(
        "website_source".into(),
        json!("allauthor_microsite_contact"),
    );
    record.insert("has_website".into(), json!(1));
    let dom = rust_scraper::extract_dom(&html, &microsite);
    append_evidence(
        record,
        "website_url",
        parser::make_field_evidence(
            "found",
            &microsite,
            "microsite_contact_link",
            &website,
            "",
            &parser::clean(&dom.page_text),
            "",
        ),
    );
}

async fn enrich_personal_website(
    record: &mut Record,
    settings: &Settings,
    fetcher: &AsyncMutex<PoliteFetcher>,
    state: &Mutex<RunState>,
    emitter: &dyn Emitter,
    control: &dyn RunControl,
) {
    let site_url = record
        .get("website_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !site_url.starts_with("http://") && !site_url.starts_with("https://") {
        return;
    }
    if !parser::is_personal_host(&parser::host(&site_url)) {
        return;
    }
    let edited =
        crate::store::parse_edited_fields(record.get("edited_fields").and_then(Value::as_str));
    let needs_location = record
        .get("state_region")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
        && !edited.iter().any(|field| field == "state_region");
    let needs_status = record
        .get("website_status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty();
    if !control.should_continue()
        || (!record
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
            && !record
                .get("phone")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            && !needs_location
            && !needs_status)
    {
        return;
    }

    let robots_url = root_url(&site_url, "/robots.txt");
    report_phase(
        state,
        emitter,
        "Checking site crawl rules",
        &robots_url,
        "Fetching robots.txt",
    );
    let rules = match robots_for(&site_url, settings, fetcher).await {
        Ok(rules) => rules,
        Err(error) => {
            record.insert("website_status".into(), json!("unreachable"));
            retain_contact_failures(record, &edited, &robots_url, "robots_fetch", &error);
            return;
        }
    };
    record.insert("website_status".into(), json!("reachable"));
    if !rules.can_fetch(&settings.user_agent, &site_url) {
        retain_contact_failures(
            record,
            &edited,
            &robots_url,
            "robots_policy",
            "robots.txt disallows the author website page",
        );
        return;
    }

    report_phase(
        state,
        emitter,
        "Checking author website",
        &site_url,
        "Fetching the site homepage",
    );
    let home = fetcher
        .lock()
        .await
        .fetch(
            &site_url,
            FetchOptions {
                browser_fallback: settings.browser_fallback,
                ..FetchOptions::default()
            },
            None,
        )
        .await;
    if home.error.is_some() || home.html.is_empty() {
        record.insert("website_status".into(), json!("unreachable"));
        retain_contact_failures(
            record,
            &edited,
            &site_url,
            "website_fetch",
            home.error.as_deref().unwrap_or("empty response"),
        );
        return;
    }
    record.insert("website_status".into(), json!("reachable"));

    let dom = rust_scraper::extract_dom(&home.html, &site_url);
    let text = parser::clean(&dom.page_text);
    let mut combined_text = text.clone();
    let mut contacts =
        phonemail::extract_contacts_from_html(&home.html, &text, &phonemail::DEFAULT_REGIONS);
    retain_site_location(record, &edited, &site_url, &home.html, &dom, &text);
    retain_site_contacts(record, &edited, &site_url, &text, &contacts, "website_html");

    let about = root_url(&site_url, "/about");
    let contact = root_url(&site_url, "/contact");
    let mut queue = Vec::new();
    let mut seen = HashSet::from([site_url.clone()]);
    queue_page(&mut queue, &mut seen, &about, 0, &site_url);
    queue_page(&mut queue, &mut seen, &contact, 1, &site_url);
    let keywords = [
        "contact",
        "about",
        "connect",
        "press",
        "media",
        "inquir",
        "author",
        "get-in-touch",
        "get in touch",
    ];
    for anchor in &dom.anchors {
        let href = parser::clean(&anchor.href);
        let label = parser::clean(&anchor.text).to_lowercase();
        let lower = href.to_lowercase();
        if href.is_empty()
            || !keywords
                .iter()
                .any(|word| lower.contains(word) || label.contains(word))
        {
            continue;
        }
        let page = join_url(&site_url, &href);
        let priority = if lower.contains("about") || label.contains("about") {
            2
        } else if ["contact", "inquir", "get in touch"]
            .iter()
            .any(|w| lower.contains(w) || label.contains(w))
        {
            3
        } else {
            4
        };
        queue_page(&mut queue, &mut seen, &page, priority, &site_url);
    }
    for (priority, path) in [
        "/about-us",
        "/about-me",
        "/contact-us",
        "/get-in-touch",
        "/connect",
    ]
    .into_iter()
    .enumerate()
    {
        queue_page(
            &mut queue,
            &mut seen,
            &root_url(&site_url, path),
            priority as u8 + 5,
            &site_url,
        );
    }
    queue.sort_by_key(|(priority, order, _)| (*priority, *order));
    let mut checked = 0;
    for (_, _, page_url) in queue {
        let required = page_url == about || page_url == contact;
        if !required
            && !contacts.email.is_empty()
            && !contacts.phone.is_empty()
            && (record
                .get("state_region")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || !needs_location)
        {
            continue;
        }
        if !control.should_continue() || checked >= 5 {
            break;
        }
        checked += 1;
        if !rules.can_fetch(&settings.user_agent, &page_url) {
            retain_contact_failures(
                record,
                &edited,
                &robots_url,
                "robots_policy",
                &format!("robots.txt disallows {page_url}"),
            );
            continue;
        }
        report_phase(
            state,
            emitter,
            "Checking contact page",
            &page_url,
            "Fetching same-site contact/about page",
        );
        let page = fetcher
            .lock()
            .await
            .fetch(
                &page_url,
                FetchOptions {
                    browser_fallback: settings.browser_fallback,
                    ..FetchOptions::default()
                },
                None,
            )
            .await;
        if page.error.is_some() || page.html.is_empty() {
            retain_contact_failures(
                record,
                &edited,
                &page_url,
                "contact_page_fetch",
                page.error.as_deref().unwrap_or("empty response"),
            );
            continue;
        }
        let page_dom = rust_scraper::extract_dom(&page.html, &page_url);
        let page_text = parser::clean(&page_dom.page_text);
        combined_text.push_str(&format!("\n[{page_url}]\n{page_text}"));
        retain_site_location(
            record, &edited, &page_url, &page.html, &page_dom, &page_text,
        );
        let found = phonemail::extract_contacts_from_html(
            &page.html,
            &page_text,
            &phonemail::DEFAULT_REGIONS,
        );
        retain_site_contacts(
            record,
            &edited,
            &page_url,
            &page_text,
            &found,
            "contact_page_html",
        );
        if contacts.email.is_empty() && !found.email.is_empty() {
            contacts.email = found.email;
            contacts.raw_email = found.raw_email;
            contacts.email_source = found.email_source;
        }
        if contacts.phone.is_empty() && !found.phone.is_empty() {
            contacts.phone = found.phone;
            contacts.raw_phone = found.raw_phone;
            contacts.phone_source = found.phone_source;
        }
    }

    if settings.llm_enabled && !combined_text.is_empty() && control.should_continue() {
        let needs_email = contacts.email.is_empty() && !edited.iter().any(|field| field == "email");
        let needs_phone = contacts.phone.is_empty() && !edited.iter().any(|field| field == "phone");
        let needs_region = needs_location
            && record
                .get("state_region")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            && ["USA", "UK"].contains(&record.get("country").and_then(Value::as_str).unwrap_or(""));
        if needs_email || needs_phone || needs_region {
            let details = llm_site_details(settings, &record, &combined_text).await;
            if needs_email {
                let raw = details.get("email").and_then(Value::as_str).unwrap_or("");
                let email = phonemail::validate_email_syntax(raw);
                if !email.is_empty() {
                    record.insert("email".into(), json!(email));
                    append_evidence(
                        record,
                        "email",
                        parser::make_field_evidence(
                            "found",
                            &site_url,
                            "llm_fallback",
                            &email,
                            raw,
                            &combined_text,
                            "",
                        ),
                    );
                }
            }
            if needs_phone {
                let raw = details.get("phone").and_then(Value::as_str).unwrap_or("");
                let (phone, notes) = phonemail::normalize_phone(raw, &phonemail::DEFAULT_REGIONS);
                if !phone.is_empty() {
                    record.insert("phone".into(), json!(phone));
                    append_evidence(
                        record,
                        "phone",
                        parser::make_field_evidence(
                            "found",
                            &site_url,
                            "llm_fallback",
                            &phone,
                            raw,
                            &combined_text,
                            "",
                        ),
                    );
                } else if !notes.is_empty() {
                    record.insert("notes".into(), json!(notes));
                }
            }
            if needs_region {
                let raw = details.get("region").and_then(Value::as_str).unwrap_or("");
                let region = parser::normalize_state_region(
                    raw,
                    record.get("country").and_then(Value::as_str).unwrap_or(""),
                );
                if !region.is_empty() {
                    record.insert("state_region".into(), json!(region));
                    append_evidence(
                        record,
                        "state_region",
                        parser::make_field_evidence(
                            "found",
                            &site_url,
                            "llm_location_fallback",
                            &region,
                            "",
                            &combined_text,
                            "",
                        ),
                    );
                }
            }
        }
    }

    if !contacts.email.is_empty()
        && record
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
    {
        record.insert("email".into(), json!(contacts.email));
    }
    if !contacts.phone.is_empty()
        && record
            .get("phone")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
    {
        record.insert("phone".into(), json!(contacts.phone));
    }
    record.insert("contact".into(), json!(schema::select_contact(record)));
    record.insert(
        "email_or_contact".into(),
        json!(schema::select_email_or_contact(record)),
    );
}

fn retain_site_location(
    record: &mut Record,
    edited: &[String],
    url: &str,
    html: &str,
    dom: &rust_scraper::ExtractOutput,
    text: &str,
) {
    if !record
        .get("state_region")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
        || edited.iter().any(|field| field == "state_region")
    {
        return;
    }
    let country = record.get("country").and_then(Value::as_str).unwrap_or("");
    let (region, method) = {
        let region = parser::extract_state_region(dom, country, html);
        if !region.is_empty() {
            (region, "website_current_residence_or_address")
        } else {
            let region = parser::extract_current_state_region(text, country);
            if !region.is_empty() {
                (region, "website_current_residence_text")
            } else {
                (
                    parser::extract_structured_state_region(html, country),
                    "website_json_ld_address",
                )
            }
        }
    };
    if !region.is_empty() {
        record.insert("state_region".into(), json!(region));
    }
    append_evidence(
        record,
        "state_region",
        parser::make_field_evidence(
            if region.is_empty() {
                "not_found"
            } else {
                "found"
            },
            url,
            method,
            &region,
            "",
            text,
            "",
        ),
    );
}

fn retain_site_contacts(
    record: &mut Record,
    edited: &[String],
    url: &str,
    text: &str,
    contacts: &phonemail::ContactResult,
    fallback_method: &str,
) {
    for (field, value, raw, method, error) in [
        (
            "email",
            contacts.email.as_str(),
            contacts.raw_email.as_str(),
            contacts.email_source.as_str(),
            "",
        ),
        (
            "phone",
            contacts.phone.as_str(),
            contacts.raw_phone.as_str(),
            contacts.phone_source.as_str(),
            contacts.notes.as_str(),
        ),
    ] {
        if edited.iter().any(|item| item == field)
            || !record
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        {
            continue;
        }
        let status = if !value.is_empty() {
            "found"
        } else if !raw.is_empty() {
            "failed"
        } else {
            "not_found"
        };
        let method = if method.is_empty() {
            fallback_method
        } else if !value.is_empty() {
            method
        } else {
            "phone_validation"
        };
        append_evidence(
            record,
            field,
            parser::make_field_evidence(status, url, method, value, raw, text, error),
        );
    }
}

fn retain_contact_failures(
    record: &mut Record,
    edited: &[String],
    url: &str,
    method: &str,
    error: &str,
) {
    for field in ["email", "phone", "state_region"] {
        if edited.iter().any(|item| item == field)
            || !record
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        {
            continue;
        }
        append_evidence(
            record,
            field,
            parser::make_field_evidence("failed", url, method, "", "", "", error),
        );
    }
}

fn report_phase(
    state: &Mutex<RunState>,
    emitter: &dyn Emitter,
    phase: &str,
    url: &str,
    message: &str,
) {
    {
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        s.current_phase = phase.to_string();
        s.current_url = url.to_string();
        s.current_message = message.to_string();
    }
    progress(state, emitter);
}

fn root_url(base: &str, path: &str) -> String {
    Url::parse(base)
        .and_then(|url| url.join(path))
        .map(|url| url.to_string())
        .unwrap_or_else(|_| path.to_string())
}

fn join_url(base: &str, href: &str) -> String {
    Url::parse(base)
        .and_then(|url| url.join(href))
        .map(|url| url.to_string())
        .unwrap_or_default()
}

fn queue_page(
    queue: &mut Vec<(u8, usize, String)>,
    seen: &mut HashSet<String>,
    url: &str,
    priority: u8,
    site: &str,
) {
    if url.is_empty() || parser::host(url) != parser::host(site) || !seen.insert(url.to_string()) {
        return;
    }
    queue.push((priority, queue.len(), url.to_string()));
}

async fn llm_site_details(settings: &Settings, record: &Record, text: &str) -> Value {
    llm::extract_site_details_with_llm(
        text,
        record.get("country").and_then(Value::as_str).unwrap_or(""),
        &settings.llm_url,
        settings.chat_model(),
        60.0,
    )
    .await
}

fn found_field_labels(record: &Record) -> Vec<String> {
    let mut fields = Vec::new();
    if let Some(site) = record
        .get("website_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        fields.push(if parser::host(site).ends_with(".allauthor.com") {
            "AllAuthor microsite".to_string()
        } else {
            "Website".to_string()
        });
    }
    for (key, label) in [
        ("email", "Email"),
        ("phone", "Phone"),
        ("state_region", "State / Region"),
    ] {
        if record
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty())
        {
            fields.push(label.to_string());
        }
    }
    fields
}

fn append_evidence(record: &mut Record, field: &str, check: Value) {
    let mut evidence = record
        .get("field_evidence")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let mut detail = evidence
        .get(field)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut checks = detail
        .get("checks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !checks.contains(&check) {
        checks.push(check.clone());
    }
    if checks.len() > 12 {
        checks.drain(..checks.len() - 12);
    }
    let status = if checks
        .iter()
        .any(|item| item.get("status").and_then(Value::as_str) == Some("found"))
    {
        "found"
    } else {
        check
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("not_checked")
    };
    detail.insert("status".into(), json!(status));
    detail.insert("checks".into(), json!(checks));
    evidence.insert(field.into(), Value::Object(detail));
    record.insert(
        "field_evidence".into(),
        json!(serde_json::to_string(&Value::Object(evidence)).unwrap_or_else(|_| "{}".into())),
    );
}

fn progress(state: &Mutex<RunState>, emitter: &dyn Emitter) {
    emitter.progress(state.lock().unwrap_or_else(|e| e.into_inner()).snapshot());
}
