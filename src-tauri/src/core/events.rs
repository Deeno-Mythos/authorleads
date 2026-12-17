//! Port of `authorleads/events.py` — the event protocol shared by the CLI and
//! the (former) Tauri sidecar.
//!
//! One JSON object per event:
//!
//! ```json
//! {"event":"progress", "pages":3, "leads":1, "errors":0}
//! {"event":"record", "record":{"name":"Jane"}}
//! {"event":"error", "source_url":"...", "message":"..."}
//! {"event":"done", "stats":{"leads":1}}
//! ```
//!
//! Python wrote these lines to stdout for the parent process to parse. The
//! folded build keeps the exact same object shape but delivers it through a
//! [`Callback`] into Tauri's event channel; [`JsonLines`] is retained for the
//! standalone CLI and for sidecar-compatibility tests.
//!
//! `force_utf8_stdio` has no Rust equivalent: `println!`/`Write` always emit
//! UTF-8 bytes, so the cp1252 corner the Python helper worked around cannot
//! happen here.

use std::io::Write;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

/// Anything that can carry one event to the outside world.
pub trait Emitter: Send + Sync {
    /// `emit(event, **payload)`.
    fn emit(&self, event: &str, payload: Value);

    // --------------------------------------------------------- convenience --
    fn progress(&self, payload: Value) {
        self.emit("progress", payload);
    }

    fn record(&self, record: Value) {
        self.emit("record", json!({ "record": record }));
    }

    fn error(&self, message: &str, source_url: &str, extra: Value) {
        let mut obj = Map::new();
        obj.insert("message".to_string(), json!(message));
        obj.insert("source_url".to_string(), json!(source_url));
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                obj.insert(key, value);
            }
        }
        self.emit("error", Value::Object(obj));
    }

    fn done(&self, stats: Value) {
        self.emit("done", json!({ "stats": stats }));
    }
}

/// Discards everything (used for plain human-facing runs).
pub struct NullEmitter;

impl Emitter for NullEmitter {
    fn emit(&self, _event: &str, _payload: Value) {}
}

/// Writes one JSON object per line to `sink`.
///
/// Thread-safe: the reader thread emits `response` events while the scrape
/// worker emits `record`/`progress`; without the lock their writes could
/// interleave mid-line and corrupt the stream.
pub struct JsonLines {
    state: Mutex<JsonLinesState>,
}

struct JsonLinesState {
    sink: Box<dyn Write + Send>,
    enabled: bool,
}

impl JsonLines {
    pub fn new(sink: Box<dyn Write + Send>) -> Self {
        Self {
            state: Mutex::new(JsonLinesState {
                sink,
                enabled: true,
            }),
        }
    }

    /// The sidecar's stdout emitter.
    pub fn stdout() -> Self {
        Self::new(Box::new(std::io::stdout()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, JsonLinesState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }
}

impl Emitter for JsonLines {
    fn emit(&self, event: &str, payload: Value) {
        let mut state = self.lock();
        if !state.enabled {
            return;
        }
        let mut obj = Map::new();
        obj.insert("event".to_string(), json!(event));
        if let Value::Object(payload) = payload {
            for (key, value) in payload {
                obj.insert(key, value);
            }
        }
        let mut line = match serde_json::to_string(&Value::Object(obj)) {
            Ok(line) => line,
            Err(_) => return,
        };
        line.push('\n');
        if state.sink.write_all(line.as_bytes()).is_err() || state.sink.flush().is_err() {
            // Parent went away; stop trying.
            state.enabled = false;
        }
    }
}

/// Hands each event to a closure. This is how the folded Tauri build forwards
/// events to the frontend (`app.emit("sidecar", ...)`).
pub struct Callback {
    handler: Arc<dyn Fn(&str, &Value) + Send + Sync>,
}

impl Callback {
    pub fn new(handler: impl Fn(&str, &Value) + Send + Sync + 'static) -> Self {
        Self {
            handler: Arc::new(handler),
        }
    }
}

impl Emitter for Callback {
    fn emit(&self, event: &str, payload: Value) {
        (self.handler)(event, &payload);
    }
}

/// Captures every event in memory (the tests' `CapturingEmitter`).
#[derive(Default)]
pub struct Recorder {
    events: Mutex<Vec<(String, Value)>>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every `(event, payload)` in emission order.
    pub fn events(&self) -> Vec<(String, Value)> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The payloads of every event named `event`.
    pub fn of(&self, event: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|(name, _)| name == event)
            .map(|(_, payload)| payload)
            .collect()
    }
}

impl Emitter for Recorder {
    fn emit(&self, event: &str, payload: Value) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((event.to_string(), payload));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_lines_shape_matches_the_protocol() {
        let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let emitter = JsonLines::new(Box::new(Shared(buf.clone())));
        emitter.progress(json!({"pages": 3, "leads": 1, "errors": 0}));
        emitter.record(json!({"name": "Jane"}));
        emitter.error("boom", "https://a/", json!({"attempts": 2}));
        emitter.done(json!({"leads": 1}));

        let text = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["event"], json!("progress"));
        assert_eq!(lines[0]["pages"], json!(3));
        assert_eq!(lines[1]["record"]["name"], json!("Jane"));
        assert_eq!(lines[2]["message"], json!("boom"));
        assert_eq!(lines[2]["source_url"], json!("https://a/"));
        assert_eq!(lines[2]["attempts"], json!(2));
        assert_eq!(lines[3]["stats"]["leads"], json!(1));
    }

    #[test]
    fn null_emitter_swallows_everything() {
        let emitter = NullEmitter;
        emitter.progress(json!({"pages": 1}));
        emitter.error("nope", "", Value::Null);
    }

    #[test]
    fn recorder_keeps_order_and_filters_by_event() {
        let recorder = Recorder::new();
        recorder.progress(json!({"pages": 1}));
        recorder.record(json!({"name": "A"}));
        recorder.progress(json!({"pages": 2}));
        assert_eq!(recorder.events().len(), 3);
        assert_eq!(recorder.of("progress").len(), 2);
        assert_eq!(recorder.of("record")[0]["record"]["name"], json!("A"));
        assert_eq!(recorder.of("progress")[1]["pages"], json!(2));
    }

    #[test]
    fn callback_forwards_events_to_the_caller() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let emitter = Callback::new(move |event, payload| {
            sink.lock()
                .unwrap()
                .push(format!("{event}:{}", payload["pages"]));
        });
        emitter.progress(json!({"pages": 7}));
        assert_eq!(seen.lock().unwrap().clone(), vec!["progress:7".to_string()]);
    }
}
