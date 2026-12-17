//! AuthorLeads Tauri shell. Scraping and persistence run in this process.

pub mod core;
pub mod store;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use core::config::Settings;
use core::control::{Controller, State};
use core::events::{Callback, Emitter as CoreEmitter};
use core::exporter::{self, Scope};
use core::runner;
use serde_json::{json, Map, Value};
use store::Store;
use tauri::{AppHandle, Emitter, Manager};

struct Backend {
    settings: Mutex<Settings>,
    store: Mutex<Option<Arc<Store>>>,
    controller: Arc<Controller>,
    ready: Mutex<bool>,
    llama: Mutex<Option<Child>>,
}

impl Backend {
    fn new() -> Self {
        Self {
            settings: Mutex::new(Settings::default()),
            store: Mutex::new(None),
            controller: Arc::new(Controller::new()),
            ready: Mutex::new(false),
            llama: Mutex::new(None),
        }
    }

    fn emit(&self, app: &AppHandle, event: &str, payload: Value) {
        let mut body = Map::new();
        body.insert("event".into(), json!(event));
        if let Value::Object(fields) = payload {
            body.extend(fields);
        }
        let _ = app.emit("sidecar", Value::Object(body));
    }

    fn store(&self) -> Result<Arc<Store>, String> {
        self.store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "database is not initialized".to_string())
    }
}

fn default_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("AUTHORLEADS_DATA_DIR") {
        if !path.is_empty() {
            return Ok(PathBuf::from(path));
        }
    }
    if cfg!(debug_assertions) {
        return Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("data"));
    }
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("authorleads"))
}

fn paths(app: &AppHandle) -> Result<(PathBuf, Settings), String> {
    let dir = default_data_dir(app)?;
    let mut settings = Settings::default();
    settings.data_dir = dir.clone();
    settings.ensure_dirs().map_err(|e| e.to_string())?;
    Ok((dir, settings))
}

fn find_llama_server(settings: &Settings) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let name = "llama-server.exe";
    #[cfg(not(target_os = "windows"))]
    let name = "llama-server";
    let mut candidates = vec![settings.data_dir.join(name)];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(name));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join(name)));
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn cached_hf_model(model: &str) -> Option<PathBuf> {
    let (repo, quant) = model.split_once(':')?;
    let cache = std::env::var_os("HF_HUB_CACHE")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HF_HOME").map(|home| PathBuf::from(home).join("hub")))
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|home| PathBuf::from(home).join(".cache/huggingface/hub"))
        })?;
    let repo_dir = cache.join(format!("models--{}", repo.replace('/', "--")));
    let snapshots = std::fs::read_dir(repo_dir.join("snapshots")).ok()?;
    for snapshot in snapshots.flatten() {
        let files = std::fs::read_dir(snapshot.path()).ok()?;
        for file in files.flatten() {
            let path = file.path();
            let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
            if !name.ends_with(".gguf") || !name.contains(&quant.to_ascii_lowercase()) {
                continue;
            }
            let target = std::fs::read_link(&path).unwrap_or(path.clone());
            let target = if target.is_absolute() {
                target
            } else {
                path.parent()?.join(target)
            };
            if target.is_file() {
                return Some(target);
            }
        }
    }
    None
}

fn launch_llama(settings: &Settings) -> Result<Child, String> {
    let exe = find_llama_server(settings).ok_or_else(|| {
        "llama-server not found. Install llama.cpp and add llama-server to PATH or place it next to the app.".to_string()
    })?;
    let port = tauri::Url::parse(&settings.llm_url)
        .ok()
        .and_then(|url| url.port_or_known_default())
        .unwrap_or(8080);
    let log = std::fs::File::create(settings.data_dir.join("llama-server.log"))
        .map_err(|e| format!("open llama-server log: {e}"))?;
    let mut command = Command::new(exe);
    if let Some(model) = cached_hf_model(&settings.llm_model) {
        command.arg("-m").arg(model);
    } else {
        command.arg("-hf").arg(&settings.llm_model);
    }
    command
        .args([
            "--port",
            &port.to_string(),
            "--ctx-size",
            "4096",
            // llama.cpp cannot mmap Hugging Face snapshot links on some Windows builds.
            "--load-mode",
            "none",
        ])
        .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
        .stderr(Stdio::from(log));
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
        .spawn()
        .map_err(|e| format!("start llama-server: {e}"))
}

