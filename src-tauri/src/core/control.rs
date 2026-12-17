//! Port of `authorleads/control.py` — thread-safe run control:
//! start / pause / resume / stop.
//!
//! Semantics
//! ---------
//! start   -> begin a run (no-op if one is already active)
//! pause   -> the worker stops issuing NEW network requests within ~200ms and
//!            holds before the next profile. Work already committed stays saved.
//! resume  -> the worker continues from exactly where it paused
//! stop    -> the worker exits at the next safe point; progress is preserved
//!
//! A pause does NOT consume the crawl-delay budget: the delay deadline is
//! absolute, so pausing can never cause a faster request than robots.txt allows.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

/// How long a `wait` sleeps before re-checking pause/stop (~200 ms, as Python).
const POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Idle,
    Running,
    Paused,
    Stopping,
    Stopped,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Running => "running",
            State::Paused => "paused",
            State::Stopping => "stopping",
            State::Stopped => "stopped",
        }
    }
}

/// What the scrape worker needs from whatever is driving it.
pub trait RunControl: Send + Sync {
    /// True while the worker may keep going.
    fn should_continue(&self) -> bool;
    /// Sleep up to `seconds`, honouring pause and stop.
    ///
    /// Returns `false` if a stop was requested (the caller should abort).
    fn wait(&self, seconds: f64) -> bool;
    /// Block while paused. Returns `false` if a stop was requested.
    fn wait_if_paused(&self) -> bool;
    /// True while a pause is in effect, so an async caller can hold without
    /// blocking its executor. Default: never paused.
    fn is_paused(&self) -> bool {
        false
    }
}

struct Inner {
    state: State,
    /// Set => worker may proceed. Cleared => worker is paused.
    resumed: bool,
    /// Set => worker must exit.
    stopped: bool,
    /// Bumped on every `start` so a worker from a finished run can tell it has
    /// been superseded.
    run_id: u64,
    active_run_id: u64,
}

/// Coordinates the scrape worker with external commands.
pub struct Controller {
    inner: Mutex<Inner>,
    resume: Condvar,
}

impl Default for Controller {
    fn default() -> Self {
        Self::new()
    }
}

impl Controller {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: State::Idle,
                resumed: true,
                stopped: false,
                run_id: 0,
                active_run_id: 0,
            }),
            resume: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------- inspection
    pub fn state(&self) -> State {
        self.lock().state
    }

    pub fn stopped(&self) -> bool {
        self.lock().stopped
    }

    pub fn paused(&self) -> bool {
        self.lock().state == State::Paused
    }

    pub fn snapshot(&self) -> Value {
        let inner = self.lock();
        json!({
            "state": inner.state.as_str(),
            "paused": inner.state == State::Paused,
            "stopped": inner.state == State::Stopped,
            "run_id": inner.run_id,
        })
    }

    // --------------------------------------------------------------- commands
    pub fn start(&self) -> Value {
        let mut inner = self.lock();
        if matches!(inner.state, State::Running | State::Paused) {
            return json!({"ok": false, "reason": format!("already {}", inner.state.as_str())});
        }
        if inner.state == State::Stopping {
            // A worker is still winding down. Starting now would clear the stop
            // flag underneath it and let the old run keep going.
            return json!({"ok": false, "reason": "previous run still stopping"});
        }
        inner.stopped = false;
        inner.resumed = true;
        inner.run_id += 1;
        inner.active_run_id = inner.run_id;
        inner.state = State::Running;
        let run_id = inner.active_run_id;
        self.resume.notify_all();
        json!({"ok": true, "run_id": run_id})
    }

    pub fn pause(&self) -> Value {
        let mut inner = self.lock();
        if inner.state != State::Running {
            return json!({"ok": false, "reason": format!("not running ({})", inner.state.as_str())});
        }
        inner.resumed = false;
        inner.state = State::Paused;
        json!({"ok": true})
    }

    pub fn resume_run(&self) -> Value {
        let mut inner = self.lock();
        if inner.state != State::Paused {
            return json!({"ok": false, "reason": format!("not paused ({})", inner.state.as_str())});
        }
        inner.resumed = true;
        inner.state = State::Running;
        self.resume.notify_all();
        json!({"ok": true})
    }

    pub fn stop(&self) -> Value {
        let mut inner = self.lock();
        if matches!(inner.state, State::Stopped | State::Idle) {
            return json!({"ok": false, "reason": format!("not active ({})", inner.state.as_str())});
        }
        inner.state = State::Stopping;
        // Wake a paused worker so it can observe the stop and exit.
        inner.resumed = true;
        inner.stopped = true;
        self.resume.notify_all();
        json!({"ok": true})
    }

    /// Called by the worker when it has actually exited.
    pub fn mark_stopped(&self) {
        let mut inner = self.lock();
        if matches!(
            inner.state,
            State::Stopping | State::Running | State::Paused
        ) {
            inner.state = State::Stopped;
        }
    }

    /// Return to IDLE so a new run can start after a stop.
    pub fn reset(&self) {
        let mut inner = self.lock();
        inner.stopped = false;
        inner.resumed = true;
        inner.state = State::Idle;
        self.resume.notify_all();
    }
}

