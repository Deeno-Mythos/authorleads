"""Free, login-free web-search contact enrichment.

For authors whose email/phone or personal website is still unknown after the
profile and personal-website passes, query a public search engine (no account,
no API key, no cost) for their name plus contact keywords, then read emails,
phones and personal-site links from the result pages it finds.

A contact is only accepted when the author's name also appears on the page the
contact came from, so an unrelated person's details are never attributed to the
author. Nothing is invented: a value is used exactly as published on the page
that produced it, and its source URL is recorded as evidence.
"""
from __future__ import annotations

import base64
import logging
import re
from dataclasses import dataclass, field
from typing import Any, Callable, Mapping
from urllib.parse import parse_qs, quote_plus, unquote, urlparse

from . import parser, rust_scraper
from .config import Settings
from .control import Controller
from .fetcher import PoliteFetcher
from .phonemail import extract_contacts_from_html
from .website_search import _name_matches, _words

log = logging.getLogger("authorleads.web_search")

_DDG_HTML = "https://html.duckduckgo.com/html/?q="
_DDG_LITE = "https://lite.duckduckgo.com/lite/?q="
# Yahoo wraps each result as r.search.yahoo.com/.../RU=<percent-encoded-url>/...
# which is decodable, so it is a reliable fallback when DuckDuckGo rate-limits.
_YAHOO = "https://search.yahoo.com/search?p="
# Bing is geo-localised by IP; force the US market so a US author is not
# searched against a country-localised result set.
_BING = "https://www.bing.com/search?mkt=en-US&setlang=en&cc=US&q="
_ENGINES = (_DDG_HTML, _DDG_LITE, _YAHOO, _BING)

# Public search engines reject the research-crawler agent with a bot challenge,
# so the engine queries use a normal desktop-browser agent (the same one the
# headless-Chrome path sends). Candidate pages are still fetched politely with
# the configured agent.
_BROWSER_UA = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
)

# Search engines themselves are never candidate pages.
_SEARCH_HOST_SUFFIXES = ("duckduckgo.com", "bing.com", "google.com", "yahoo.com")

# Data brokers / people-search aggregators. They pass `_is_personal_host` but
# their "contact" data is not published by the author (and is often filler such
# as 2147483647), so they are never treated as a source of an author's contacts.
_DATA_BROKER_HOSTS = frozenset(
    {
        "zoominfo.com",
        "rocketreach.co",
        "rocketreach.com",
        "signalhire.com",
        "apollo.io",
        "leadiq.com",
        "hunter.io",
        "lusha.com",
        "uplead.com",
        "clearbit.com",
        "spokeo.com",
        "whitepages.com",
        "peoplesearchnow.com",
        "truepeoplesearch.com",
        "fastpeoplesearch.com",
        "thatsthem.com",
        "beenverified.com",
        "intelius.com",
        "radaris.com",
        "mylife.com",
        "peekyou.com",
        "cyberbackgroundchecks.com",
        "anywho.com",
        "yellowpages.com",
        "manta.com",
        "crunchbase.com",
        "bloomberg.com",
    }
)

# How many candidate pages to open per author (bounded politeness).
_MAX_CANDIDATE_PAGES = 4

# Search engines render their result pages server-side, so they are fetched on
# the fast static path with a short timeout. Escalating a rate-limited engine to
# headless Chrome only multiplies the wait (seconds of browser start-up per
# engine) without ever producing result links.
_SEARCH_TIMEOUT = 15.0
_SEARCH_RETRIES = 1


@dataclass
class WebSearchFinding:
    value: str
    raw: str
    source_url: str
    text: str = ""


@dataclass
class WebSearchFindings:
    email: WebSearchFinding | None = None
    phone: WebSearchFinding | None = None
    website_url: WebSearchFinding | None = None
    queries: list[str] = field(default_factory=list)
    pages_checked: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)


def _is_search_host(host: str) -> bool:
    return any(
        host == suffix or host.endswith("." + suffix)
        for suffix in _SEARCH_HOST_SUFFIXES
    )


def _is_data_broker(host: str) -> bool:
    return any(
        host == broker or host.endswith("." + broker)
        for broker in _DATA_BROKER_HOSTS
    )


# Sequences used as filler in scraped datasets (2147483647 is INT32_MAX; the
# rest are obvious placeholders). They parse as valid numbers, so they must be
# rejected by value rather than by phone-number validity.
_FILLER_PHONE_DIGITS = (
    "2147483647",
    "1234567890",
    "0123456789",
    "0987654321",
    "5555555555",
)


