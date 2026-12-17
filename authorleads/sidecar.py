"""Sidecar process: JSON commands on stdin, JSON events on stdout.

This is the Phase 2 contract. The Tauri shell spawns this process, reads one
JSON object per line from its stdout and forwards them to the UI as Tauri
events; it writes one JSON object per line to the process's stdin to drive it.

stdin  (commands)
    {"id":1, "cmd":"start",   "delay":500, "concurrency":1,
                              "limit":null, "countries":["USA","UK"]}
    {"id":2, "cmd":"pause"}
    {"id":3, "cmd":"resume"}
    {"id":4, "cmd":"stop"}
    {"id":5, "cmd":"stats"}
    {"id":6, "cmd":"query",   "search":"", "country":"", "all":true,
                              "limit":500, "offset":0}
    {"id":7, "cmd":"export",  "path":null}
    {"id":8, "cmd":"shutdown"}

stdout (events)
    {"event":"ready",    "version":"0.1.0", "db":"..."}
    {"event":"state",    "state":"running"}
    {"event":"start",    ...}
    {"event":"record",   "record":{...}}
    {"event":"progress", "pages":3, "leads":1, ...}
    {"event":"error",    "message":"...", "source_url":"..."}
    {"event":"done",     "stats":{...}}
    {"event":"response", "id":5, "ok":true,  "data":{...}}
    {"event":"response", "id":6, "ok":false, "error":"..."}

Everything else (scrapling's logs, tracebacks) goes to stderr.
"""
from __future__ import annotations

import json
import logging
import os
import shutil
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path
from typing import Any

from . import __version__
from .config import Settings
from .control import Controller, State
from .db import Store
from .events import EventEmitter, force_utf8_stdio
from .exporter import export_csv, export_xlsx
from .schema import SPREADSHEET_COLUMNS

log = logging.getLogger("authorleads.sidecar")


def _merge_evidence(existing_raw: Any, incoming_raw: Any, edited: set[str]) -> str:
    try:
        existing = json.loads(existing_raw or "{}")
    except (ValueError, TypeError):
        existing = {}
    try:
        incoming = json.loads(incoming_raw or "{}")
    except (ValueError, TypeError):
        incoming = {}
    if not isinstance(existing, dict):
        existing = {}
    if not isinstance(incoming, dict):
        incoming = {}
    for field_name, detail in incoming.items():
        if field_name in edited:
            continue
        current = existing.get(field_name)
        if isinstance(current, dict) and current.get("status") != "not_checked":
            continue
        existing[field_name] = detail
    return json.dumps(existing, ensure_ascii=False)


# Commands that may mutate the running scrape.
RUN_COMMANDS = {"start", "pause", "resume", "stop"}


