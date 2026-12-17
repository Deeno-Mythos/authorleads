"""Enumerate author profile URLs.

allauthor.com exposes a JSON directory endpoint used by its own /authors/ page:

    POST https://allauthor.com/getAuthorDirectory.php
    body: orderby, genre, type=a, country, start, length

Response:
    {"iTotalRecords":"18385", "iTotalDisplayRecords":"18385",
     "aaData":[["<div ...>..."], ...]}

Each cell's HTML contains the profile URL, so no fragile listing-page
pagination is required. The `country` filter lets us enumerate USA/UK only.
"""
from __future__ import annotations

import json
import logging
import re
import time
from typing import Any, Callable

from . import rust_scraper
from .config import Settings

log = logging.getLogger("authorleads.directory")

ENDPOINT = "https://allauthor.com/getAuthorDirectory.php"

# Bounded retry for the directory endpoint. allauthor rate-limits it, so a
# single transient failure must not abort the whole run.
RETRY_ATTEMPTS = 4
RETRY_BACKOFF = 2.0        # seconds before the first retry
RETRY_BACKOFF_MAX = 30.0   # cap for the exponential backoff


class DirectoryError(RuntimeError):
    """Raised when the allauthor directory endpoint cannot be read."""

# Map our normalized targets onto the site's own country strings.
COUNTRY_QUERY = {
    "USA": "United States",
    "UK": "United Kingdom",
}

_URL_RE = re.compile(r"https://allauthor\.com/author/([^/\"'\\]+)/?")
_HANDLE_RE = re.compile(r"/author/([^/\"'\\]+)/?")


def _post(settings: Settings, *, country: str, start: int, length: int) -> dict[str, Any]:
    body = {
        "orderby": "order by package desc, listDateTime desc, addDateTime desc",
        "genre": "",
        "type": "a",
        "country": country,
        "start": str(start),
        "length": str(length),
    }
    resp = rust_scraper.post_url(
        ENDPOINT,
        form=body,
        timeout=settings.timeout,
        headers={
            "User-Agent": settings.user_agent,
            "Accept": "application/json, text/javascript, */*; q=0.01",
            "X-Requested-With": "XMLHttpRequest",
            "Referer": "https://allauthor.com/authors/",
        },
    )
    if resp.get("error"):
        raise DirectoryError(f"directory fetch failed: {resp['error']}")
    if resp["status"] != 200:
        raise DirectoryError(f"directory returned HTTP {resp['status']}")
    try:
        return json.loads(resp.get("html") or "{}")
    except json.JSONDecodeError as exc:
        raise DirectoryError(f"directory returned non-JSON ({resp['status']})") from exc


def _post_retry(
    settings: Settings,
    *,
    country: str,
    start: int,
    length: int,
    should_continue: Callable[[], bool] | None = None,
) -> dict[str, Any]:
    """`_post` with bounded exponential backoff.

    Retries transient failures so a rate-limit blip cannot abort the run. The
    wait is sliced and polls `should_continue` so Stop/Pause stays responsive.
    Raises `DirectoryError` only after every attempt has failed.
    """
    last: DirectoryError | None = None
    for attempt in range(1, RETRY_ATTEMPTS + 1):
        try:
            return _post(settings, country=country, start=start, length=length)
        except DirectoryError as exc:
            last = exc
            if attempt >= RETRY_ATTEMPTS:
                break
            log.warning(
                "directory fetch attempt %d/%d failed: %s",
                attempt, RETRY_ATTEMPTS, exc,
            )
            delay = min(RETRY_BACKOFF * (2 ** (attempt - 1)), RETRY_BACKOFF_MAX)
            deadline = time.monotonic() + delay
            while time.monotonic() < deadline:
                if should_continue is not None and not should_continue():
                    raise DirectoryError("stopped during directory retry") from exc
                time.sleep(min(0.25, max(0.0, deadline - time.monotonic())))
    assert last is not None
    raise last


def handles_from_payload(payload: dict[str, Any]) -> list[str]:
    out: list[str] = []
    for row in payload.get("aaData") or []:
        cells = row if isinstance(row, list) else [row]
        for cell in cells:
            if not isinstance(cell, str):
                continue
            m = _URL_RE.search(cell)
            if m:
                out.append(m.group(1))
    return out


def total_for(settings: Settings, country: str) -> int:
    payload = _post(settings, country=country, start=0, length=1)
    try:
        return int(payload.get("iTotalRecords") or 0)
    except (TypeError, ValueError):
        return 0


def iter_handles(
    settings: Settings,
    countries: tuple[str, ...] = ("USA", "UK"),
    limit: int | None = None,
    page_size: int = 100,
    throttle: Callable[[], bool] | None = None,
    should_continue: Callable[[], bool] | None = None,
):
    """Yield author handles, deduped, respecting `limit`.

    `limit` caps the total number of handles yielded across all countries.
    `throttle` is called before every network request; returning False aborts
    the enumeration (used to honour robots.txt delay and to stop promptly).
    `should_continue` is polled while backing off between directory retries so
    a Stop lands promptly; returning False also ends the enumeration.
    """
    seen: set[str] = set()
    yielded = 0

    for code in countries:
        site_country = COUNTRY_QUERY.get(code, code)
        start = 0
        while True:
            if throttle is not None and not throttle():
                return

            batch = page_size
            if limit is not None:
                remaining = limit - yielded
                if remaining <= 0:
                    return
                batch = min(batch, remaining)

            payload = _post_retry(
                settings,
                country=site_country,
                start=start,
                length=batch,
                should_continue=should_continue,
            )
            if throttle is not None and not throttle():
                return
            handles = handles_from_payload(payload)
            if not handles:
                break

            for h in handles:
                if h in seen:
                    continue
                seen.add(h)
                yield h, code
                yielded += 1
                if limit is not None and yielded >= limit:
                    return

            start += len(handles)
            total = 0
            try:
                total = int(payload.get("iTotalRecords") or 0)
            except (TypeError, ValueError):
                pass
            if start >= total:
                break