impl RunControl for Controller {
    fn should_continue(&self) -> bool {
        !self.stopped()
    }

    fn wait(&self, seconds: f64) -> bool {
        if seconds <= 0.0 {
            return !self.stopped();
        }
        let deadline = Instant::now() + Duration::from_secs_f64(seconds);
        let mut inner = self.lock();
        loop {
            if inner.stopped {
                return false;
            }
            let timeout = if !inner.resumed {
                // Paused: hold here. The deadline is absolute, so simply
                // waiting does not shorten the eventual crawl delay.
                POLL
            } else {
                let now = Instant::now();
                if now >= deadline {
                    return !inner.stopped;
                }
                (deadline - now).min(POLL)
            };
            let (guard, _) = self
                .resume
                .wait_timeout(inner, timeout)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    fn wait_if_paused(&self) -> bool {
        let mut inner = self.lock();
        loop {
            if inner.stopped {
                return false;
            }
            if inner.resumed {
                return true;
            }
            let (guard, _) = self
                .resume
                .wait_timeout(inner, POLL)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    fn is_paused(&self) -> bool {
        self.paused()
    }
}

/// A controller that never blocks on pause and never stops. Used by the plain
/// CLI and by tests so they do not have to construct one.
pub struct AlwaysRun;

impl RunControl for AlwaysRun {
    fn should_continue(&self) -> bool {
        true
    }

    fn wait(&self, seconds: f64) -> bool {
        if seconds > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(seconds));
        }
        true
    }

    fn wait_if_paused(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn start_pause_resume_stop_round_trip() {
        let c = Controller::new();
        assert_eq!(c.state(), State::Idle);
        assert_eq!(c.start()["ok"], json!(true));
        assert_eq!(c.start()["reason"], json!("already running"));

        assert_eq!(c.pause()["ok"], json!(true));
        assert_eq!(c.state(), State::Paused);
        assert!(c.paused());
        assert_eq!(c.resume_run()["ok"], json!(true));
        assert_eq!(c.state(), State::Running);

        assert_eq!(c.stop()["ok"], json!(true));
        assert_eq!(c.state(), State::Stopping);
        assert!(c.stopped());
        assert!(!c.should_continue());
        // A new run cannot start while the old one winds down.
        assert_eq!(c.start()["reason"], json!("previous run still stopping"));

        c.mark_stopped();
        assert_eq!(c.state(), State::Stopped);
        c.reset();
        assert_eq!(c.state(), State::Idle);
        assert!(c.should_continue());
    }

    #[test]
    fn wait_returns_false_only_after_a_stop() {
        let c = Controller::new();
        assert!(c.wait(0.0));
        c.start();
        assert!(c.wait(0.05));
    }

    #[test]
    fn pause_holds_wait_until_resume() {
        let c = Arc::new(Controller::new());
        c.start();
        c.pause();

        let waker = c.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            waker.resume_run();
        });

        let started = Instant::now();
        // The wait must not finish while paused even though the delay is short.
        assert!(c.wait(0.05));
        assert!(started.elapsed() >= Duration::from_millis(120));
        handle.join().unwrap();
    }

    #[test]
    fn stop_releases_a_paused_wait() {
        let c = Arc::new(Controller::new());
        c.start();
        c.pause();

        let stopper = c.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            stopper.stop();
        });

        assert!(!c.wait(5.0));
        handle.join().unwrap();
    }

    #[test]
    fn always_run_is_open_aperture() {
        let always = AlwaysRun;
        assert!(always.should_continue());
        assert!(always.wait_if_paused());
        assert!(always.wait(0.0));
        assert!(always.wait(0.01));
    }

    #[test]
    fn snapshot_matches_the_python_dict() {
        let c = Controller::new();
        c.start();
        let snap = c.snapshot();
        assert_eq!(snap["state"], json!("running"));
        assert_eq!(snap["paused"], json!(false));
        assert_eq!(snap["stopped"], json!(false));
        assert_eq!(snap["run_id"], json!(1));
    }
}