class Sidecar:
    def __init__(self, settings: Settings):
        self.settings = settings
        # The desktop app is the new-pipeline client: RUSTScrapling fetch plus
        # the dual LFM2 models. The deterministic parser stays reachable from
        # the CLI only (`python -m authorleads scrape` without --lfm).
        self.settings.lfm_pipeline_enabled = True
        self.settings.ensure_dirs()
        self.store = Store(settings.db_path)
        self.controller = Controller()
        self.out = EventEmitter(stream=sys.stdout, enabled=True)
        self._worker: threading.Thread | None = None
        self._cache_refresh_thread: threading.Thread | None = None
        self._stopping = False
        self._llama_proc: subprocess.Popen[bytes] | None = None
        self._llama_log_path = self.settings.data_dir / "llama-server.log"

    def _refresh_cached_websites_once(self) -> None:
        """Re-check cached allauthor HTML when parser website rules are upgraded."""
        if self.store.get_meta("parser_version") == "8":
            return
        try:
            from . import parser
            from .fetcher import PoliteFetcher
            from .runner import (
                _allauthor_microsite_url,
                _discover_microsite_website,
            )
            from .schema import (
                has_website_from_url,
                select_contact,
                select_email_or_contact,
            )

            fetcher = PoliteFetcher(self.settings, self.controller)
            for rec in self.store.all_authors(limit=10_000):
                cached_html = fetcher.read_cache(rec["source_url"])
                if not cached_html:
                    continue
                parsed = parser.parse_profile(cached_html, rec["source_url"])
                edited = set(self.store._parse_edited_fields(rec.get("edited_fields")))
                changed = False
                merged_evidence = _merge_evidence(
                    rec.get("field_evidence"), parsed.get("field_evidence"), edited
                )
                if merged_evidence != (rec.get("field_evidence") or "{}"):
                    rec["field_evidence"] = merged_evidence
                    changed = True
                if (
                    not rec.get("state_region")
                    and parsed.get("state_region")
                    and "state_region" not in edited
                ):
                    rec["state_region"] = parsed["state_region"]
                    changed = True
                website_url = parsed.get("website_url")
                current_microsite = _allauthor_microsite_url(rec)
                parsed_is_external = bool(
                    website_url and not _allauthor_microsite_url(parsed)
                )
                if (
                    parsed_is_external
                    and (
                        not (rec.get("website_url") or rec.get("listed_website"))
                        or current_microsite
                    )
                    and not edited.intersection({"website_url", "has_website"})
                    and has_website_from_url(website_url)
                ):
                    rec["listed_website"] = parsed["listed_website"]
                    rec["website_source"] = parsed["website_source"]
                    rec["website_url"] = website_url
                    rec["has_website"] = 1
                    changed = True
                if (
                    _allauthor_microsite_url(rec)
                    and not edited.intersection({"website_url", "has_website"})
                    and _discover_microsite_website(
                        rec, fetcher, self.settings, self.controller,
                        fetch_if_missing=False,
                    )
                ):
                    changed = True
                for field in ("email", "phone", "notes"):
                    if not rec.get(field) and parsed.get(field) and field not in edited:
                        rec[field] = parsed[field]
                        changed = True
                if changed:
                    rec["contact"] = select_contact(rec)
                    rec["email_or_contact"] = select_email_or_contact(rec)
                    self.store.save_author(rec)
                    updated = self.store.get_author(rec["source_url"])
                    if updated:
                        self.out.emit("record", record=updated)
            self.store.set_meta("parser_version", "8")
        except Exception:
            log.exception("cached profile refresh failed")

    # ------------------------------------------------------------- lifecycle
    def serve(self) -> int:
        self.out.emit(
            "ready",
            version=__version__,
            db=str(self.settings.db_path),
            csv=str(self.settings.csv_path),
            columns=list(SPREADSHEET_COLUMNS),
            **self.controller.snapshot(),
        )
        self._cache_refresh_thread = threading.Thread(
            target=self._refresh_cached_websites_once,
            name="cached-profile-refresh",
            daemon=True,
        )
        self._cache_refresh_thread.start()

        # stdin is line-buffered JSON. Reading on this thread keeps the
        # worker free to scrape while commands arrive.
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            try:
                cmd = json.loads(line)
            except json.JSONDecodeError as exc:
                self.out.emit("response", id=None, ok=False,
                              error=f"invalid JSON: {exc}")
                continue

            if not isinstance(cmd, dict) or "cmd" not in cmd:
                self.out.emit("response", id=None, ok=False,
                              error="command object must contain 'cmd'")
                continue

            self.dispatch(cmd)
            if self._stopping:
                break

        self._finalize()
        return 0

    def _finalize(self) -> None:
        # Reap the llama.cpp router FIRST (and the per-model children it spawns).
        # The desktop shell asks us to shut down and then hard-kills us after a
        # short grace period; if we joined the worker before reaping, a hard
        # kill would leave the router running and holding port 8080.
        self._terminate_llama()
        worker = self._worker
        if worker is not None and worker.is_alive():
            worker.join(timeout=15)
        cache_refresh = self._cache_refresh_thread
        if cache_refresh is not None and cache_refresh.is_alive():
            cache_refresh.join()
        try:
            self.store.close()
        except Exception:  # noqa: BLE001 - best effort on the way out
            pass

    def _terminate_llama(self) -> None:
        """Stop the router and every llama-server child it launched."""
        proc = self._llama_proc
        if proc is None or proc.poll() is not None:
            return
        try:
            if sys.platform == "win32":
                # terminate() only kills the router parent; the one child per
                # model keeps the port and the GPU/RAM. Kill the whole tree.
                subprocess.run(
                    ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000),
                )
            else:
                proc.terminate()
        except Exception:  # noqa: BLE001 - never fail the shutdown path
            pass

    # -------------------------------------------------------------- dispatch
    def dispatch(self, cmd: dict[str, Any]) -> None:
        name = str(cmd.get("cmd", "")).lower()
        cid = cmd.get("id")
        handler = getattr(self, f"_cmd_{name}", None)
        if handler is None:
            self.out.emit("response", id=cid, ok=False,
                          error=f"unknown command: {name!r}")
            return
        try:
            result = handler(cmd)
        except Exception as exc:  # noqa: BLE001 - never kill the sidecar
            log.exception("command %s failed", name)
            self.out.emit("response", id=cid, ok=False,
                          error=f"{type(exc).__name__}: {exc}")
            return
        if result is None:
            return
        # A handler can decline a command by returning {"ok": False, "reason": ...}
        # (start/pause/resume/stop do this). That is a rejection, not a result:
        # report it as an error so the UI surfaces the reason instead of treating
        # a no-op as a success-shaped reply.
        if isinstance(result, dict) and result.get("ok") is False:
            reason = result.get("reason") or result.get("error") or f"{name} was rejected"
            self.out.emit("response", id=cid, ok=False, error=str(reason))
            return
        self.out.emit("response", id=cid, ok=True, data=result)

    # ------------------------------------------------------------- commands
    def _cmd_start(self, cmd: dict[str, Any]) -> dict[str, Any]:
        # Recover a stale state first. `done` is emitted inside run(), before
        # the worker thread has actually exited and called mark_stopped(), so a
        # fast Start can otherwise race and see RUNNING with no live worker.
        if (
            self._worker is not None
            and not self._worker.is_alive()
            and self.controller.state in (State.RUNNING, State.PAUSED)
        ):
            self.controller.mark_stopped()

        # Refuse while a run is genuinely active, and wait out a stopping one.
        # Starting before the old worker exits would clear its stop flag and
        # let two runs share one Settings/Store.
        if self.controller.state in (State.RUNNING, State.PAUSED, State.STOPPING):
            return {"ok": False,
                    "reason": f"cannot start while {self.controller.state.value}"}

        if self._worker is not None and self._worker.is_alive():
            self._worker.join(timeout=10)
            if self._worker.is_alive():
                return {"ok": False, "reason": "previous run still stopping"}

        # Immediate activity feedback: emit a progress event before loading
        # settings and (optionally) waiting on llama-server, so the UI shows a
        # live "starting" state right away instead of appearing dead until the
        # first profile lands.
        self._emit_idle_progress(
            "Starting scrape",
            "Preparing the run, then enumerating author profiles",
        )

        # Apply any settings the UI sent with the start command.
        for key in ("delay", "jitter", "concurrency", "retries", "timeout"):
            if key in cmd and cmd[key] is not None:
                setattr(self.settings, key, type(getattr(self.settings, key))(
                    cmd[key]
                ))
        if cmd.get("user_agent"):
            self.settings.user_agent = str(cmd["user_agent"])
        if "llm_enabled" in cmd and cmd["llm_enabled"] is not None:
            self.settings.llm_enabled = bool(cmd["llm_enabled"])
        if "scrape_personal_websites" in cmd and cmd["scrape_personal_websites"] is not None:
            self.settings.scrape_personal_websites = bool(cmd["scrape_personal_websites"])
        if "browser_fallback" in cmd and cmd["browser_fallback"] is not None:
            self.settings.browser_fallback = bool(cmd["browser_fallback"])
        if "website_search_enabled" in cmd and cmd["website_search_enabled"] is not None:
            self.settings.website_search_enabled = bool(cmd["website_search_enabled"])
        if "web_search_enabled" in cmd and cmd["web_search_enabled"] is not None:
            self.settings.web_search_enabled = bool(cmd["web_search_enabled"])
        if cmd.get("llm_url"):
            self.settings.llm_url = str(cmd["llm_url"])
        if cmd.get("llm_model"):
            self.settings.llm_model = str(cmd["llm_model"])
        if cmd.get("models_dir"):
            self.settings.lfm_models_dir = str(cmd["models_dir"])

        status = self._ensure_llama_server()
        if status.get("status") in ("no_models", "not_installed"):
            # Fail fast: without the router the run would fall back to wrong
            # output, so refuse to start instead of scraping with stale rules.
            return {"ok": False, "reason": status.get("hint") or "llama.cpp router unavailable"}

        outcome = self.controller.start()
        if not outcome.get("ok"):
            return outcome

        self._worker = threading.Thread(
            target=self._run_scrape,
            kwargs={
                "limit": cmd.get("limit"),
                "countries": tuple(cmd.get("countries") or ("USA", "UK")),
                "rescrape_missing": bool(cmd.get("rescrape_missing")),
            },
            name="authorleads-worker",
            daemon=True,
        )
        self._worker.start()
        self.out.emit("state", **self.controller.snapshot())
        return {"ok": True, **self.controller.snapshot()}

    def _cmd_pause(self, cmd: dict[str, Any]) -> dict[str, Any]:
        outcome = self.controller.pause()
        self.out.emit("state", **self.controller.snapshot())
        return outcome

    def _cmd_resume(self, cmd: dict[str, Any]) -> dict[str, Any]:
        outcome = self.controller.resume()
        self.out.emit("state", **self.controller.snapshot())
        return outcome

    def _cmd_stop(self, cmd: dict[str, Any]) -> dict[str, Any]:
        outcome = self.controller.stop()
        if self._worker is None or not self._worker.is_alive():
            self.controller.mark_stopped()
            self.out.emit("state", **self.controller.snapshot())
            return outcome

        self.out.emit("state", **self.controller.snapshot())
        worker = self._worker
        run_id = self.controller.snapshot()["run_id"]

        def _stop_watchdog() -> None:
            # Wait for the worker to actually exit. Reporting STOPPED while it
            # is still winding down is exactly what made the UI show idle while
            # the process kept working. The worker's own `finally` emits the
            # terminal state, so this only covers a worker that exits without
            # doing so.
            worker.join(timeout=30)
            snap = self.controller.snapshot()
            if (
                snap["state"] == State.STOPPING.value
                and snap["run_id"] == run_id
                and not worker.is_alive()
            ):
                self.controller.mark_stopped()
                stats = self.store.stats()
                stats["stopped"] = True
                stats.update(self.controller.snapshot())
                self.out.emit("done", stats=stats)
                self.out.emit("state", **self.controller.snapshot())

        threading.Thread(target=_stop_watchdog, daemon=True).start()
        return outcome

    def _cmd_stats(self, cmd: dict[str, Any]) -> dict[str, Any]:
        data = self.store.stats()
        data.update(self.controller.snapshot())
        return data

    def _cmd_query(self, cmd: dict[str, Any]) -> dict[str, Any]:
        search = str(cmd.get("search") or "")
        country = str(cmd.get("country") or "")
        limit = int(cmd.get("limit") or 500)
        offset = int(cmd.get("offset") or 0)
        want_all = bool(cmd.get("all"))

        rows = (
            self.store.all_authors(
                search=search, country=country, limit=limit, offset=offset
            )
            if want_all
            else self.store.leads(
                search=search, country=country, limit=limit, offset=offset
            )
        )
        return {"rows": rows, "count": len(rows)}

    def _cmd_export(self, cmd: dict[str, Any]) -> dict[str, Any]:
        fmt = str(cmd.get("format") or "").strip().lower()
        scope = str(cmd.get("scope") or "all").strip().lower()
        if scope not in ("all", "no_website", "has_website"):
            scope = "all"

        raw_path = cmd.get("path")
        if raw_path:
            path = Path(raw_path)
            if not fmt:
                fmt = "xlsx" if path.suffix.lower() == ".xlsx" else "csv"
        else:
            fmt = fmt if fmt in ("csv", "xlsx") else "csv"
            suffix = ".xlsx" if fmt == "xlsx" else ".csv"
            if scope == "all":
                path = self.settings.csv_path.with_suffix(suffix)
            else:
                path = self.settings.csv_path.with_name(
                    f"{self.settings.csv_path.stem}_{scope}{suffix}"
                )

        leads = self.store.leads(limit=1_000_000)
        wanted = cmd.get("rows")
        if isinstance(wanted, list) and wanted:
            keep = {str(url) for url in wanted}
            leads = [row for row in leads if str(row.get("source_url")) in keep]
        count = (
            export_xlsx(leads, path, scope=scope)
            if fmt == "xlsx"
            else export_csv(leads, path, scope=scope)
        )
        return {"path": str(path), "count": count, "format": fmt, "scope": scope}

    def _cmd_review_list(self, cmd: dict[str, Any]) -> dict[str, Any]:
        items = self.store.needs_review_items(limit=int(cmd.get("limit") or 500))
        return {"items": items, "count": len(items)}

    def _cmd_review_resolve(self, cmd: dict[str, Any]) -> dict[str, Any]:
        source_url = str(cmd.get("source_url") or "").strip()
        if not source_url:
            raise ValueError("source_url is required")
        resolved = self.store.resolve_needs_review(source_url)
        return {"resolved": resolved, "stats": self.store.stats()}

    def _cmd_merge(self, cmd: dict[str, Any]) -> dict[str, Any]:
        keep_url = str(cmd.get("keep") or "").strip()
        drop_url = str(cmd.get("drop") or "").strip()
        if not keep_url or not drop_url:
            raise ValueError("keep and drop are required")
        if keep_url == drop_url:
            raise ValueError("keep and drop must differ")
        record = self.store.merge_author(keep_url, drop_url)
        if record is None:
            raise ValueError("one of the records was not found")
        return {"record": record, "dropped": drop_url, "stats": self.store.stats()}

    def _cmd_retry(self, cmd: dict[str, Any]) -> dict[str, Any]:
        """Re-fetch only the failed or contact-less profiles."""
        if self.controller.state in (State.RUNNING, State.PAUSED, State.STOPPING):
            return {"ok": False,
                    "reason": f"cannot start while {self.controller.state.value}"}
        if self._worker is not None and self._worker.is_alive():
            return {"ok": False, "reason": "previous run still stopping"}

        scope = str(cmd.get("scope") or "errors").strip().lower()
        if scope not in ("errors", "no_contact"):
            scope = "errors"
        urls = self.store.failed_urls(scope)
        if not urls:
            return {"ok": False, "reason": f"nothing to retry ({scope})"}

        status = self._ensure_llama_server()
        if status.get("status") in ("no_models", "not_installed"):
            return {"ok": False, "reason": status.get("hint") or "llama.cpp router unavailable"}

        outcome = self.controller.start()
        if not outcome.get("ok"):
            return outcome

        self._emit_idle_progress(
            "Retrying failed profiles",
            f"Queued {len(urls)} profile(s) for another attempt",
        )
        self._worker = threading.Thread(
            target=self._run_retry,
            kwargs={"urls": tuple(urls)},
            name="authorleads-retry",
            daemon=True,
        )
        self._worker.start()
        self.out.emit("state", **self.controller.snapshot())
        return {"ok": True, "queued": len(urls), "scope": scope,
                **self.controller.snapshot()}

    def _cmd_update_author(self, cmd: dict[str, Any]) -> dict[str, Any]:
        source_url = str(cmd.get("source_url") or "").strip()
        if not source_url:
            raise ValueError("source_url is required")
        updates = cmd.get("updates")
        if not isinstance(updates, dict):
            raise ValueError("updates must be an object")
        record = self.store.update_author(source_url, updates)
        if record is None:
            raise ValueError(f"author not found: {source_url}")
        return {"record": record}

    def _cmd_reset(self, cmd: dict[str, Any]) -> dict[str, Any]:
        if self.controller.state in (State.RUNNING, State.PAUSED, State.STOPPING):
            raise RuntimeError(f"cannot reset while {self.controller.state.value}")
        self.store.reset_all()
        if self.settings.cache_dir.exists():
            for f in self.settings.cache_dir.glob("*"):
                try:
                    f.unlink(missing_ok=True)
                except OSError:
                    pass
        self.controller.reset()
        self.out.emit("state", **self.controller.snapshot())
        return {"ok": True, "stats": self.store.stats()}

    def _find_llama_server(self) -> tuple[str, bool] | None:
        """Return (executable_path, uses_serve_subcommand) or None."""
        import os

        exe_dir = Path(sys.executable).parent
        for name, subcmd in (("llama-server.exe", False), ("llama.exe", True)):
            for candidate in (exe_dir / name, self.settings.data_dir / name):
                if candidate.exists():
                    return str(candidate), subcmd
        for name, subcmd in (("llama-server", False), ("llama", True)):
            found = shutil.which(name)
            if found:
                return found, subcmd
        local_app = os.environ.get("LOCALAPPDATA")
        if local_app:
            winget_pkgs = Path(local_app) / "Microsoft" / "WinGet" / "Packages"
            if winget_pkgs.exists():
                for pkg in winget_pkgs.glob("ggml.llamacpp*"):
                    cand = pkg / "llama-server.exe"
                    if cand.exists():
                        return str(cand), False
        return None

    def _is_llama_healthy(self) -> bool:
        base = (self.settings.llm_url or "http://127.0.0.1:8080").rstrip("/")
        for path in ("/health", "/v1/models"):
            try:
                with urllib.request.urlopen(f"{base}{path}", timeout=1.5) as resp:
                    if resp.status == 200:
                        return True
            except Exception:
                continue
        return False

    def _models_search_paths(self) -> list[Path]:
        """Directories checked for the two LFM2 GGUFs, in priority order."""
        candidates: list[Path] = []
        if self.settings.lfm_models_dir:
            candidates.append(Path(self.settings.lfm_models_dir))
        env = os.environ.get("AUTHORLEADS_MODELS_DIR")
        if env:
            candidates.append(Path(env))
        # Packaged app: the sidecar runs with cwd = the data directory.
        candidates.append(self.settings.data_dir / "models")
        candidates.append(Path(sys.executable).resolve().parent / "models")
        # Dev / CLI: the repository's ./models next to the package.
        candidates.append(Path(__file__).resolve().parent.parent / "models")
        return candidates

    def _models_dir(self) -> Path | None:
        """First search path that actually holds both GGUF files."""
        names = (
            f"{self.settings.lfm_model_system1}.gguf",
            f"{self.settings.lfm_model_system2}.gguf",
        )
        for candidate in self._models_search_paths():
            if all((candidate / name).is_file() for name in names):
                return candidate
        return None

    def _models_hint(self) -> str:
        names = (
            f"{self.settings.lfm_model_system1}.gguf and "
            f"{self.settings.lfm_model_system2}.gguf"
        )
        paths = " | ".join(str(p) for p in self._models_search_paths())
        return f"LFM2 models not found: put {names} in one of {paths}"

    def _router_ready(self) -> bool:
        from .dual_llm import router_ready

        return router_ready(
            self.settings.llm_url,
            self.settings.lfm_model_system1,
            self.settings.lfm_model_system2,
        )

    def _router_error_message(self) -> str:
        """Actionable reason the LFM2 router could not be used."""
        from .dual_llm import served_models

        if self._models_dir() is None:
            return self._models_hint()
        served = served_models(self.settings.llm_url)
        tail = self._read_llama_tail()
        detail = f"served models: {', '.join(served) or 'none'}"
        if tail:
            detail += f" | {tail}"
        return (
            f"llama.cpp router at {self.settings.llm_url} is not serving "
            f"{self.settings.lfm_model_system1} and "
            f"{self.settings.lfm_model_system2} ({detail})"
        )

    @staticmethod
    def _resolve_local_gguf(model: str) -> str | None:
        """Find a cached HuggingFace GGUF blob without traversing WinError 448 symlinks."""
        import os

        try:
            if "/" not in model:
                p = Path(model)
                return str(p) if p.exists() else None
            repo_dir = "models--" + model.replace("/", "--")
            base = Path(os.path.expanduser("~")) / ".cache" / "huggingface" / "hub" / repo_dir
            snaps = base / "snapshots"
            if snaps.exists():
                candidates = [
                    p for p in snaps.glob("*/*.gguf")
                    if not p.name.lower().startswith("mmproj")
                ]
                candidates.sort(key=lambda p: (
                    0 if "q8_0" in p.name.lower() else (1 if "q4" in p.name.lower() else 2),
                    p.name,
                ))
                for cand in candidates:
                    try:
                        target = os.readlink(cand)
                        resolved = (cand.parent / target).resolve() if not os.path.isabs(target) else Path(target)
                        if resolved.is_file():
                            return str(resolved)
                    except OSError:
                        continue
            # Direct blobs fallback: pick a GGUF-header blob (preferring ~300-1100MB quantized).
            blobs = base / "blobs"
            if blobs.is_dir():
                gguf_blobs: list[tuple[int, Path]] = []
                for b in blobs.iterdir():
                    if not b.is_file():
                        continue
                    sz = b.stat().st_size
                    if sz < 150 * 1024 * 1024:
                        continue  # skip tiny files / mmproj
                    with open(b, "rb") as fh:
                        if fh.read(4) == b"GGUF":
                            gguf_blobs.append((sz, b))
                if gguf_blobs:
                    gguf_blobs.sort(key=lambda x: x[0])
                    return str(gguf_blobs[0][1])
        except OSError:
            return None
        return None

    def _ensure_llama_server(self) -> dict[str, Any]:
        if self.settings.lfm_pipeline_enabled:
            if self._router_ready():
                return {"status": "running", "mode": "router", "url": self.settings.llm_url}
        elif self._is_llama_healthy():
            return {"status": "running", "mode": "single",
                    "model": self.settings.llm_model, "url": self.settings.llm_url}

        found = self._find_llama_server()
        if not found:
            return {
                "status": "not_installed",
                "mode": "router" if self.settings.lfm_pipeline_enabled else "single",
                "url": self.settings.llm_url,
                "hint": "llama-server not found. Install llama.cpp so llama-server "
                        "is on PATH (or next to the app).",
            }
        bin_path, use_serve = found

        if self._llama_proc is None or self._llama_proc.poll() is not None:
            argv = [bin_path]
            child_env: dict[str, str] | None = None
            if use_serve:
                argv.append("serve")
            if self.settings.lfm_pipeline_enabled:
                models_dir = self._models_dir()
                if models_dir is None:
                    return {"status": "no_models", "mode": "router",
                            "url": self.settings.llm_url, "hint": self._models_hint()}
                # One router process, one worker per model. `--jinja` applies
                # each GGUF's own chat template. `-c 2048` is the per-model
                # context: the System 1/2 prompts plus the trimmed page text
                # overflow a 1024-token window on URL-dense pages.
                argv.extend([
                    "--models-dir", str(models_dir),
                    "--host", "127.0.0.1",
                    "--port", "8080",
                    "-c", "2048",
                    "--jinja",
                    "--no-webui",
                ])
                # In router mode llama.cpp indexes every GGUF in the
                # HuggingFace hub cache in addition to `--models-dir`. On
                # Windows the hub cache stores snapshots as symlinks, which the
                # OS reports as "untrusted mount points" to a non-elevated
                # process, so any unrelated cached repo (e.g. a Qwen download)
                # makes the router abort while enumerating the cache — before
                # it ever serves our models. Redirect the child's hub cache to
                # an empty, app-private directory so it only ever sees the two
                # LFM2 GGUFs we point it at.
                hf_cache = self.settings.data_dir / "hf-cache"
                hf_cache.mkdir(parents=True, exist_ok=True)
                child_env = os.environ.copy()
                child_env["HF_HOME"] = str(hf_cache)
                child_env["HF_HUB_CACHE"] = str(hf_cache)
            else:
                local_gguf = self._resolve_local_gguf(self.settings.llm_model)
                if local_gguf:
                    argv.extend(["-m", local_gguf])
                else:
                    argv.extend(["-hf", self.settings.llm_model])
                argv.extend(["--port", "8080", "--ctx-size", "4096"])

            log_fh = open(self._llama_log_path, "wb")
            kwargs: dict[str, Any] = {
                "stdout": log_fh,
                "stderr": subprocess.STDOUT,
            }
            if child_env is not None:
                kwargs["env"] = child_env
            if sys.platform == "win32":
                kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000)
            self._llama_proc = subprocess.Popen(argv, **kwargs)
        return {"status": "starting",
                "mode": "router" if self.settings.lfm_pipeline_enabled else "single",
                "url": self.settings.llm_url}

    def _wait_for_router(self, timeout: float = 240.0) -> bool:
        """Block until the router serves both LFM2 models (or the budget ends)."""
        deadline = time.monotonic() + timeout
        announced = False
        while time.monotonic() < deadline:
            if not self.controller.should_continue():
                return False
            if self._router_ready():
                return True
            proc = self._llama_proc
            if proc is not None and proc.poll() is not None:
                # The router we spawned exited (bad path, port already in use by
                # a stale process, ...). Stop waiting and let the caller report
                # the reason instead of blocking for the full budget.
                log.error("llama.cpp router exited (rc=%s)", proc.returncode)
                return False
            if not announced:
                self._emit_idle_progress(
                    "Loading LFM2 models",
                    "Waiting for the llama.cpp router to serve both models",
                )
                announced = True
            time.sleep(2.0)
        return False

    def _emit_idle_progress(self, phase: str, message: str) -> None:
        """Full progress snapshot with counters at zero, for pre-run phases."""
        self.out.emit(
            "progress",
            pages=0,
            leads=0,
            errors=0,
            skipped=0,
            cached=0,
            stopped=False,
            paused=False,
            handles_done=0,
            handles_total=0,
            current_name="",
            current_url="",
            current_phase=phase,
            current_message=message,
            found_fields=[],
        )

    def _read_llama_tail(self) -> str:
        try:
            if self._llama_log_path.exists():
                lines = self._llama_log_path.read_text(encoding="utf-8", errors="replace").splitlines()
                return " | ".join(lines[-3:]) if lines else ""
        except OSError:
            pass
        return ""

    def _cmd_llm_status(self, cmd: dict[str, Any]) -> dict[str, Any]:
        if cmd.get("llm_url"):
            self.settings.llm_url = str(cmd["llm_url"])
        if cmd.get("llm_model"):
            self.settings.llm_model = str(cmd["llm_model"])
        if cmd.get("start"):
            return self._ensure_llama_server()
        if self.settings.lfm_pipeline_enabled:
            if self._router_ready():
                return {"status": "running", "mode": "router",
                        "url": self.settings.llm_url}
            if self._models_dir() is None:
                return {"status": "no_models", "mode": "router",
                        "url": self.settings.llm_url, "hint": self._models_hint()}
            if self._llama_proc is not None:
                rc = self._llama_proc.poll()
                if rc is None:
                    return {"status": "starting", "mode": "router",
                            "url": self.settings.llm_url}
                return {"status": "error", "mode": "router",
                        "url": self.settings.llm_url,
                        "hint": f"llama-server exited ({rc}): {self._read_llama_tail()}"}
            if self._find_llama_server():
                return {"status": "stopped", "mode": "router",
                        "url": self.settings.llm_url}
            return {"status": "not_installed", "mode": "router",
                    "url": self.settings.llm_url}
        if self._is_llama_healthy():
            return {"status": "running", "model": self.settings.llm_model, "url": self.settings.llm_url}
        if self._llama_proc is not None:
            rc = self._llama_proc.poll()
            if rc is None:
                return {"status": "starting", "model": self.settings.llm_model, "url": self.settings.llm_url}
            return {
                "status": "error",
                "model": self.settings.llm_model,
                "url": self.settings.llm_url,
                "hint": f"llama-server exited ({rc}): {self._read_llama_tail()}",
            }
        if self._find_llama_server():
            return {"status": "stopped", "model": self.settings.llm_model, "url": self.settings.llm_url}
        return {"status": "not_installed", "model": self.settings.llm_model, "url": self.settings.llm_url}

    def _cmd_enrich(self, cmd: dict[str, Any]) -> dict[str, Any]:
        """Re-run microsite website discovery and personal-site contact extraction."""
        if self.controller.state in (State.RUNNING, State.PAUSED, State.STOPPING):
            raise RuntimeError(f"cannot enrich while {self.controller.state.value}")
        if "browser_fallback" in cmd and cmd["browser_fallback"] is not None:
            self.settings.browser_fallback = bool(cmd["browser_fallback"])
        if "web_search_enabled" in cmd and cmd["web_search_enabled"] is not None:
            self.settings.web_search_enabled = bool(cmd["web_search_enabled"])
        if "llm_enabled" in cmd and cmd["llm_enabled"] is not None:
            self.settings.llm_enabled = bool(cmd["llm_enabled"])
        if cmd.get("llm_url"):
            self.settings.llm_url = str(cmd["llm_url"])
        if cmd.get("llm_model"):
            self.settings.llm_model = str(cmd["llm_model"])

        from . import parser
        from .fetcher import PoliteFetcher
        from .runner import (
            _allauthor_microsite_url,
            _discover_microsite_website,
            _enrich_from_personal_website,
            _enrich_from_web_search,
            _found_field_labels,
            _append_field_evidence,
        )
        from .schema import (
            has_website_from_url,
            select_contact,
            select_email_or_contact,
        )

        fetcher = PoliteFetcher(self.settings, self.controller)
        enrich_all = bool(cmd.get("all_authors"))

        def all_stored_authors() -> list[dict[str, Any]]:
            authors: list[dict[str, Any]] = []
            offset = 0
            while True:
                batch = self.store.all_authors(limit=10_000, offset=offset)
                authors.extend(batch)
                if len(batch) < 10_000:
                    return authors
                offset += len(batch)

        # Backfill stored profiles from cache first; this does not clear or
        # replace user data and never overwrites fields marked as manual.
        source_rows = (
            all_stored_authors()
            if enrich_all
            else self.store.leads(website_filter="no_website", limit=10_000)
        )
        first = source_rows[0] if source_rows else {}
        self.out.emit(
            "progress",
            pages=0,
            leads=0,
            errors=0,
            skipped=0,
            cached=0,
            stopped=False,
            paused=False,
            handles_done=0,
            handles_total=len(source_rows),
            current_name=first.get("name") or "",
            current_url=first.get("source_url") or "",
            current_phase="Refreshing cached author profiles",
            current_message=(
                "Checking stored profile cache before website enrichment"
                if enrich_all
                else "Checking cached AllAuthor profile HTML for authors without a website"
            ),
            found_fields=[],
        )
        profile_cache_misses = 0
        profile_enriched = 0
        for source_idx, rec in enumerate(source_rows, start=1):
            edited = set(self.store._parse_edited_fields(rec.get("edited_fields")))
            cached_html = fetcher.read_cache(rec["source_url"])
            if not cached_html:
                profile_cache_misses += 1
                if source_idx % 25 == 0 or source_idx == len(source_rows):
                    self.out.emit(
                        "progress",
                        pages=0,
                        leads=0,
                        errors=0,
                        skipped=0,
                        cached=0,
                        stopped=False,
                        paused=False,
                        handles_done=source_idx,
                        handles_total=len(source_rows),
                        current_name=rec.get("name") or "",
                        current_url=rec.get("source_url") or "",
                        current_phase="Refreshing cached author profiles",
                        current_message="Checking cached AllAuthor profile HTML",
                        found_fields=[],
                    )
                continue
            parsed = parser.parse_profile(cached_html, rec["source_url"])
            old_record = dict(rec)
            try:
                parsed_evidence = json.loads(parsed.get("field_evidence") or "{}")
            except (ValueError, TypeError):
                parsed_evidence = {}
            if isinstance(parsed_evidence, dict):
                for field_name, detail in parsed_evidence.items():
                    if field_name in edited or not isinstance(detail, dict):
                        continue
                    for check in detail.get("checks", []):
                        if isinstance(check, dict):
                            _append_field_evidence(rec, field_name, check)

            for field_name in ("state_region", "email", "phone"):
                if field_name in edited or str(rec.get(field_name) or "").strip():
                    continue
                value = str(parsed.get(field_name) or "").strip()
                if value:
                    rec[field_name] = value
            parsed_website = str(parsed.get("listed_website") or "").strip()
            if not str(rec.get("listed_website") or "").strip() and parsed_website:
                rec["listed_website"] = parsed_website
            if not str(rec.get("website_source") or "").strip() and parsed_website:
                rec["website_source"] = parsed.get("website_source") or ""
            if "website_url" not in edited and not str(rec.get("website_url") or "").strip():
                candidate_website = str(
                    parsed.get("website_url") or rec.get("listed_website") or ""
                ).strip()
                if has_website_from_url(candidate_website):
                    rec["website_url"] = candidate_website
            if "has_website" not in edited:
                rec["has_website"] = int(
                    has_website_from_url(rec.get("website_url") or rec.get("listed_website"))
                )
            rec["contact"] = select_contact(rec)
            rec["email_or_contact"] = select_email_or_contact(rec)
            if rec != old_record:
                self.store.save_author(rec)
                self.out.emit("record", record=self.store.get_author(rec["source_url"]) or rec)
                if any(
                    rec.get(field_name) != old_record.get(field_name)
                    for field_name in ("website_url", "state_region", "email", "phone")
                ):
                    profile_enriched += 1
            if enrich_all and (source_idx % 25 == 0 or source_idx == len(source_rows)):
                self.out.emit(
                    "progress",
                    pages=0,
                    leads=0,
                    errors=0,
                    skipped=0,
                    cached=0,
                    stopped=False,
                    paused=False,
                    handles_done=source_idx,
                    handles_total=len(source_rows),
                    current_name=rec.get("name") or "",
                    current_url=rec.get("source_url") or "",
                    current_phase="Refreshing cached author profiles",
                    current_message="Checking cached AllAuthor profile HTML",
                    found_fields=_found_field_labels(rec),
                )

        rows = (
            all_stored_authors()
            if enrich_all
            else self.store.leads(
                website_filter="all" if self.settings.web_search_enabled else "has_website",
                limit=10_000,
            )
        )
        targets = rows if enrich_all else [
            r for r in rows
            if (
                not (r.get("email") or "").strip()
                or not (r.get("phone") or "").strip()
                or _allauthor_microsite_url(r)
            )
        ]
        fetcher = PoliteFetcher(self.settings, self.controller)
        enriched = profile_enriched
        total = len(targets)
        if targets:
            first = targets[0]
            self.out.emit(
                "progress",
                pages=0,
                leads=0,
                errors=0,
                skipped=0,
                cached=0,
                stopped=False,
                paused=False,
                handles_done=0,
                handles_total=total,
                current_name=first.get("name") or "",
                current_url=first.get("source_url") or "",
                current_phase="Starting contact checks",
                current_message="Preparing to check author and personal-site contact pages",
                found_fields=[],
            )
        for idx, rec in enumerate(targets, start=1):
            before = (
                rec.get("contact") or "",
                rec.get("website_url") or "",
                rec.get("website_status") or "",
                rec.get("email") or "",
                rec.get("phone") or "",
            )
            before_evidence = rec.get("field_evidence") or "{}"
            edited = set(self.store._parse_edited_fields(rec.get("edited_fields")))

            def report_progress(phase: str, url: str, message: str) -> None:
                self.out.emit(
                    "progress",
                    pages=0,
                    leads=0,
                    errors=0,
                    skipped=0,
                    cached=0,
                    stopped=False,
                    paused=False,
                    handles_done=idx - 1,
                    handles_total=total,
                    current_name=rec.get("name") or "",
                    current_url=url,
                    current_phase=phase,
                    current_message=message,
                    found_fields=_found_field_labels(rec),
                )

            report_progress(
                "Checking author contact pages",
                str(rec.get("source_url") or ""),
                "Preparing author website checks",
            )
            if (
                _allauthor_microsite_url(rec)
                and not edited.intersection({"website_url", "has_website"})
            ):
                report_progress(
                    "Checking author microsite",
                    _allauthor_microsite_url(rec),
                    "Looking for an external website link",
                )
                _discover_microsite_website(
                    rec, fetcher, self.settings, self.controller
                )
            if enrich_all or not (rec.get("email") or "").strip() or not (rec.get("phone") or "").strip():
                _enrich_from_personal_website(
                    rec,
                    fetcher,
                    self.controller,
                    self.settings,
                    force=enrich_all,
                    report_progress=report_progress,
                )
            if self.settings.web_search_enabled and (
                enrich_all
                or not (rec.get("email") or "").strip()
                or not (rec.get("phone") or "").strip()
                or not (rec.get("website_url") or "").strip()
            ):
                _enrich_from_web_search(
                    rec,
                    fetcher,
                    self.controller,
                    self.settings,
                    report_progress=report_progress,
                )
            after = (
                rec.get("contact") or "",
                rec.get("website_url") or "",
                rec.get("website_status") or "",
                rec.get("email") or "",
                rec.get("phone") or "",
            )
            if after != before or (rec.get("field_evidence") or "{}") != before_evidence:
                self.store.save_author(rec)
                self.out.emit("record", record=rec)
                if after != before:
                    enriched += 1
            found_fields = _found_field_labels(rec)
            self.out.emit(
                "progress",
                pages=0,
                leads=0,
                errors=0,
                skipped=0,
                cached=0,
                stopped=False,
                paused=False,
                handles_done=idx,
                handles_total=total,
                current_name=rec.get("name") or "",
                current_url=rec.get("source_url") or "",
                current_phase="Checking author contact pages",
                current_message=(
                    "Found: " + ", ".join(found_fields)
                    if found_fields
                    else "No website, email, phone, or state/region found on checked pages"
                ),
                found_fields=found_fields,
            )
        result = {"checked": total, "enriched": enriched, "stats": self.store.stats()}
        if enrich_all:
            result["profile_cache_misses"] = profile_cache_misses
        return result

    def _cmd_verify_website(self, cmd: dict[str, Any]) -> dict[str, Any]:
        if self.controller.state in (State.RUNNING, State.PAUSED, State.STOPPING):
            return {"verified": False, "error": f"cannot verify while {self.controller.state.value}"}
        source_url = str(cmd.get("source_url") or "").strip()
        candidate_url = str(cmd.get("candidate_url") or "").strip()
        if not source_url:
            raise ValueError("source_url is required")
        if not candidate_url:
            raise ValueError("candidate_url is required")
        record = self.store.get_author(source_url)
        if record is None:
            raise ValueError(f"author not found: {source_url}")
        if "website_search_enabled" in cmd:
            self.settings.website_search_enabled = bool(cmd["website_search_enabled"])
        if not self.settings.website_search_enabled:
            return {
                "record": record,
                "verified": False,
                "error": "Website Search is disabled in Settings.",
            }
        if "llm_enabled" in cmd:
            self.settings.llm_enabled = bool(cmd["llm_enabled"])
        if cmd.get("llm_url"):
            self.settings.llm_url = str(cmd["llm_url"])
        if cmd.get("llm_model"):
            self.settings.llm_model = str(cmd["llm_model"])
        if not self.settings.llm_enabled:
            return {
                "record": record,
                "verified": False,
                "error": "Enable the local LLM in Settings to verify this website.",
            }

        from .fetcher import PoliteFetcher
        from .website_search import verify_candidate_website

        known_profiles = " | ".join(
            str(record.get(field) or "").strip()
            for field in ("facebook", "instagram", "x", "linkedin")
            if str(record.get(field) or "").strip()
        )
        identity_context = {
            "AllAuthor profile URL": str(record.get("source_url") or "").strip(),
            "Known book title": str(record.get("book_title") or "").strip(),
            "Country": str(record.get("country") or "").strip(),
            "State or region": str(record.get("state_region") or "").strip(),
            "Previously listed website": str(
                record.get("listed_website") or record.get("website_url") or ""
            ).strip(),
            "Known public author profiles": known_profiles,
        }
        verification = verify_candidate_website(
            str(record.get("name") or ""),
            candidate_url,
            PoliteFetcher(self.settings, self.controller),
            self.settings,
            identity_context=identity_context,
        )
        if not verification["verified"]:
            return {
                "record": record,
                "verified": False,
                "evidence": verification["evidence"],
            }
        verified_url = str(verification["url"])
        updated = self.store.save_verified_website(
            source_url, verified_url, str(verification.get("evidence") or "")
        )
        if updated is None:
            raise ValueError(f"author not found: {source_url}")
        self.out.emit("record", record=updated)
        return {
            "record": updated,
            "verified": True,
            "evidence": verification["evidence"],
        }

    def _cmd_ping(self, cmd: dict[str, Any]) -> dict[str, Any]:
        return {"pong": True, "state": self.controller.snapshot()["state"]}

    def _cmd_shutdown(self, cmd: dict[str, Any]) -> dict[str, Any]:
        self.controller.stop()
        self._stopping = True
        return {"ok": True}

    # ---------------------------------------------------------------- worker
    def _run_retry(self, urls: tuple[str, ...]) -> None:
        """Worker for `retry`: fetch a fixed list of profile URLs again."""
        try:
            from .runner import retry_urls  # local import: keeps startup fast

            retry_urls(
                self.settings,
                self.store,
                emitter=self.out,
                urls=urls,
                controller=self.controller,
            )
        except Exception as exc:  # noqa: BLE001 - report, never crash the shell
            log.exception("retry crashed")
            self.out.emit("error",
                          message=f"retry crashed: {type(exc).__name__}: {exc}",
                          source_url="")
            self.controller.mark_stopped()
            stats = self.store.stats()
            stats.update(self.controller.snapshot())
            self.out.emit("done", stats=stats)
        finally:
            self.controller.mark_stopped()
            self.out.emit("state", **self.controller.snapshot())

    def _run_scrape(
        self,
        limit: int | None,
        countries: tuple[str, ...],
        rescrape_missing: bool = False,
    ) -> None:
        try:
            if self.settings.lfm_pipeline_enabled and not self._wait_for_router():
                # Never scrape with the router down: the fetch/model layers are
                # the whole point, and silently degrading would emit the wrong
                # website values. Report and stop instead.
                message = self._router_error_message()
                log.error("%s", message)
                self.out.error(message)
                self.controller.mark_stopped()
                stats = self.store.stats()
                stats.update(self.controller.snapshot())
                self.out.emit("done", stats=stats)
                return

            from .runner import run  # local import: keeps startup fast

            run(
                self.settings,
                self.store,
                emitter=self.out,
                limit=limit,
                countries=countries,
                controller=self.controller,
                rescrape_missing=rescrape_missing,
            )
        except Exception as exc:  # noqa: BLE001 - report, never crash the shell
            log.exception("scrape crashed")
            self.out.emit("error",
                          message=f"scrape crashed: {type(exc).__name__}: {exc}",
                          source_url="")
            # run() emits `done` itself on normal exit; on a crash nobody has,
            # so emit one here or the UI would spin forever.
            self.controller.mark_stopped()
            stats = self.store.stats()
            stats.update(self.controller.snapshot())
            self.out.emit("done", stats=stats)
        finally:
            self.controller.mark_stopped()
            self.out.emit("state", **self.controller.snapshot())


def serve(settings: Settings) -> int:
    # The wire format is UTF-8; Windows defaults stdout to the ANSI codepage.
    force_utf8_stdio()
    return Sidecar(settings).serve()
