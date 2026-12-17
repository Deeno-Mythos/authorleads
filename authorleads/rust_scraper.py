"""Thin Python wrapper around the Rust `rust-scraper` fetch binary.

This is the *only* place the agent touches the network for page HTML. The
fetch + HTML→Markdown work happens in Rust (RUSTScrapling), so the Python
side no longer imports `scrapling.fetchers` at all.

Public entry point::

    result = fetch_url("https://allauthor.com/author/garyroe/")

`result` is a plain dict with the keys:

    url, final_url, status, content_type, markdown, title, description,
    links, html, used_browser, attempts, latency_ms, error

`markdown` is the clean, LLM-ready text; `title`/`description`/`links` are
extracted in Rust so the Python call sites never need an HTML parser; `html`
is the raw document (only requested when `want_html=True`).

`post_url()` covers JSON/form endpoints (the AllAuthor directory POST).
"""
from __future__ import annotations

import json
import logging
import os
import subprocess
import sys
from pathlib import Path
from typing import Any
from urllib.parse import urlencode

log = logging.getLogger("authorleads.rust_scraper")

# Dev-time locations, in preference order (release first).
_DEV_RELATIVE = (
    Path("rust-scraper") / "target" / "release" / "rust-scraper.exe",
    Path("rust-scraper") / "target" / "debug" / "rust-scraper.exe",
    Path("rust-scraper") / "target" / "release" / "rust-scraper",
    Path("rust-scraper") / "target" / "debug" / "rust-scraper",
)

DEFAULT_CHROME = r"C:\Program Files\Google\Chrome\Application\chrome.exe"


class RustScraperError(RuntimeError):
    """Raised when the Rust fetch binary is missing or fails hard."""


def _project_root() -> Path:
    return Path(__file__).resolve().parent.parent


def resolve_binary(explicit: str | os.PathLike[str] | None = None) -> Path:
    """Locate the `rust-scraper` executable.

    Resolution order: explicit path → ``RUST_SCRAPER_BIN`` env var → a
    ``rust-scraper`` file next to this package (packaged builds) → the
    dev-time Cargo ``target`` directory.
    """
    candidates: list[Path] = []
    if explicit:
        candidates.append(Path(explicit))
    env = os.environ.get("RUST_SCRAPER_BIN")
    if env:
        candidates.append(Path(env))
    # Packaged layout: shipped beside the sidecar / app root.
    root = _project_root()
    candidates.append(root / "rust-scraper.exe")
    # Next to the running executable (a onefile sidecar in src-tauri/bin).
    candidates.append(Path(sys.executable).resolve().parent / "rust-scraper.exe")
    candidates.extend(root / rel for rel in _DEV_RELATIVE)

    for candidate in candidates:
        if candidate.is_file():
            return candidate
    raise RustScraperError(
        "rust-scraper binary not found. Build it with "
        "`cargo build --release` inside ./rust-scraper, or set RUST_SCRAPER_BIN."
    )


def fetch_url(
    url: str,
    *,
    timeout: float = 30.0,
    retries: int = 2,
    user_agent: str | None = None,
    browser: str = "auto",
    chrome: str | None = None,
    selector: str | None = None,
    main_content_only: bool = False,
    want_html: bool = True,
    method: str = "get",
    data: str | None = None,
    headers: dict[str, str] | None = None,
    binary: str | os.PathLike[str] | None = None,
) -> dict[str, Any]:
    """Fetch `url` through the Rust binary and return a result dict.

    ``browser`` is one of ``auto`` (escalate to headless Chrome when the page
    looks JS-heavy or the server blocks the request), ``always`` or ``never``.
    ``method`` is ``get`` or ``post``; ``data`` is the raw request body and
    ``headers`` adds/replaces request headers. Raises
    :class:`RustScraperError` only when the binary cannot be run; a fetch
    failure is reported in the ``error`` field of the result instead.
    """
    exe = resolve_binary(binary)
    cmd = [
        str(exe),
        "fetch",
        url,
        "--json",
        "--timeout",
        str(int(timeout)),
        "--retries",
        str(int(retries)),
        "--browser",
        browser,
    ]
    if method.lower() == "post":
        cmd += ["--method", "post"]
        if data is not None:
            cmd += ["--data", data]
    for name, value in (headers or {}).items():
        cmd += ["--header", f"{name}: {value}"]
    if user_agent:
        cmd += ["--user-agent", user_agent]
    if chrome:
        cmd += ["--chrome", chrome]
    if selector:
        cmd += ["--selector", selector]
    if main_content_only:
        cmd += ["--main-content-only"]
    if want_html:
        cmd += ["--html"]

    creationflags = 0
    if os.name == "nt":
        # Keep a transient console window from flashing on each call.
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)

    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout + 30.0,
            creationflags=creationflags,
        )
    except subprocess.TimeoutExpired as exc:
        raise RustScraperError(f"rust-scraper timed out for {url}") from exc
    except OSError as exc:
        raise RustScraperError(f"could not run {exe}: {exc}") from exc

    stdout = (proc.stdout or "").strip()
    if not stdout:
        raise RustScraperError(
            f"rust-scraper produced no output for {url} "
            f"(exit {proc.returncode}): {(proc.stderr or '').strip()[:300]}"
        )

    try:
        data = json.loads(stdout)
    except ValueError as exc:
        raise RustScraperError(
            f"rust-scraper returned invalid JSON for {url}: {stdout[:200]}"
        ) from exc

    # Normalise so callers can rely on every key being present.
    return {
        "url": data.get("url", url),
        "final_url": data.get("final_url", url),
        "status": int(data.get("status") or 0),
        "content_type": data.get("content_type", ""),
        "markdown": data.get("markdown", "") or "",
        "title": data.get("title", "") or "",
        "description": data.get("description", "") or "",
        "links": data.get("links") or [],
        "html": data.get("html", "") or "",
        "used_browser": bool(data.get("used_browser")),
        "attempts": int(data.get("attempts") or 0),
        "latency_ms": int(data.get("latency_ms") or 0),
        "error": data.get("error"),
    }