def _plausible_phone(e164: str) -> bool:
    """Reject filler/placeholder numbers that pass syntax but are not real."""
    digits = re.sub(r"\D", "", e164 or "")
    if not digits:
        return False
    if any(filler in digits for filler in _FILLER_PHONE_DIGITS):
        return False
    national = digits[1:] if digits.startswith("1") and len(digits) == 11 else digits
    if len(national) >= 7 and len(set(national)) == 1:
        return False
    return True


def _slug(text: str) -> str:
    return re.sub(r"[^a-z0-9]", "", (text or "").lower())


def _path(url: str) -> str:
    return urlparse(url).path or ""


def _unwrap_result_url(href: str) -> str:
    """Turn a search-engine result link into the real destination URL."""
    href = (href or "").strip()
    if not href:
        return ""
    if href.startswith("//"):
        href = "https:" + href
    parsed = urlparse(href)
    host = (parsed.hostname or "").lower()
    if host.endswith("duckduckgo.com"):
        target = parse_qs(parsed.query).get("uddg")
        return target[0] if target else ""
    if host.endswith("yahoo.com"):
        # Yahoo: r.search.yahoo.com/.../RU=<percent-encoded-url>/RK=...
        m = re.search(r"[?&/]RU=([^/&]+)", href)
        return unquote(m.group(1)) if m else ""
    if host.endswith("bing.com"):
        # Bing wraps the destination as ?u=a1<base64url(url)>.
        wrapped = (parse_qs(parsed.query).get("u") or [""])[0]
        if wrapped.startswith("a1"):
            encoded = wrapped[2:]
            padding = "=" * (-len(encoded) % 4)
            try:
                return base64.urlsafe_b64decode(encoded + padding).decode(
                    "utf-8", "replace"
                )
            except (ValueError, TypeError):
                return ""
        return ""
    return href


def _host_is_author_domain(host: str, name_slug: str) -> bool:
    return bool(name_slug) and name_slug in _slug(host)


# Words that mark a page as an author's own, as opposed to a namesake running
# some unrelated business (e.g. a designer named Julie Ryan).
_AUTHOR_TOKENS = frozenset(
    {
        "author",
        "authors",
        "authored",
        "book",
        "books",
        "bookbub",
        "novel",
        "novels",
        "publisher",
        "publishing",
        "writer",
        "writing",
        "memoir",
        "fiction",
        "series",
        "reader",
        "readers",
    }
)


def _page_supports_author(
    name: str, book_title: str, host: str, page_text: str
) -> bool:
    """Evidence the page belongs to this author rather than a namesake.

    A distinctive word from the book title is the strongest signal. When the
    page names no book (contact pages often don't), the author's own domain together
    with an author-related word is accepted, so a namesake's business site is not.
    """
    words = set(_words(page_text))
    distinctive = [word for word in _words(book_title) if len(word) > 3]
    if distinctive and words.intersection(distinctive):
        return True
    if not _host_is_author_domain(host, _slug(name)):
        return False
    return bool(words.intersection(_AUTHOR_TOKENS))


def _candidate_pages(html: str, base_url: str, author_name: str) -> list[str]:
    """Rank personal-site links from a results page, best guess first."""
    dom = rust_scraper.extract_dom(html, base_url=base_url)
    name_slug = _slug(author_name)
    scored: list[tuple[int, int, str]] = []
    seen: set[str] = set()
    for order, anchor in enumerate(dom.get("anchors") or []):
        href = _unwrap_result_url(anchor.get("href") or "")
        if not href or not href.lower().startswith(("http://", "https://")):
            continue
        host = parser._host(href)
        if (
            not host
            or _is_search_host(host)
            or _is_data_broker(host)
            or not parser._is_personal_host(host)
        ):
            continue
        if href in seen:
            continue
        seen.add(href)
        score = 0
        if name_slug and name_slug in _slug(host):
            score += 3
        if name_slug and name_slug in _slug(_path(href)):
            score += 2
        if name_slug and name_slug in _slug(anchor.get("text") or ""):
            score += 2
        scored.append((-score, order, href))
    scored.sort()
    return [href for _, _, href in scored]


def _queries(author_name: str, book_title: str) -> list[str]:
    queries = [f'"{author_name}" author email contact']
    if any(len(word) > 3 for word in _words(book_title)):
        queries.append(f'"{author_name}" "{book_title}" email')
    return queries


