"""JSON-lines event protocol shared by Phase 1 (CLI) and Phase 2 (Tauri sidecar).

One JSON object per line on **stdout**:

    {"event":"progress", "pages":3, "leads":1, "errors":0, ...}
    {"event":"record",   "record":{...}}
    {"event":"error",    "source_url":"...", "message":"..."}
    {"event":"done",     "stats":{...}}

Everything else (scrapling's own logs, tracebacks, human-readable chatter) must
go to **stderr**, otherwise the parent process cannot parse the stream.
"""
from __future__ import annotations

import json
import sys
import threading
from typing import Any, TextIO


def force_utf8_stdio() -> None:
    """Make stdout/stderr emit UTF-8 whatever the platform codepage is.

    The protocol serialises with `ensure_ascii=False`, so on Windows a curly
    quote in a scraped string would be written as cp1252 byte `0x92`. The
    parent decodes UTF-8, its reader dies mid-stream, and every later command
    times out. Reconfigure once at startup so the wire format is always UTF-8.
    """
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8")  # type: ignore[union-attr]
        except (AttributeError, ValueError, OSError):
            # No `reconfigure` (Python <3.7, pytest's capture wrappers) or
            # not a real text stream -- nothing we can do here.
            pass


class EventEmitter:
    """Writes one JSON object per line to stdout (or a test stream).

    Thread-safe: the sidecar's reader thread emits `response` events while the
    scrape worker emits `record`/`progress`. Without the lock their writes
    could interleave mid-line and corrupt the stream.
    """

    def __init__(self, stream: TextIO | None = None, enabled: bool = True):
        self.stream: TextIO = stream if stream is not None else sys.stdout
        self.enabled = enabled
        self._lock = threading.Lock()

    def emit(self, event: str, **payload: Any) -> None:
        if not self.enabled:
            return
        obj = {"event": event, **payload}
        try:
            line = json.dumps(obj, ensure_ascii=False, default=str) + "\n"
        except (TypeError, ValueError):
            return
        with self._lock:
            try:
                self.stream.write(line)
                self.stream.flush()
            except (BrokenPipeError, ValueError):
                # Parent went away; stop trying.
                self.enabled = False

    # convenience wrappers ---------------------------------------------------
    def progress(self, **payload: Any) -> None:
        self.emit("progress", **payload)

    def record(self, record: dict[str, Any]) -> None:
        self.emit("record", record=record)

    def error(self, message: str, source_url: str = "", **extra: Any) -> None:
        self.emit("error", message=message, source_url=source_url, **extra)

    def done(self, stats: dict[str, Any]) -> None:
        self.emit("done", stats=stats)


class NullEmitter(EventEmitter):
    """Discards everything (used for plain human-facing runs)."""

    def __init__(self) -> None:
        super().__init__(stream=sys.stderr, enabled=False)