async fn wait_for_stop(controller: &Controller) {
    while !controller.stopped() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn run_until_stopped<F: std::future::Future>(
    controller: &Controller,
    task: F,
) -> Option<F::Output> {
    tokio::select! {
        result = task => Some(result),
        _ = wait_for_stop(controller) => None,
    }
}

#[tauri::command]
fn sidecar_start(
    app: AppHandle,
    state: tauri::State<'_, Backend>,
    payload: Option<Value>,
) -> Result<(), String> {
    let mut settings = paths(&app)?.1;
    if let Some(dir) = payload
        .as_ref()
        .and_then(|v| v.get("data_dir"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        settings.data_dir = PathBuf::from(dir);
        settings.ensure_dirs().map_err(|e| e.to_string())?;
    }
    let store =
        Arc::new(Store::open(&settings.db_path()).map_err(|e| format!("open database: {e}"))?);
    *state.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings.clone();
    *state.store.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
    *state.ready.lock().unwrap_or_else(|e| e.into_inner()) = true;
    state.emit(
        &app,
        "ready",
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "db": settings.db_path().to_string_lossy(),
            "csv": settings.csv_path().to_string_lossy(),
            "state": state.controller.state().as_str()
        }),
    );
    Ok(())
}

#[tauri::command]
fn sidecar_stop(app: AppHandle, state: tauri::State<'_, Backend>) {
    let _ = state.controller.stop();
    *state.ready.lock().unwrap_or_else(|e| e.into_inner()) = false;
    state.emit(&app, "exited", Value::Null);
}

#[tauri::command]
fn sidecar_status(state: tauri::State<'_, Backend>) -> Value {
    json!({"running": *state.ready.lock().unwrap_or_else(|e| e.into_inner()), "pid": null, "argv": []})
}