def _looks_like_results(html: str) -> bool:
    """True when `html` actually carries organic result links.

    A 200 page without them is a bot-challenge or an interstitial, so trying the
    next engine is better than parsing nothing.
    """
    low = (html or "").lower()
    return (
        "result__a" in low
        or "uddg=" in low
        or "r.search.yahoo.com" in low
        or "b_algo" in low
        or "ck/a?" in low
    )


def _fetch_results(
    query: str, fetcher: PoliteFetcher, settings: Settings
) -> tuple[str, str]:
    """Fetch a results page; try DuckDuckGo first, then Bing. Returns (html, url).

    Engines are queried on the fast static path (no browser escalation, one
    retry, capped timeout) so a rate-limited engine cannot stall the run by
    launching headless Chrome for every attempt.
    """
    timeout = min(settings.timeout, _SEARCH_TIMEOUT)
    for base in _ENGINES:
        url = base + quote_plus(query)
        res = fetcher.fetch(
            url,
            browser_fallback=False,
            browser="never",
            timeout=timeout,
            retries=_SEARCH_RETRIES,
            user_agent=_BROWSER_UA,
        )
        if res.error or not res.html or not _looks_like_results(res.html):
            continue
        return res.html, url
    return "", ""


def find_author_contacts(
    record: Mapping[str, Any],
    fetcher: PoliteFetcher,
    settings: Settings,
    controller: Controller,
    report_progress: Callable[[str, str, str], None] | None = None,
) -> WebSearchFindings:
    """Search the open web for the author's published contact details."""
    findings = WebSearchFindings()
    name = str(record.get("name") or "").strip()
    if not name:
        return findings
    book_title = str(record.get("book_title") or "").strip()
    name_slug = _slug(name)

    results_html = ""
    results_url = ""
    for query in _queries(name, book_title):
        if not controller.should_continue():
            return findings
        findings.queries.append(query)
        if report_progress:
            report_progress(
                "Searching the web", "", f"Querying a search engine for {name}"
            )
        html, url = _fetch_results(query, fetcher, settings)
        if html:
            results_html, results_url = html, url
            break
        findings.errors.append(f"no results for query: {query}")
    if not results_html:
        return findings

    candidates = _candidate_pages(results_html, results_url, name)
    for candidate in candidates[:_MAX_CANDIDATE_PAGES]:
        if not controller.should_continue():
            break
        if report_progress:
            report_progress(
                "Checking web result",
                candidate,
                "Reading a public page found by search",
            )
        res = fetcher.fetch(
            candidate,
            browser_fallback=settings.browser_fallback,
            retries=_SEARCH_RETRIES,
        )
        if res.error or not res.html:
            findings.errors.append(f"{candidate}: {res.error or 'empty response'}")
            continue
        dom = rust_scraper.extract_dom(res.html, base_url=candidate)
        page_text = parser._clean(dom.get("page_text") or "")
        host = parser._host(candidate)
        # The name must appear on the page, plus evidence that the page belongs
        # to this author (a book-title word, or the author's own domain with an
        # author-related word), so a namesake is never mistaken for the author.
        if (
            not page_text
            or not _name_matches(name, page_text)
            or not _page_supports_author(name, book_title, host, page_text)
        ):
            continue
        findings.pages_checked.append(candidate)

        if findings.website_url is None and _host_is_author_domain(host, name_slug):
            findings.website_url = WebSearchFinding(
                value=candidate, raw=candidate, source_url=candidate, text=page_text
            )

        contacts = extract_contacts_from_html(res.html, page_text)
        if findings.email is None and contacts.email:
            findings.email = WebSearchFinding(
                value=contacts.email,
                raw=contacts.raw_email or contacts.email,
                source_url=candidate,
                text=page_text,
            )
        # The loose page-text matcher ("page_text") reads raw JS bundles too,
        # where numbers like a webpack chunk ("1.18182/2.18182") look like a
        # US phone. For web search only explicitly-labelled numbers (tel:, JSON-LD,
        # "Phone: ...") are trustworthy.
        if (
            findings.phone is None
            and contacts.phone
            and contacts.phone_source != "page_text"
            and _plausible_phone(contacts.phone)
        ):
            findings.phone = WebSearchFinding(
                value=contacts.phone,
                raw=contacts.raw_phone or contacts.phone,
                source_url=candidate,
                text=page_text,
            )
        if findings.email and findings.phone:
            break

    return findings
