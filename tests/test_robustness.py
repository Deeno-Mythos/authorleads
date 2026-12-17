"""Regression tests for the stall report, the contact-quality cleanup and the
web-search fast path.

Covers four changes:
  * directory enumeration retries transient failures instead of aborting the run
  * an already-stored author is skipped *visibly* (phase/message) on resume, so
    the results table does not read as "stuck on one author"
  * filler phones and placeholder/role/platform emails are rejected
  * search-engine queries stay on the fast static path (no headless-Chrome
    escalation, one retry, capped timeout) so a rate-limited engine cannot stall
    the run

Run:  python -m tests.test_robustness
"""
from __future__ import annotations

import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads import directory, web_search  # noqa: E402
from authorleads.config import Settings  # noqa: E402
from authorleads.db import Store  # noqa: E402
from authorleads.fetcher import FetchResult  # noqa: E402
from authorleads.phonemail import (  # noqa: E402
    extract_contacts_from_html,
    is_filler_phone,
    is_rejectable_email,
    normalize_phone,
    validate_email_syntax,
)
from authorleads.runner import RunState, process_one, profile_url  # noqa: E402


def check(label: str, actual, expected) -> None:
    ok = actual == expected
    print(f"[{'ok ' if ok else 'FAIL'}] {label}: {actual!r}" + ("" if ok else f" != {expected!r}"))
    assert ok, label


class CapturingEmitter:
    def __init__(self) -> None:
        self.events: list[tuple[str, dict]] = []

    def emit(self, event: str, **payload) -> None:
        self.events.append((event, payload))

    def progress(self, **payload) -> None:
        self.emit("progress", **payload)

    def record(self, record) -> None:
        self.emit("record", record=record)

    def error(self, message, source_url="", **extra) -> None:
        self.emit("error", message=message, source_url=source_url, **extra)

    def done(self, stats) -> None:
        self.emit("done", stats=stats)


def test_contact_quality() -> None:
    # --- filler phones --------------------------------------------------
    check("filler: allauthor template", is_filler_phone("+445551234567"), True)
    check("filler: 555-123-4567", is_filler_phone("5551234567"), True)
    check("filler: repeated digit", is_filler_phone("+11111111111"), True)
    check("filler: sequential run", is_filler_phone("1234567890"), True)
    check("real number is not filler", is_filler_phone("+12125550199"), False)
    check("normalize_phone drops filler", normalize_phone("+445551234567"), ("", ""))

    # --- placeholder / role / platform emails ---------------------------
    check("placeholder domain rejected", is_rejectable_email("john.doe@example.com"), True)
    check("real-looking name at placeholder domain rejected",
          is_rejectable_email("shawn.e.crapo@example.com"), True)
    check("role mailbox rejected", is_rejectable_email("admin@shadowinkpress.com.au"), True)
    check("noreply rejected", is_rejectable_email("noreply@site.com"), True)
    check("platform mailbox rejected", is_rejectable_email("support@webuzo.com"), True)
    check("template placeholder rejected", is_rejectable_email("example@mysite.com"), True)
    check("normal author email kept", is_rejectable_email("writer@janedoe.net"), False)
    check("hello@ kept", is_rejectable_email("hello@author-site.com"), False)
    check("contact@ kept", is_rejectable_email("contact@commonpath.com"), False)

    check("validate drops placeholder", validate_email_syntax("john.doe@example.com"), "")
    check("validate keeps real email", validate_email_syntax("writer@janedoe.net"), "writer@janedoe.net")

    # --- html extraction: filler tel is dropped, not noted --------------
    res = extract_contacts_from_html(
        '<html><body><a href="tel:+445551234567">Call</a></body></html>', ""
    )
    check("filler tel dropped from html", res.phone, "")
    check("filler tel adds no note", res.notes, "")

    res = extract_contacts_from_html("", "Author template phone: +44 555 123 4567")
    check("filler page-text number dropped", res.phone, "")


