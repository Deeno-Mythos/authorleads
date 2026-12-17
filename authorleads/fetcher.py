"""Polite HTTP fetching: robots-delay, retries, backoff and an HTML cache.

The network + HTML→Markdown work is delegated to the Rust `rust-scraper`
binary (RUSTScrapling). Python no longer imports `scrapling.fetchers`; the
public ``PoliteFetcher.fetch`` signature and ``FetchResult`` shape are kept
so every existing call site keeps working unchanged.

Guarantees:
* A profile URL is fetched from the network **at most once**. The raw HTML
  *and* its clean Markdown are written to disk and reused on every later run.
* `delay` defaults to robots.txt's Crawl-Delay of 500 seconds.
* Retries use exponential backoff inside the Rust transport.
* Never logs in; never contacts Facebook/Instagram/X/LinkedIn.
"""
from __future__ import annotations

import hashlib
import json
import logging
import random
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

from .config import Settings
from .control import AlwaysRun, Controller
from .rust_scraper import RustScraperError, fetch_url

log = logging.getLogger("authorleads.fetcher")

# Statuses that mean "blocked" -> the Rust layer escalates to headless Chrome.
BLOCK_STATUSES = {403, 451, 999}

# Chrome renders DNS/connection failures as a local error page served with
# HTTP 200 ("This site can't be reached" / DNS_PROBE_FINISHED_NXDOMAIN). Such a
# page must never count as a successful fetch -- neither when it arrives from
# the network nor when it is read back from a cache entry written before this
# check existed.
_ERROR_PAGE_MARKERS = (
    "dns_probe_finished_nxdomain",
    "err_name_not_resolved",
    "err_connection_refused",
    "err_connection_timed_out",
    "err_connection_reset",
    "err_connection_closed",
    "err_connection_aborted",
    "err_address_unreachable",
    "err_internet_disconnected",
    "err_ssl_protocol_error",
)


def looks_like_error_page(html: str) -> bool:
    """True when `html` is (or embeds) a browser network-error page."""
    if not html:
        return False
    lower = html.lower()
    if any(marker in lower for marker in _ERROR_PAGE_MARKERS):
        return True
    if 'class="neterror"' in lower or 'id="main-frame-error"' in lower:
        return True
    return "this site can" in lower and "be reached" in lower


@dataclass
class FetchResult:
    url: str
    html: str
    status: int
    from_cache: bool
    attempts: int
    error: str | None = None
    # --- additions from the Rust fetch layer (backwards compatible) ---------
    # Clean, LLM-ready Markdown for the LFM2 models (empty only for legacy
    # cache entries written before Markdown was cached).
    markdown: str = ""
    # True when the page had to be rendered in headless Chrome over CDP.
    used_browser: bool = False
    final_url: str = ""
    latency_ms: int = 0