def post_url(
    url: str,
    *,
    form: dict[str, Any] | None = None,
    data: str | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 30.0,
    retries: int = 0,
    user_agent: str | None = None,
    want_html: bool = True,
    binary: str | os.PathLike[str] | None = None,
) -> dict[str, Any]:
    """POST through the Rust binary (the browser fallback is GET-only).

    ``form`` is urlencoded into the request body; ``data`` is used verbatim
    when ``form`` is ``None``. Returns the same dict as :func:`fetch_url`;
    the raw response body is in the ``html`` field.
    """
    body = data if form is None else urlencode(form)
    request_headers = dict(headers or {})
    if form is not None and not any(
        name.casefold() == "content-type" for name in request_headers
    ):
        request_headers["Content-Type"] = "application/x-www-form-urlencoded"
    return fetch_url(
        url,
        method="post",
        data=body,
        headers=request_headers,
        timeout=timeout,
        retries=retries,
        user_agent=user_agent,
        browser="never",
        want_html=want_html,
        binary=binary,
    )


def extract_dom(
    html: str,
    *,
    base_url: str | None = None,
    binary: str | os.PathLike[str] | None = None,
) -> dict[str, Any]:
    """Parse `html` into DOM primitives via the Rust binary (no network).

    Returns a dict with ``title, description, name, country, book_title,
    page_text, main_text, li_texts, address_texts, anchors, social_icon_anchors,
    info_anchors, contact_anchors``. Each anchor is
    ``{"href", "text", "title", "html"}``. This replaces the Python
    ``scrapling.parser.Selector`` DOM API.
    """
    exe = resolve_binary(binary)
    cmd = [str(exe), "extract"]
    if base_url:
        cmd += ["--base-url", base_url]

    creationflags = 0
    if os.name == "nt":
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)

    try:
        proc = subprocess.run(
            cmd,
            input=html,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=60.0,
            creationflags=creationflags,
        )
    except subprocess.TimeoutExpired as exc:
        raise RustScraperError("rust-scraper extract timed out") from exc
    except OSError as exc:
        raise RustScraperError(f"could not run {exe}: {exc}") from exc

    stdout = (proc.stdout or "").strip()
    if not stdout:
        raise RustScraperError(
            "rust-scraper extract produced no output "
            f"(exit {proc.returncode}): {(proc.stderr or '').strip()[:300]}"
        )
    try:
        data = json.loads(stdout)
    except ValueError as exc:
        raise RustScraperError(
            f"rust-scraper extract returned invalid JSON: {stdout[:200]}"
        ) from exc

    return {
        "title": data.get("title", "") or "",
        "description": data.get("description", "") or "",
        "name": data.get("name", "") or "",
        "country": data.get("country", "") or "",
        "book_title": data.get("book_title", "") or "",
        "page_text": data.get("page_text", "") or "",
        "main_text": data.get("main_text", "") or "",
        "li_texts": data.get("li_texts") or [],
        "address_texts": data.get("address_texts") or [],
        "anchors": data.get("anchors") or [],
        "social_icon_anchors": data.get("social_icon_anchors") or [],
        "info_anchors": data.get("info_anchors") or [],
        "contact_anchors": data.get("contact_anchors") or [],
    }
