"""Thread-safe run control: start / pause / resume / stop.

The sidecar reads commands on stdin on a reader thread while the scrape runs
on a worker thread, so every mutation here must be safe from any thread.

Semantics
---------
start   -> begin a run (no-op if one is already active)
pause   -> the worker stops issuing NEW network requests within ~200ms and
           holds before the next profile. Work already committed stays saved.
resume  -> the worker continues from exactly where it paused
stop    -> the worker exits at the next safe point; progress is preserved

A pause does NOT consume the crawl-delay budget: the delay deadline is
absolute, so pausing can never cause a faster request than robots.txt allows.
"""
from __future__ import annotations

import threading
import time
from enum import Enum
from typing import Any


class State(str, Enum):
    IDLE = "idle"
    RUNNING = "running"
    PAUSED = "paused"
    STOPPING = "stopping"
    STOPPED = "stopped"


class Controller:
    """Coordinates the scrape worker with external commands."""

    def __init__(self) -> None:
        self._lock = threading.RLock()
        self._state: State = State.IDLE
        # Set => worker may proceed. Cleared => worker is paused.
        self._resume = threading.Event()
        self._resume.set()
        # Set => worker must exit.
        self._stop = threading.Event()
        # Bumped on every start() so a worker from a finished run can tell it
        # has been superseded.
        self._run_id = 0
        self._active_run_id = 0

    # ------------------------------------------------------------- inspection
    @property
    def state(self) -> State:
        with self._lock:
            return self._state

    @property
    def stopped(self) -> bool:
        return self._stop.is_set()

    @property
    def paused(self) -> bool:
        with self._lock:
            return self._state is State.PAUSED

    def should_continue(self) -> bool:
        """True while the worker may keep going."""
        return not self._stop.is_set()

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            return {
                "state": self._state.value,
                "paused": self._state is State.PAUSED,
                "stopped": self._state is State.STOPPED,
                "run_id": self._run_id,
            }

    # --------------------------------------------------------------- commands
    def start(self) -> dict[str, Any]:
        with self._lock:
            if self._state in (State.RUNNING, State.PAUSED):
                return {"ok": False, "reason": f"already {self._state.value}"}
            if self._state is State.STOPPING:
                # A worker is still winding down. Starting now would clear the
                # stop flag underneath it and let the old run keep going.
                return {"ok": False, "reason": "previous run still stopping"}
            self._stop.clear()
            self._resume.set()
            self._run_id += 1
            self._active_run_id = self._run_id
            self._state = State.RUNNING
            return {"ok": True, "run_id": self._active_run_id}

    def pause(self) -> dict[str, Any]:
        with self._lock:
            if self._state is not State.RUNNING:
                return {"ok": False, "reason": f"not running ({self._state.value})"}
            self._resume.clear()
            self._state = State.PAUSED
            return {"ok": True}

    def resume(self) -> dict[str, Any]:
        with self._lock:
            if self._state is not State.PAUSED:
                return {"ok": False, "reason": f"not paused ({self._state.value})"}
            self._resume.set()
            self._state = State.RUNNING
            return {"ok": True}

    def stop(self) -> dict[str, Any]:
        with self._lock:
            if self._state in (State.STOPPED, State.IDLE):
                return {"ok": False, "reason": f"not active ({self._state.value})"}
            self._state = State.STOPPING
            # Wake a paused worker so it can observe the stop and exit.
            self._resume.set()
            self._stop.set()
            return {"ok": True}

    def mark_stopped(self) -> None:
        """Called by the worker when it has actually exited."""
        with self._lock:
            if self._state in (State.STOPPING, State.RUNNING, State.PAUSED):
                self._state = State.STOPPED

    def reset(self) -> None:
        """Return to IDLE so a new run can start after a stop."""
        with self._lock:
            self._stop.clear()
            self._resume.set()
            self._state = State.IDLE

    # ------------------------------------------------------------ worker side
    def wait(self, seconds: float) -> bool:
        """Sleep up to `seconds`, honouring pause and stop.

        Returns False if a stop was requested (caller should abort), True if
        the full delay elapsed. Pausing holds here without burning the delay
        budget, so a resumed run still waits out robots.txt's Crawl-Delay.
        """
        if seconds <= 0:
            return not self.stopped

        deadline = time.monotonic() + seconds
        while True:
            if self.stopped:
                return False

            if not self._resume.is_set():
                # Paused: hold, but do not let the deadline advance past us
                # in a way that would shorten the eventual delay -- the
                # deadline is absolute, so we simply wait here.
                self._resume.wait(0.2)
                continue

            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return not self.stopped
            time.sleep(min(0.2, remaining))

    def wait_if_paused(self) -> bool:
        """Block while paused. Returns False if a stop was requested."""
        while not self.stopped:
            if self._resume.is_set():
                return True
            self._resume.wait(0.2)
        return False


# A controller that never blocks, never pauses and never stops. Used by the
# plain CLI and by tests so they do not have to construct one.
class AlwaysRun(Controller):
    def wait(self, seconds: float) -> bool:
        if seconds > 0:
            time.sleep(seconds)
        return True

    def wait_if_paused(self) -> bool:
        return True

    def should_continue(self) -> bool:
        return True