#[tauri::command]
async fn sidecar_send(
    app: AppHandle,
    state: tauri::State<'_, Backend>,
    payload: Value,
) -> Result<(), String> {
    let id = payload.get("id").cloned().unwrap_or(Value::Null);
    let cmd = payload
        .get("cmd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let result = match cmd.as_str() {
        "start" => {
            let controller = state.controller.clone();
            if matches!(
                controller.state(),
                State::Running | State::Paused | State::Stopping
            ) {
                Err(format!(
                    "cannot start while {}",
                    controller.state().as_str()
                ))
            } else {
                {
                    let mut settings = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                    for key in [
                        "delay",
                        "jitter",
                        "concurrency",
                        "retries",
                        "timeout",
                        "user_agent",
                        "llm_enabled",
                        "scrape_personal_websites",
                        "browser_fallback",
                        "website_search_enabled",
                        "web_search_enabled",
                        "llm_url",
                        "llm_model",
                    ] {
                        if let Some(value) = payload.get(key) {
                            let mut json_settings = settings.to_dict();
                            json_settings[key] = value.clone();
                            if let Some(updated) = Settings::from_dict(&json_settings) {
                                *settings = updated;
                            }
                        }
                    }
                }
                let started = controller.start();
                if started.get("ok") != Some(&json!(true)) {
                    Err(started["reason"]
                        .as_str()
                        .unwrap_or("could not start")
                        .to_string())
                } else {
                    let settings = state
                        .settings
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let store = state.store()?;
                    let emitter: Arc<dyn CoreEmitter> = Arc::new(Callback::new({
                        let app = app.clone();
                        move |event, payload| {
                            let mut body = Map::new();
                            body.insert("event".into(), json!(event));
                            if let Value::Object(fields) = payload {
                                body.extend(fields.clone());
                            }
                            let _ = app.emit("sidecar", Value::Object(body));
                        }
                    }));
                    let limit = payload
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize);
                    let countries = payload
                        .get("countries")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_else(|| settings.target_countries.clone());
                    let rescrape = payload
                        .get("rescrape_missing")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let controller2 = controller.clone();
                    let app2 = app.clone();
                    let store2 = store.clone();
                    let emitter2 = emitter.clone();
                    tauri::async_runtime::spawn(async move {
                        let result = run_until_stopped(
                            controller2.as_ref(),
                            runner::run(
                                settings,
                                store,
                                emitter,
                                limit,
                                countries,
                                controller2.clone(),
                                rescrape,
                            ),
                        )
                        .await;
                        let result = if result.is_none() {
                            let mut stats = store2.stats().unwrap_or_default();
                            stats.insert("stopped".into(), json!(true));
                            stats.insert("paused".into(), json!(false));
                            emitter2.done(Value::Object(stats));
                            Ok(Value::Null)
                        } else {
                            result.expect("runner result selected")
                        };
                        if let Err(error) = result {
                            let mut body = Map::new();
                            body.insert("message".into(), json!(error));
                            body.insert("source_url".into(), json!(""));
                            let mut event = Map::new();
                            event.insert("event".into(), json!("error"));
                            event.extend(body);
                            let _ = app2.emit("sidecar", Value::Object(event));
                        }
                        controller2.mark_stopped();
                        let mut event = Map::new();
                        event.insert("event".into(), json!("state"));
                        event.extend(
                            controller2
                                .snapshot()
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                        );
                        let _ = app2.emit("sidecar", Value::Object(event));
                    });
                    state.emit(&app, "state", controller.snapshot());
                    Ok(json!({"ok": true, "state": controller.snapshot()["state"]}))
                }
            }
        }
        "pause" => {
            let outcome = command_result(state.controller.pause());
            if outcome.is_ok() {
                state.emit(&app, "state", state.controller.snapshot());
            }
            outcome
        }
        "resume" => {
            let outcome = command_result(state.controller.resume_run());
            if outcome.is_ok() {
                state.emit(&app, "state", state.controller.snapshot());
            }
            outcome
        }
        "stop" => {
            let outcome = command_result(state.controller.stop());
            if outcome.is_ok() {
                state.emit(&app, "state", state.controller.snapshot());
            }
            outcome
        }
        "stats" => {
            let mut stats = state.store()?.stats().map_err(|e| e.to_string())?;
            stats.extend(
                state
                    .controller
                    .snapshot()
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            Ok(Value::Object(stats))
        }
        "query" => {
            let store = state.store()?;
            let search = payload.get("search").and_then(Value::as_str).unwrap_or("");
            let country = payload.get("country").and_then(Value::as_str).unwrap_or("");
            let limit = payload.get("limit").and_then(Value::as_i64).unwrap_or(500);
            let offset = payload.get("offset").and_then(Value::as_i64).unwrap_or(0);
            let rows = if payload.get("all").and_then(Value::as_bool).unwrap_or(false) {
                store.all_authors(search, country, limit, offset)
            } else {
                store.leads(search, country, "", limit, offset)
            }
            .map_err(|e| e.to_string())?;
            Ok(json!({"count": rows.len(), "rows": rows}))
        }
        "update_author" => {
            let source = payload
                .get("source_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            let updates = payload
                .get("updates")
                .and_then(Value::as_object)
                .ok_or("updates must be an object")?;
            let record = state
                .store()?
                .update_author(source, updates)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("author not found: {source}"))?;
            Ok(json!({"record": record}))
        }
        "reset" => {
            if matches!(
                state.controller.state(),
                State::Running | State::Paused | State::Stopping
            ) {
                Err(format!(
                    "cannot reset while {}",
                    state.controller.state().as_str()
                ))
            } else {
                let store = state.store()?;
                store.reset_all().map_err(|e| e.to_string())?;
                let settings = state
                    .settings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if settings.cache_dir().exists() {
                    std::fs::remove_dir_all(settings.cache_dir()).map_err(|e| e.to_string())?;
                    std::fs::create_dir_all(settings.cache_dir()).map_err(|e| e.to_string())?;
                }
                Ok(json!({"ok": true, "stats": store.stats().map_err(|e| e.to_string())?}))
            }
        }
        "export" => {
            let settings = state
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let format = payload
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("csv");
            let scope = Scope::parse(
                payload
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("all"),
            );
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    settings.csv_path().with_extension(if format == "xlsx" {
                        "xlsx"
                    } else {
                        "csv"
                    })
                });
            let fmt = if path.extension().and_then(|v| v.to_str()) == Some("xlsx") {
                "xlsx"
            } else {
                format
            };
            let rows = state
                .store()?
                .leads("", "", "", 1_000_000, 0)
                .map_err(|e| e.to_string())?;
            let count = if fmt == "xlsx" {
                exporter::export_xlsx(&rows, &path, scope).map_err(|e| e.to_string())?
            } else {
                exporter::export_csv(&rows, &path, scope).map_err(|e| e.to_string())?
            };
            Ok(
                json!({"path": path.to_string_lossy(), "count": count, "format": fmt, "scope": scope.as_str()}),
            )
        }
        "ping" => Ok(json!({"pong": true, "state": state.controller.state().as_str()})),
        "enrich" => {
            if matches!(
                state.controller.state(),
                State::Running | State::Paused | State::Stopping
            ) {
                Err(format!(
                    "cannot enrich while {}",
                    state.controller.state().as_str()
                ))
            } else {
                {
                    let mut settings = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                    for key in [
                        "browser_fallback",
                        "web_search_enabled",
                        "llm_enabled",
                        "llm_url",
                        "llm_model",
                    ] {
                        if let Some(value) = payload.get(key) {
                            let mut updated = settings.to_dict();
                            updated[key] = value.clone();
                            if let Some(next) = Settings::from_dict(&updated) {
                                *settings = next;
                            }
                        }
                    }
                }
                let settings = state
                    .settings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                runner::enrich_existing(
                    settings,
                    state.store()?,
                    Arc::new(Callback::new({
                        let app = app.clone();
                        move |event, payload| {
                            let mut body = Map::new();
                            body.insert("event".into(), json!(event));
                            if let Value::Object(fields) = payload {
                                body.extend(fields.clone());
                            }
                            let _ = app.emit("sidecar", Value::Object(body));
                        }
                    })),
                    state.controller.clone(),
                    payload
                        .get("all_authors")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
                .await
            }
        }
        "verify_website" => {
            if matches!(
                state.controller.state(),
                State::Running | State::Paused | State::Stopping
            ) {
                Err(format!(
                    "cannot verify while {}",
                    state.controller.state().as_str()
                ))
            } else {
                let source = payload
                    .get("source_url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let candidate = payload
                    .get("candidate_url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if source.is_empty() || candidate.is_empty() {
                    Err("source_url and candidate_url are required".into())
                } else {
                    let store = state.store()?;
                    match store.get_author(source).map_err(|e| e.to_string())? {
                        None => Err(format!("author not found: {source}")),
                        Some(record) => {
                            let settings = {
                                let mut settings =
                                    state.settings.lock().unwrap_or_else(|e| e.into_inner());
                                for key in [
                                    "website_search_enabled",
                                    "llm_enabled",
                                    "llm_url",
                                    "llm_model",
                                ] {
                                    if let Some(value) = payload.get(key) {
                                        let mut updated = settings.to_dict();
                                        updated[key] = value.clone();
                                        if let Some(next) = Settings::from_dict(&updated) {
                                            *settings = next;
                                        }
                                    }
                                }
                                settings.clone()
                            };
                            if !settings.website_search_enabled {
                                Ok(
                                    json!({"record":record,"verified":false,"error":"Website Search is disabled in Settings."}),
                                )
                            } else if !settings.llm_enabled {
                                Ok(
                                    json!({"record":record,"verified":false,"error":"Enable the local LLM in Settings to verify this website."}),
                                )
                            } else {
                                let mut identity = Map::new();
                                for (label, field) in [
                                    ("AllAuthor profile URL", "source_url"),
                                    ("Known book title", "book_title"),
                                    ("Country", "country"),
                                    ("State or region", "state_region"),
                                    ("Previously listed website", "listed_website"),
                                ] {
                                    identity.insert(
                                        label.into(),
                                        record.get(field).cloned().unwrap_or(Value::Null),
                                    );
                                }
                                let mut fetcher = core::fetcher::PoliteFetcher::with_controller(
                                    &settings,
                                    state.controller.clone(),
                                );
                                match core::website_search::verify_candidate_website(
                                    record.get("name").and_then(Value::as_str).unwrap_or(""),
                                    candidate,
                                    &mut fetcher,
                                    &settings,
                                    Some(&identity),
                                )
                                .await
                                {
                                    Err(error) => Ok(
                                        json!({"record":record,"verified":false,"error":error.to_string()}),
                                    ),
                                    Ok(verification) if verification["verified"] == true => {
                                        let url = verification["url"].as_str().unwrap_or(candidate);
                                        let evidence =
                                            verification["evidence"].as_str().unwrap_or("");
                                        let updated = store
                                            .save_verified_website(source, url, evidence)
                                            .map_err(|e| e.to_string())?
                                            .ok_or_else(|| format!("author not found: {source}"))?;
                                        state.emit(&app, "record", json!({"record":updated}));
                                        Ok(
                                            json!({"record":updated,"verified":true,"evidence":evidence}),
                                        )
                                    }
                                    Ok(verification) => Ok(
                                        json!({"record":record,"verified":false,"evidence":verification["evidence"]}),
                                    ),
                                }
                            }
                        }
                    }
                }
            }
        }
        "shutdown" => {
            let _ = state.controller.stop();
            Ok(json!({"ok": true}))
        }
        "llm_status" => {
            let settings = {
                let mut settings = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(url) = payload.get("llm_url").and_then(Value::as_str) {
                    settings.llm_url = url.into();
                }
                if let Some(model) = payload.get("llm_model").and_then(Value::as_str) {
                    settings.llm_model = model.into();
                }
                settings.clone()
            };
            let url = settings.llm_url.clone();
            let model = settings.chat_model().to_string();
            let served = core::dual_llm::served_models(&url, 1.5).await;
            let healthy = if settings.lfm_pipeline_enabled {
                core::dual_llm::router_ready(
                    &url,
                    &settings.lfm_model_system1,
                    &settings.lfm_model_system2,
                )
                .await
            } else {
                served.iter().any(|item| item.contains(&model)) || !served.is_empty()
            };
            if healthy {
                Ok(
                    json!({"status":"running","url":url,"model":model,"mode":if settings.lfm_pipeline_enabled {"router"} else {"single"}}),
                )
            } else if payload.get("start").and_then(Value::as_bool) == Some(true) {
                let mut llama = state.llama.lock().unwrap_or_else(|e| e.into_inner());
                if llama
                    .as_mut()
                    .is_some_and(|child| child.try_wait().ok().flatten().is_none())
                {
                    Ok(json!({"status":"starting","url":url,"model":model}))
                } else {
                    *llama = None;
                    match launch_llama(&settings) {
                        Ok(child) => {
                            *llama = Some(child);
                            Ok(json!({"status":"starting","url":url,"model":model}))
                        }
                        Err(error) => {
                            let not_installed = error.starts_with("llama-server not found");
                            Ok(json!({
                                "status":if not_installed {"not_installed"} else {"error"},
                                "url":url,"model":model,"hint":error
                            }))
                        }
                    }
                }
            } else {
                let process_state = {
                    let mut llama = state.llama.lock().unwrap_or_else(|e| e.into_inner());
                    match llama.as_mut() {
                        Some(child) => match child.try_wait() {
                            Ok(None) => "starting".to_string(),
                            Ok(Some(status)) => {
                                *llama = None;
                                let code = status.code().map_or_else(
                                    || "without an exit code".to_string(),
                                    |code| format!("with exit code {code}"),
                                );
                                let log = std::fs::read_to_string(
                                    settings.data_dir.join("llama-server.log"),
                                )
                                .unwrap_or_default();
                                let tail = log.lines().rev().take(8).collect::<Vec<_>>();
                                let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
                                format!("error:{code}:{}", tail)
                            }
                            Err(error) => format!("error:could not check llama-server: {error}"),
                        },
                        None => "stopped".to_string(),
                    }
                };
                if let Some(hint) = process_state.strip_prefix("error:") {
                    let retry = if hint.contains("untrusted mount point")
                        && cached_hf_model(&settings.llm_model).is_some()
                    {
                        launch_llama(&settings).ok()
                    } else {
                        None
                    };
                    if let Some(child) = retry {
                        *state.llama.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
                        Ok(json!({"status":"starting","url":url,"model":model}))
                    } else {
                        Ok(
                            json!({"status":"error","url":url,"model":model,"hint":format!("llama-server exited {hint}")}),
                        )
                    }
                } else {
                    Ok(json!({"status":process_state,"url":url,"model":model}))
                }
            }
        }
        _ => Err(format!("unknown command: {cmd:?}")),
    };
    match result {
        Ok(data) => state.emit(&app, "response", json!({"id":id,"ok":true,"data":data})),
        Err(error) => state.emit(&app, "response", json!({"id":id,"ok":false,"error":error})),
    }
    Ok(())
}

