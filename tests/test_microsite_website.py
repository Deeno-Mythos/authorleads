"""Regression test for finding external websites linked from author microsites."""
from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads.config import Settings  # noqa: E402
from authorleads.control import AlwaysRun  # noqa: E402
from authorleads.fetcher import FetchResult  # noqa: E402
from authorleads.runner import (  # noqa: E402
    RunState,
    _enrich_from_personal_website,
    process_one,
)
from authorleads.events import NullEmitter  # noqa: E402
from authorleads import runner as runner_module  # noqa: E402
from authorleads import parser as parser_module  # noqa: E402


PROFILE_HTML = """
<html><body>
<h1 class="product_title">Test Author</h1>
<ul><li>Country: <span itemprop="nationality">United States</span></li></ul>
<a href="https://testauthor.allauthor.com">Author page</a>
<div>BIOGRAPHY</div><p class="author-desc">Writes fiction.</p>
<div class="page-menu">Books</div>
</body></html>
"""

MICROSITE_HTML = """
<html><body>
<div class="info">
  <h3>Ways to reach Test Author</h3>
  <span><i class="fa fa-globe"></i>
    <a href="https://testauthor.com/">https://testauthor.com/</a>
  </span>
</div>
</body></html>
"""


class FakeFetcher:
    def __init__(self) -> None:
        self.controller = AlwaysRun()

    def fetch(self, url: str, **_kwargs) -> FetchResult:
        return FetchResult(
            url=url, html=PROFILE_HTML, status=200, from_cache=False, attempts=1
        )

    def read_cache(self, url: str) -> str | None:
        if url == "https://testauthor.allauthor.com/robots.txt":
            return MICROSITE_HTML
        return None


class FakeStore:
    def __init__(self) -> None:
        self.saved: dict | None = None

    def has_author(self, _url: str) -> bool:
        return False

    def get_author(self, _url: str) -> None:
        return None

    def save_author(self, record: dict) -> bool:
        self.saved = dict(record)
        return True

    def log_fetch(self, *_args) -> None:
        pass