def test_directory_retry() -> None:
    settings = Settings(delay=0, browser_fallback=False)
    orig_post = directory._post
    orig_backoff = directory.RETRY_BACKOFF
    orig_max = directory.RETRY_BACKOFF_MAX
    directory.RETRY_BACKOFF = 0.0
    directory.RETRY_BACKOFF_MAX = 0.0
    try:
        # 1. a transient failure is retried and then succeeds
        calls = {"n": 0}

        def flaky(settings, *, country, start, length):
            calls["n"] += 1
            if calls["n"] < 3:
                raise directory.DirectoryError("boom")
            return {"aaData": [], "iTotalRecords": "0"}

        directory._post = flaky
        payload = directory._post_retry(settings, country="USA", start=0, length=1)
        check("retry then success: attempts used", calls["n"], 3)
        check("retry then success: payload returned", payload["iTotalRecords"], "0")

        # 2. a persistent failure surfaces as DirectoryError after all attempts
        attempts = {"n": 0}

        def always_fail(settings, *, country, start, length):
            attempts["n"] += 1
            raise directory.DirectoryError("down")

        directory._post = always_fail
        raised = False
        try:
            directory._post_retry(settings, country="USA", start=0, length=1)
        except directory.DirectoryError:
            raised = True
        check("exhausted retries raise DirectoryError", raised, True)
        check("exhausted retries tried every attempt", attempts["n"], directory.RETRY_ATTEMPTS)

        # 3. a Stop during the backoff wait aborts promptly (no full sleep)
        directory.RETRY_BACKOFF = 30.0
        directory.RETRY_BACKOFF_MAX = 30.0
        stopped_promptly = False
        try:
            directory._post_retry(
                settings, country="USA", start=0, length=1,
                should_continue=lambda: False,
            )
        except directory.DirectoryError as exc:
            stopped_promptly = "stopped" in str(exc)
        check("stop during backoff aborts promptly", stopped_promptly, True)
        directory.RETRY_BACKOFF = 0.0
        directory.RETRY_BACKOFF_MAX = 0.0

        # 4. iter_handles survives a transient first failure end-to-end
        pages = {"n": 0}

        def one_then_ok(settings, *, country, start, length):
            pages["n"] += 1
            if pages["n"] == 1:
                raise directory.DirectoryError("blip")
            return {
                "aaData": [
                    ['<a href="https://allauthor.com/author/a1/">x</a>'],
                    ['<a href="https://allauthor.com/author/a2/">x</a>'],
                ],
                "iTotalRecords": "2",
            }

        directory._post = one_then_ok
        handles = [h for h, _ in directory.iter_handles(settings, countries=("USA",))]
        check("iter_handles survives transient failure", handles, ["a1", "a2"])
    finally:
        directory._post = orig_post
        directory.RETRY_BACKOFF = orig_backoff
        directory.RETRY_BACKOFF_MAX = orig_max


def test_resume_skip_is_visible() -> None:
    with tempfile.TemporaryDirectory() as td:
        settings = Settings(data_dir=Path(td), delay=0, browser_fallback=False)
        settings.ensure_dirs()
        with Store(settings.db_path) as store:
            handle = "alreadyseen"
            url = profile_url(handle)
            store.save_author({
                "source_url": url,
                "handle": handle,
                "name": "Already Seen",
                "country_raw": "United States",
                "country": "USA",
                "phone": "",
                "email": "",
                "facebook": "",
                "instagram": "",
                "x": "",
                "linkedin": "",
                "listed_website": "",
                "website_source": "",
                "website_url": "",
                "book_title": "A Book",
                "email_or_contact": "",
                "needs_book_lookup": 0,
                "review_status": "pending",
                "notes": "",
                "scraped_at": "2026-12-09T00:00:00+00:00",
                "http_status": 200,
                "is_lead": 1,
                "skip_reason": "",
            })
            check("author stored before resume", store.has_author(url), True)

            state = RunState()
            emitter = CapturingEmitter()

            class BoomFetcher:
                def fetch(self, *args, **kwargs):
                    raise AssertionError("fetcher must not run for a stored author")

            result = process_one(
                handle, store, BoomFetcher(), settings, state, emitter  # type: ignore[arg-type]
            )
            check("resume skip returns None", result, None)
            check("resume skip bumps skipped", state.skipped, 1)
            check("resume skip bumps handles_done", state.handles_done, 1)
            check(
                "resume skip names the phase",
                state.current_phase,
                "Already stored — skipping (resume)",
            )
            check("resume skip message names the handle", handle in state.current_message, True)
            check(
                "resume skip emits no record event",
                [e for e, _ in emitter.events if e == "record"],
                [],
            )


def test_web_search_fast_path() -> None:
    """Engine queries must not escalate to headless Chrome or retry three times.

    A rate-limited engine returns a bot-challenge page (HTTP 200, no result
    links). With the default transport that escalated to a full Chrome render
    for every engine, which is what made "Searching the web" appear hung.
    """
    settings = Settings(delay=0, browser_fallback=True)

    calls: list[dict] = []

    class ChallengedFetcher:
        def fetch(self, url, **kwargs):
            calls.append({"url": url, **kwargs})
            return FetchResult(
                url=url, html="<html>bot challenge</html>", status=200,
                from_cache=False, attempts=1,
            )

    html, used_url = web_search._fetch_results(
        '"Jane Writer" author email contact', ChallengedFetcher(), settings
    )
    check("challenge page yields no results", (html, used_url), ("", ""))
    check("every engine was tried", len(calls), len(web_search._ENGINES))
    check(
        "engines never escalate to the browser",
        all(c.get("browser") == "never" for c in calls),
        True,
    )
    check(
        "engine browser_fallback stays off",
        all(c.get("browser_fallback") is False for c in calls),
        True,
    )
    check(
        "engine retries bounded",
        all(c.get("retries") == web_search._SEARCH_RETRIES for c in calls),
        True,
    )
    check(
        "engine timeout capped",
        all(c.get("timeout", 999) <= web_search._SEARCH_TIMEOUT for c in calls),
        True,
    )

    class ResultsFetcher:
        def fetch(self, url, **kwargs):
            return FetchResult(
                url=url, html='<a class="result__a" href="https://x">y</a>',
                status=200, from_cache=False, attempts=1,
            )

    html, used_url = web_search._fetch_results(
        '"Jane Writer" author email contact', ResultsFetcher(), settings
    )
    check("first engine's results accepted", bool(html), True)
    check("used the first engine", used_url.startswith(web_search._ENGINES[0]), True)


def main() -> int:
    test_contact_quality()
    test_directory_retry()
    test_resume_skip_is_visible()
    test_web_search_fast_path()
    print("\nALL ROBUSTNESS TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
