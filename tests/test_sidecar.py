"""Exercise the sidecar protocol exactly as the Tauri shell will.

Spawns `python -m authorleads serve`, drives it over stdin, and validates the
stdout event stream: start/pause/resume/stop + stats/query/export/shutdown.

Run:  python test_sidecar.py
"""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

FAILURES: list[str] = []


def check(label: str, ok: bool, detail: str = "") -> None:
    print(f"[{'ok ' if ok else 'FAIL'}] {label}" + (f" -- {detail}" if detail else ""))
    if not ok:
        FAILURES.append(label)


def main() -> int:
    tmp = Path(tempfile.mkdtemp(prefix="al_sidecar_"))
    print(f"data dir: {tmp}\n")

    proc = subprocess.Popen(
        [sys.executable, "-m", "authorleads", "--data-dir", str(tmp), "serve"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )

    events: list[dict] = []
    stderr_lines: list[str] = []
    done = threading.Event()

    def pump() -> None:
        assert proc.stdout is not None
        for line in proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError:
                events.append({"event": "__BAD_JSON__", "raw": line})
        done.set()

    def pump_err() -> None:
        # Must be drained or the child blocks once the pipe buffer fills.
        assert proc.stderr is not None
        for line in proc.stderr:
            stderr_lines.append(line.rstrip())

    threading.Thread(target=pump, daemon=True).start()
    threading.Thread(target=pump_err, daemon=True).start()

    def send(obj: dict) -> None:
        assert proc.stdin is not None
        proc.stdin.write(json.dumps(obj) + "\n")
        proc.stdin.flush()

    # Cursors so a second wait_for() call returns the NEXT matching event
    # rather than rescanning from the start and re-returning the first one.
    _cursors: dict[str, int] = {}

    def wait_for(
        event: str,
        timeout: float = 30.0,
        predicate: Any = None,
    ) -> dict | None:
        deadline = time.monotonic() + timeout
        pos = _cursors.get(event, 0)
        while time.monotonic() < deadline:
            while pos < len(events):
                e = events[pos]
                pos += 1
                if e.get("event") == event and (predicate is None or predicate(e)):
                    _cursors[event] = pos
                    return e
            time.sleep(0.05)
        _cursors[event] = pos
        return None

    _resp_cursors: dict[int, int] = {}

    def wait_for_response(cid: int, timeout: float = 30.0) -> dict | None:
        deadline = time.monotonic() + timeout
        pos = _resp_cursors.get(cid, 0)
        while time.monotonic() < deadline:
            while pos < len(events):
                e = events[pos]
                pos += 1
                if e.get("event") == "response" and e.get("id") == cid:
                    _resp_cursors[cid] = pos
                    return e
            time.sleep(0.05)
        _resp_cursors[cid] = pos
        return None

    try:
        # 1. handshake -----------------------------------------------------
        ready = wait_for("ready", 15)
        check("ready event", ready is not None,
              json.dumps(ready) if ready else "timeout")

        # 2. ping ----------------------------------------------------------
        send({"id": 1, "cmd": "ping"})
        r = wait_for_response(1)
        check("ping -> response", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")

        # 3. start a 3-profile run with delay 0 ----------------------------
        send({"id": 2, "cmd": "start", "delay": 0, "limit": 3,
              "countries": ["USA", "UK"]})
        r = wait_for_response(2)
        check("start -> response", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")

        st = wait_for("state", 10)
        check("state event emitted", st is not None)

        # 4. must produce record + progress events -------------------------
        rec = wait_for("record", 60)
        check("record event", rec is not None,
              json.dumps(rec.get("record", {}).get("name")) if rec else "timeout")

        prog = wait_for("progress", 60)
        check("progress event", prog is not None)

        # 5. pause ---------------------------------------------------------
        send({"id": 3, "cmd": "pause"})
        r = wait_for_response(3)
        check("pause accepted", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")

        # 6. stats while paused -------------------------------------------
        send({"id": 4, "cmd": "stats"})
        r = wait_for_response(4)
        check("stats while paused", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")
        if r:
            d = r.get("data", {})
            check("stats has profiles_scraped", "profiles_scraped" in d)
            check("stats reports paused", d.get("state") == "paused",
                  str(d.get("state")))

        # 7. resume --------------------------------------------------------
        send({"id": 5, "cmd": "resume"})
        r = wait_for_response(5)
        check("resume accepted", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")

        # 8. wait for the run to finish ------------------------------------
        fin = wait_for("done", 120)
        check("done event", fin is not None, "timeout")
        if fin:
            s = fin.get("stats", {})
            check("done has stats", isinstance(s, dict) and "profiles_scraped" in s,
                  json.dumps({k: s.get(k) for k in ("profiles_scraped", "leads_found", "errors")}))
            check("run was not stopped", s.get("stopped") is False,
                  str(s.get("stopped")))

        # 9. query ---------------------------------------------------------
        send({"id": 6, "cmd": "query", "all": True, "limit": 100})
        r = wait_for_response(6)
        check("query -> response", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")
        if r:
            rows = r.get("data", {}).get("rows", [])
            check("query returned rows", len(rows) > 0, f"count={len(rows)}")
            if rows:
                check("row has source_url", "source_url" in rows[0])

        # 10. export -------------------------------------------------------
        out_csv = tmp / "exported.csv"
        send({"id": 7, "cmd": "export", "path": str(out_csv)})
        r = wait_for_response(7)
        check("export -> response", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")
        check("csv written", out_csv.exists())
        if out_csv.exists():
            raw = out_csv.read_bytes()
            check("csv has BOM", raw[:3] == b"\xef\xbb\xbf")

        # 11. start/stop cycle (fresh run) ---------------------------------
        send({"id": 8, "cmd": "start", "delay": 0, "limit": 50})
        r = wait_for_response(8)
        check("second start accepted", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")

        time.sleep(1.0)
        send({"id": 9, "cmd": "stop"})
        r = wait_for_response(9)
        check("stop accepted", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")

        # Must be run 2's stop -- run 1 also emitted a `stopped` state, and a
        # loose predicate would silently satisfy itself with that older event.
        st = wait_for("state", 20,
                      lambda e: e.get("state") == "stopped"
                      and e.get("run_id") == 2)
        check("stopped state reported for run 2",
              st is not None and st.get("run_id") == 2,
              json.dumps(st) if st else "timeout")

        # 12. bad input must not kill the process --------------------------
        assert proc.stdin is not None
        proc.stdin.write("this is not json\n")
        proc.stdin.flush()
        send({"id": 10, "cmd": "stats"})
        r = wait_for_response(10)
        check("survives bad JSON line", r is not None and r.get("ok") is True,
              json.dumps(r) if r else "timeout")

        send({"id": 11, "cmd": "no_such_command"})
        r = wait_for_response(11)
        check("unknown command -> error response",
              r is not None and r.get("ok") is False,
              json.dumps(r) if r else "timeout")

        # 13. clean shutdown ------------------------------------------------
        send({"id": 12, "cmd": "shutdown"})
        try:
            proc.wait(timeout=20)
            check("exits cleanly", proc.returncode == 0,
                  f"rc={proc.returncode}")
        except subprocess.TimeoutExpired:
            proc.kill()
            check("exits cleanly", False, "timeout -> killed")

        # 14. every stdout line must be valid JSON --------------------------
        bad = [e for e in events if e.get("event") == "__BAD_JSON__"]
        check("all stdout lines are valid JSON", not bad,
              json.dumps(bad[:2]) if bad else f"{len(events)} lines")

        # 15. required event types present ---------------------------------
        kinds = {e.get("event") for e in events}
        for required in ("ready", "state", "record", "progress", "done", "response"):
            check(f"event type {required!r} present", required in kinds,
                  f"seen={sorted(k for k in kinds if k)}")

        print("\n--- sample events ---")
        for e in events[:8]:
            print("  " + json.dumps(e, ensure_ascii=False)[:160])

    finally:
        if proc.poll() is None:
            proc.kill()

    print()
    if FAILURES:
        print(f"SIDECAR TEST FAILED ({len(FAILURES)}):")
        for f in FAILURES:
            print(f"  - {f}")
        return 1
    print("ALL SIDECAR TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