def main() -> int:
    store = FakeStore()
    fetcher = FakeFetcher()
    record = process_one(
        "testauthor",
        store,  # type: ignore[arg-type]
        fetcher,  # type: ignore[arg-type]
        Settings(delay=0),
        RunState(),
        NullEmitter(),
    )
    assert record is not None
    assert store.saved is not None
    assert record["website_url"] == "https://testauthor.com/"
    assert record["listed_website"] == "https://testauthor.allauthor.com"
    assert record["website_source"] == "allauthor_microsite_contact"
    assert store.saved["website_url"] == "https://testauthor.com/"
    evidence = json.loads(store.saved["field_evidence"])
    assert evidence["website_url"]["status"] == "found"
    assert evidence["website_url"]["checks"][-1]["source_url"] == "https://testauthor.allauthor.com"
    assert evidence["website_url"]["checks"][-1]["method"] == "microsite_contact_link"

    class ContactFetcher:
        controller = AlwaysRun()

        def fetch(self, url: str, **_kwargs) -> FetchResult:
            if url == "https://testauthor.com/contact":
                html = """
                <html><body>
                <a href="mailto:hello@testauthor.com">Email</a>
                <a href="tel:+14155550123">Call</a>
                </body></html>
                """
            else:
                html = """
                <html><body>
                <script type="application/ld+json">
                {"@type":"Person","address":{"@type":"PostalAddress","addressRegion":"NY"}}
                </script>
                <a href="/contact">Contact</a></body></html>
                """
            return FetchResult(url=url, html=html, status=200, from_cache=False, attempts=1)

    enriched = {
        "website_url": "https://testauthor.com",
        "email": "",
        "phone": "",
        "country": "USA",
        "field_evidence": "{}",
    }
    progress_updates: list[tuple[str, str, str]] = []
    _enrich_from_personal_website(
        enriched,
        ContactFetcher(),  # type: ignore[arg-type]
        AlwaysRun(),
        Settings(delay=0, browser_fallback=False, llm_enabled=False),
        report_progress=lambda phase, url, message: progress_updates.append(
            (phase, url, message)
        ),
    )
    assert enriched["email"] == "hello@testauthor.com"
    assert enriched["phone"] == "+14155550123"
    assert enriched["state_region"] == "New York"
    evidence = json.loads(enriched["field_evidence"])
    assert evidence["email"]["status"] == "found"
    assert evidence["phone"]["status"] == "found"
    assert evidence["state_region"]["checks"][-1]["method"] == "website_json_ld_address"
    assert any(phase == "Checking site crawl rules" for phase, _, _ in progress_updates)
    assert any(phase == "Checking author website" for phase, _, _ in progress_updates)
    assert any(phase == "Checking contact page" for phase, _, _ in progress_updates)
    assert any(
        check["source_url"] == "https://testauthor.com/contact"
        for check in evidence["email"]["checks"]
    )

    class CurrentLocationFetcher:
        controller = AlwaysRun()

        def fetch(self, url: str, **_kwargs) -> FetchResult:
            if url == "https://georgia-author.com/robots.txt":
                return FetchResult(url=url, html="", status=404, from_cache=False, attempts=1)
            html = """
            <html><body>
            <p>Author Abigail Aaronson is based in Georgia—she is an Atlanta native who still calls the city home.</p>
            </body></html>
            """
            return FetchResult(url=url, html=html, status=200, from_cache=False, attempts=1)

    location_record = {
        "website_url": "https://georgia-author.com",
        "country": "USA",
        "email": "",
        "phone": "",
        "field_evidence": "{}",
    }
    _enrich_from_personal_website(
        location_record,
        CurrentLocationFetcher(),  # type: ignore[arg-type]
        AlwaysRun(),
        Settings(delay=0, browser_fallback=False, llm_enabled=False),
    )
    assert location_record["state_region"] == "Georgia"
    location_evidence = json.loads(location_record["field_evidence"])
    assert location_evidence["state_region"]["checks"][0]["method"] == "website_current_residence_text"
    assert "based in Georgia" in location_evidence["state_region"]["checks"][0]["excerpt"]

    class AboutLocationFetcher:
        controller = AlwaysRun()

        def __init__(self) -> None:
            self.visited: list[str] = []

        def fetch(self, url: str, **_kwargs) -> FetchResult:
            self.visited.append(url)
            if url == "https://about-location.com/robots.txt":
                return FetchResult(url=url, html="", status=404, from_cache=False, attempts=1)
            if url == "https://about-location.com/about":
                html = (
                    "<html><body>She is an Atlanta native who still calls "
                    "the city home.</body></html>"
                )
            elif url == "https://about-location.com/contact":
                html = "<html><body>Contact the author.</body></html>"
            elif url == "https://about-location.com":
                html = '<html><body><a href="/about">About</a></body></html>'
            else:
                html = ""
            return FetchResult(url=url, html=html, status=200, from_cache=False, attempts=1)

    about_location_fetcher = AboutLocationFetcher()
    about_location_record = {
        "website_url": "https://about-location.com",
        "country": "USA",
        "email": "author@example.test",
        "phone": "+14155550123",
        "field_evidence": "{}",
    }
    _enrich_from_personal_website(
        about_location_record,
        about_location_fetcher,  # type: ignore[arg-type]
        AlwaysRun(),
        Settings(delay=0, browser_fallback=False, llm_enabled=False),
        force=True,
    )
    assert about_location_record["state_region"] == "Georgia"
    about_location_evidence = json.loads(about_location_record["field_evidence"])
    assert any(
        check["source_url"] == "https://about-location.com/about"
        and check["value"] == "Georgia"
        for check in about_location_evidence["state_region"]["checks"]
    )
    assert "https://about-location.com/about" in about_location_fetcher.visited
    assert "https://about-location.com/contact" in about_location_fetcher.visited

    class LlmContextFetcher:
        controller = AlwaysRun()

        def fetch(self, url: str, **_kwargs) -> FetchResult:
            if url == "https://llm-context.com/robots.txt":
                return FetchResult(url=url, html="", status=404, from_cache=False, attempts=1)
            pages = {
                "https://llm-context.com": (
                    "<html><body><nav>Navigation noise</nav>"
                    '<main>Homepage content</main><a href="/about">About</a>'
                    '<a href="/contact">Contact</a></body></html>'
                ),
                "https://llm-context.com/about": (
                    "<html><body><main>Atlanta author biography</main></body></html>"
                ),
                "https://llm-context.com/contact": (
                    "<html><body><main>Contact details page</main></body></html>"
                ),
            }
            return FetchResult(
                url=url, html=pages.get(url, ""), status=200, from_cache=False, attempts=1
            )

    llm_context: dict[str, str] = {}
    original_site_llm = runner_module.llm.extract_site_details_with_llm

    def capture_contact_context(page_text: str, **_kwargs) -> dict[str, str]:
        llm_context["text"] = page_text
        return {"email": "", "phone": "", "region": "", "evidence": ""}

    runner_module.llm.extract_site_details_with_llm = capture_contact_context
    try:
        _enrich_from_personal_website(
            {
                "website_url": "https://llm-context.com",
                "country": "USA",
                "email": "",
                "phone": "",
                "field_evidence": "{}",
            },
            LlmContextFetcher(),  # type: ignore[arg-type]
            AlwaysRun(),
            Settings(delay=0, browser_fallback=False, llm_enabled=True),
            force=True,
        )
    finally:
        runner_module.llm.extract_site_details_with_llm = original_site_llm
    assert "[HOMEPAGE: https://llm-context.com]" in llm_context["text"]
    assert "[ABOUT: https://llm-context.com/about]" in llm_context["text"]
    assert "[CONTACT: https://llm-context.com/contact]" in llm_context["text"]
    assert "Navigation noise" not in llm_context["text"]

    class LlmLocationFetcher:
        controller = AlwaysRun()

        def fetch(self, url: str, **_kwargs) -> FetchResult:
            if url == "https://llm-location.com/robots.txt":
                return FetchResult(url=url, html="", status=404, from_cache=False, attempts=1)
            pages = {
                "https://llm-location.com": (
                    "<html><body><main>Welcome to the official site; the author "
                    "is based in Atlanta and writes southern fiction.</main>"
                    '<a href="/about">About</a><a href="/contact">Contact</a></body></html>'
                ),
                "https://llm-location.com/about": (
                    "<html><body><main>About the author.</main></body></html>"
                ),
                "https://llm-location.com/contact": (
                    "<html><body><main>Contact me</main>"
                    '<a href="mailto:me@llm-location.com">Email</a>'
                    '<a href="tel:+14155550123">Call</a></body></html>'
                ),
            }
            return FetchResult(
                url=url, html=pages.get(url, ""), status=200, from_cache=False, attempts=1
            )

    location_context: dict[str, str] = {}
    original_site_llm = runner_module.llm.extract_site_details_with_llm

    def capture_location_context(page_text: str, country: str = "", **_kwargs) -> dict[str, str]:
        location_context["text"] = page_text
        location_context["country"] = country
        return {"email": "", "phone": "", "region": "Georgia", "evidence": "based in Atlanta"}

    runner_module.llm.extract_site_details_with_llm = capture_location_context
    try:
        llm_location_record = {
            "website_url": "https://llm-location.com",
            "country": "USA",
            "email": "",
            "phone": "",
            "field_evidence": "{}",
        }
        _enrich_from_personal_website(
            llm_location_record,
            LlmLocationFetcher(),  # type: ignore[arg-type]
            AlwaysRun(),
            Settings(delay=0, browser_fallback=False, llm_enabled=True),
            force=True,
        )
    finally:
        runner_module.llm.extract_site_details_with_llm = original_site_llm
    assert llm_location_record["state_region"] == "Georgia"
    assert location_context["country"] == "USA"
    assert "[HOMEPAGE: https://llm-location.com]" in location_context["text"]
    assert "[ABOUT: https://llm-location.com/about]" in location_context["text"]
    assert "[CONTACT: https://llm-location.com/contact]" in location_context["text"]
    llm_location_evidence = json.loads(llm_location_record["field_evidence"])
    assert llm_location_evidence["state_region"]["checks"][-1]["method"] == "llm_location_fallback"
    assert llm_location_evidence["state_region"]["checks"][-1]["value"] == "Georgia"

    # The model must not be able to store a region that contradicts the country.
    assert parser_module.normalize_state_region("Georgia", "UK") == ""
    assert parser_module.normalize_state_region("Wales", "UK") == "Wales"
    assert parser_module.normalize_state_region("Atlanta", "USA") == "Georgia"
    assert parser_module.normalize_state_region("nowhereville", "USA") == ""

    # An AllAuthor microsite that declares its website behind the globe icon must
    # be captured, even when that site is a BookBub/Goodreads author page.
    declared_site_html = """
    <html><body>
      <ul class="social_icons">
        <li><a href="https://www.facebook.com/x" title="Follow me on Facebook"><i class="fa fa-facebook"></i></a></li>
        <li><a href="https://www.bookbub.com/profile/alex-parkview?follow=true" title="Visit my Website"><i class="fa fa-globe"></i></a></li>
        <li><a href="http://x.com/alexparkview" title="Find me on Twitter"><i class="fa fa-twitter"></i></a></li>
      </ul>
    </body></html>
    """
    assert (
        parser_module.extract_microsite_website(
            declared_site_html, "https://alexparkview.allauthor.com"
        )
        == "https://www.bookbub.com/profile/alex-parkview?follow=true"
    )
    # A social-only microsite declares no website, so nothing is returned.
    social_only_html = """
    <html><body>
      <ul class="social_icons">
        <li><a href="https://www.facebook.com/x" title="Follow me on Facebook"><i class="fa fa-facebook"></i></a></li>
      </ul>
    </body></html>
    """
    assert (
        parser_module.extract_microsite_website(
            social_only_html, "https://someone.allauthor.com"
        )
        == ""
    )

    class CommonPathFetcher:
        controller = AlwaysRun()

        def fetch(self, url: str, **_kwargs) -> FetchResult:
            html = (
                '<html><body><a href="mailto:contact@commonpath.com">Email</a></body></html>'
                if url == "https://commonpath.test/contact-us"
                else "<html><body>Author site</body></html>"
            )
            return FetchResult(url=url, html=html, status=200, from_cache=False, attempts=1)

    common_path_record = {
        "website_url": "https://commonpath.test",
        "email": "",
        "phone": "",
        "field_evidence": "{}",
    }
    _enrich_from_personal_website(
        common_path_record,
        CommonPathFetcher(),  # type: ignore[arg-type]
        AlwaysRun(),
        Settings(delay=0, browser_fallback=False, llm_enabled=False),
    )
    assert common_path_record["email"] == "contact@commonpath.com"
    common_evidence = json.loads(common_path_record["field_evidence"])
    assert any(
        check["source_url"] == "https://commonpath.test/contact-us"
        for check in common_evidence["email"]["checks"]
    )

    class RobotsFetcher:
        controller = AlwaysRun()

        def __init__(self) -> None:
            self.visited: list[str] = []
            self.s = Settings(delay=0)

        def fetch(self, url: str, **_kwargs) -> FetchResult:
            self.visited.append(url)
            if url == "https://robotssite.com/robots.txt":
                html = "User-agent: *\nCrawl-delay: 7\nDisallow: /contact-us\n"
            elif url == "https://robotssite.com":
                html = '<html><body><a href="/contact-us">Contact</a></body></html>'
            elif url == "https://robotssite.com/contact-us":
                html = '<html><body><a href="mailto:should-not-read@robotssite.com">Email</a></body></html>'
            else:
                html = "<html><body>Author site</body></html>"
            return FetchResult(url=url, html=html, status=200, from_cache=False, attempts=1)

    robots_fetcher = RobotsFetcher()
    robots_record = {
        "website_url": "https://robotssite.com",
        "email": "",
        "phone": "",
        "field_evidence": "{}",
    }
    _enrich_from_personal_website(
        robots_record,
        robots_fetcher,  # type: ignore[arg-type]
        AlwaysRun(),
        Settings(delay=0, browser_fallback=False, llm_enabled=False),
    )
    assert "https://robotssite.com/contact-us" not in robots_fetcher.visited
    assert robots_fetcher.s.delay == 7
    assert "email" not in robots_record or not robots_record["email"]
    robots_evidence = json.loads(robots_record["field_evidence"])
    assert any(
        check["status"] == "failed" and check["method"] == "robots_policy"
        for check in robots_evidence["email"]["checks"]
    )
    assert any(
        check["status"] == "not_found"
        for check in robots_evidence["state_region"]["checks"]
    )
    assert any(
        check["status"] == "failed" and check["method"] == "robots_policy"
        for check in robots_evidence["state_region"]["checks"]
    )
    print("ALL MICROSITE-WEBSITE TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