class PoliteFetcher:
    def __init__(self, settings: Settings, controller: Controller | None = None):
        self.s = settings
        self.s.ensure_dirs()
        self.controller: Controller = controller or AlwaysRun()
        self._last_request_at: float | None = None

    # ------------------------------------------------------------------ cache
    def _digest(self, url: str) -> str:
        return hashlib.sha1(url.encode("utf-8")).hexdigest()

    def _cache_path(self, url: str) -> Path:
        return self.s.cache_dir / f"{self._digest(url)}.html"

    def _markdown_path(self, url: str) -> Path:
        return self.s.cache_dir / f"{self._digest(url)}.md"

    def _meta_path(self, url: str) -> Path:
        return self.s.cache_dir / f"{self._digest(url)}.meta.json"

    def read_cache(self, url: str) -> str | None:
        p = self._cache_path(url)
        if p.exists():
            try:
                return p.read_text(encoding="utf-8")
            except OSError:
                return None
        return None

    def read_markdown_cache(self, url: str) -> str:
        p = self._markdown_path(url)
        if p.exists():
            try:
                return p.read_text(encoding="utf-8")
            except OSError:
                return ""
        return ""

    def write_cache(self, url: str, html: str, status: int, markdown: str = "") -> None:
        try:
            self._cache_path(url).write_text(html, encoding="utf-8")
            if markdown:
                self._markdown_path(url).write_text(markdown, encoding="utf-8")
            self._meta_path(url).write_text(
                json.dumps(
                    {"url": url, "status": status, "bytes": len(html),
                     "markdown_bytes": len(markdown)}
                ),
                encoding="utf-8",
            )
        except OSError as exc:  # cache is best-effort; never fail the run
            log.warning("cache write failed for %s: %s", url, exc)

    # ------------------------------------------------------------------ delay
    def throttle(self, on_wait: Callable[[float], None] | None = None) -> bool:
        """Honour robots.txt Crawl-Delay between *network* requests.

        Returns False when a stop was requested during the wait, in which case
        no request should be made.
        """
        if self.s.delay <= 0:
            return self.controller.should_continue()

        delay = self.s.delay
        if self.s.jitter > 0:
            delay *= 1.0 + random.uniform(-self.s.jitter, self.s.jitter)
            delay = max(0.0, delay)

        if self._last_request_at is not None:
            elapsed = time.monotonic() - self._last_request_at
            remaining = delay - elapsed
            if remaining > 0:
                log.info("waiting %.1fs (robots Crawl-Delay)", remaining)
                if on_wait:
                    on_wait(remaining)
                if not self.controller.wait(remaining):
                    return False
        self._last_request_at = time.monotonic()
        return True

    # ---------------------------------------------------------------- fetching
    def fetch(
        self,
        url: str,
        use_cache: bool = True,
        browser_fallback: bool = False,
        follow_redirects: bool = True,
        on_progress: Callable[[str], None] | None = None,
        user_agent: str | None = None,
        browser: str | None = None,
        timeout: float | None = None,
        retries: int | None = None,
    ) -> FetchResult:
        """Return HTML (and clean Markdown) for `url`, from cache when possible.

        `browser_fallback=True` forces the headless-Chrome CDP path; otherwise
        the Rust layer escalates to Chrome automatically only when the page is
        JS-heavy or the server blocks the plain request. `user_agent` overrides
        the configured agent for this one request (public search engines reject
        the default research-crawler agent).

        `browser` ("auto" | "always" | "never") overrides the configured browser
        mode for this one request, and `timeout`/`retries` override the fetch
        transport. Search-engine queries use these to stay on the fast static
        path: escalating a rate-limited engine to Chrome only multiplies the
        wait without ever producing results.
        """
        if use_cache:
            cached = self.read_cache(url)
            # A cached browser error page is not usable content: fall through
            # and re-fetch so the site's real reachability is re-evaluated.
            if cached is not None and not looks_like_error_page(cached):
                return FetchResult(
                    url=url,
                    html=cached,
                    markdown=self.read_markdown_cache(url),
                    status=200,
                    from_cache=True,
                    attempts=0,
                )

        if not self.throttle(
            (lambda remaining: on_progress(
                f"Waiting {remaining:.0f}s for the configured/site crawl delay"
            ))
            if on_progress
            else None
        ):
            return FetchResult(
                url=url, html="", status=0, from_cache=False,
                attempts=0, error="stopped",
            )

        if on_progress:
            on_progress("Requesting page (RUSTScrapling fetch layer)")

        browser_mode = browser or (
            "always" if browser_fallback else self.s.rust_scraper_browser
        )
        try:
            result = fetch_url(
                url,
                timeout=self.s.timeout if timeout is None else timeout,
                retries=self.s.retries if retries is None else retries,
                user_agent=user_agent or self.s.user_agent,
                browser=browser_mode,
                binary=self.s.rust_scraper_bin,
            )
        except RustScraperError as exc:
            return FetchResult(
                url=url, html="", status=0, from_cache=False,
                attempts=1, error=str(exc),
            )

        status = result["status"]
        html = result["html"] or ""
        markdown = result["markdown"] or ""
        final_url = result["final_url"] or url

        if status == 200 and html.strip() and not looks_like_error_page(html):
            self.write_cache(url, html, status, markdown)
            return FetchResult(
                url=url,
                html=html,
                markdown=markdown,
                status=status,
                from_cache=False,
                attempts=result["attempts"] or 1,
                used_browser=result["used_browser"],
                final_url=final_url,
                latency_ms=result["latency_ms"],
            )

        error = result.get("error")
        if not error:
            if status in BLOCK_STATUSES:
                error = f"blocked (HTTP {status})"
            elif status:
                error = f"HTTP {status}"
            else:
                error = "unknown error"
        return FetchResult(
            url=url,
            html=html,
            markdown=markdown,
            status=status,
            from_cache=False,
            attempts=result["attempts"] or 1,
            used_browser=result["used_browser"],
            final_url=final_url,
            latency_ms=result["latency_ms"],
            error=error,
        )

    def _fetch_stealthy(self, url: str) -> tuple[int, str, str | None]:
        """Force a headless-Chrome (CDP) fetch; returns ``(status, html, error)``.

        The explicit browser-fallback entry point the runner uses when static
        HTML looks like a JS shell. Chrome is driven by the Rust fetch layer
        (RUSTScrapling has no browser of its own).
        """
        try:
            result = fetch_url(
                url,
                timeout=self.s.timeout,
                retries=self.s.retries,
                user_agent=self.s.user_agent,
                browser="always",
                binary=self.s.rust_scraper_bin,
            )
        except RustScraperError as exc:
            return 0, "", str(exc)
        status = result["status"]
        html = result["html"] or ""
        if status == 200 and html and looks_like_error_page(html):
            # Chrome rendered its own network-error page -> not reachable.
            return 0, "", "chrome network error page"
        return status, html, result.get("error")