fn command_result(value: Value) -> Result<Value, String> {
    if value["ok"] == false {
        Err(value["reason"]
            .as_str()
            .unwrap_or("command rejected")
            .to_string())
    } else {
        Ok(value)
    }
}

#[tauri::command]
fn app_paths(app: AppHandle) -> Value {
    match paths(&app) {
        Ok((dir, settings)) => json!({
            "data_dir": dir.to_string_lossy(),
            "csv": settings.csv_path().to_string_lossy(),
            "db": settings.db_path().to_string_lossy(),
            "cache": settings.cache_dir().to_string_lossy()
        }),
        Err(error) => json!({"data_dir":null,"csv":null,"db":null,"cache":null,"error":error}),
    }
}

#[tauri::command]
fn open_browser(url: String, title: Option<String>) -> Result<(), String> {
    let _ = title;
    let parsed: tauri::Url = url
        .parse()
        .map_err(|e| format!("invalid url '{url}': {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only HTTP and HTTPS links can be opened".into());
    }
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut c = std::process::Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(parsed.as_str())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(Backend::new())
        .invoke_handler(tauri::generate_handler![
            sidecar_start,
            sidecar_send,
            sidecar_stop,
            sidecar_status,
            app_paths,
            open_browser
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
                let backend = app.state::<Backend>();
                let _ = backend.controller.stop();
                let child = backend
                    .llama
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(mut child) = child {
                    let _ = child.kill();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn stop_cancels_an_in_flight_task_promptly() {
        let controller = Arc::new(Controller::new());
        controller.start();
        let stopper = controller.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            stopper.stop();
        });

        let started = Instant::now();
        let result = run_until_stopped(controller.as_ref(), std::future::pending::<()>()).await;
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_millis(300));
        controller.mark_stopped();
        assert_eq!(controller.state(), State::Stopped);
    }
}
