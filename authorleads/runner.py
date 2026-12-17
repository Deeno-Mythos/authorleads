"""Scrape orchestration.

Shared by the Phase 1 CLI and the Phase 2 Tauri sidecar: the sidecar spawns
this loop and relays `EventEmitter` output as JSON lines on stdout.

Flow per profile:
    1. skip if already stored (resumable, dedupe by source_url)
    2. fetch (cache hit => no network request, no delay)
    3. parse -> filter -> save to SQLite immediately (crash-safe)
    4. emit progress / record
"""
from __future__ import annotations

import heapq
import json
import logging
from dataclasses import dataclass, field
from typing import Any, Callable
from urllib.robotparser import RobotFileParser

from . import filters, llm, parser, rust_scraper, web_search
from .config import Settings
from .control import AlwaysRun, Controller
from .db import Store, utcnow
from .directory import DirectoryError, iter_handles
from .events import EventEmitter, NullEmitter
from .fetcher import PoliteFetcher
from .phonemail import (
    extract_contacts_from_html,
    normalize_phone,
    validate_email_syntax,
)
from .schema import (
    format_web_profiles,
    select_contact,
    select_email_or_contact,
)

log = logging.getLogger("authorleads.runner")


@dataclass
class RunState:
    """Mutable counters shared with the UI."""

    pages: int = 0
    leads: int = 0
    errors: int = 0
    skipped: int = 0
    cached: int = 0
    stopped: bool = False
    paused: bool = False
    handles_done: int = 0
    handles_total: int = 0
    current_name: str = ""
    current_url: str = ""
    current_phase: str = ""
    current_message: str = ""
    found_fields: list[str] = field(default_factory=list)
    errors_list: list[dict[str, Any]] = field(default_factory=list)

    def snapshot(self) -> dict[str, Any]:
        return {
            "pages": self.pages,
            "leads": self.leads,
            "errors": self.errors,
            "skipped": self.skipped,
            "cached": self.cached,
            "stopped": self.stopped,
            "paused": self.paused,
            "handles_done": self.handles_done,
            "handles_total": self.handles_total,
            "current_name": self.current_name,
            "current_url": self.current_url,
            "current_phase": self.current_phase,
            "current_message": self.current_message,
            "found_fields": self.found_fields,
        }


def profile_url(handle: str) -> str:
    return f"https://allauthor.com/author/{handle}/"


def handle_from_url(url: str) -> str:
    """Return the author handle from a profile URL, or '' when not a profile."""
    from urllib.parse import urlparse

    parts = [p for p in urlparse(str(url or "")).path.split("/") if p]
    if len(parts) >= 2 and parts[0] == "author":
        return parts[1]
    return parts[-1] if parts else ""


def _append_field_evidence(
    record: dict[str, Any], field_name: str, check: dict[str, Any]
) -> None:
    raw = record.get("field_evidence") or "{}"
    try:
        evidence = json.loads(raw) if isinstance(raw, str) else raw
    except (ValueError, TypeError):
        evidence = {}
    if not isinstance(evidence, dict):
        evidence = {}
    detail = evidence.get(field_name)
    if not isinstance(detail, dict):
        detail = {}
    checks = detail.get("checks", [])
    if not isinstance(checks, list):
        checks = []
    if check not in checks:
        checks.append(check)
    checks = checks[-12:]
    status = (
        "found"
        if any(item.get("status") == "found" for item in checks if isinstance(item, dict))
        else check["status"]
    )
    evidence[field_name] = {"status": status, "checks": checks}
    record["field_evidence"] = json.dumps(evidence, ensure_ascii=False)


def _allauthor_microsite_url(record: dict[str, Any]) -> str:
    """Return the author-specific AllAuthor subdomain, if it is the current site."""
    website_url = str(record.get("website_url") or "").strip()
    listed_website = str(record.get("listed_website") or "").strip()
    for value in (website_url, listed_website):
        if not value.lower().startswith(("http://", "https://")):
            continue
        host = parser._host(value)
        if host.endswith(".allauthor.com") and host != "media.allauthor.com":
            return value
        if value == website_url:
            return ""
    return ""


def _found_field_labels(record: dict[str, Any]) -> list[str]:
    fields: list[str] = []
    website_url = str(record.get("website_url") or "").strip()
    if website_url:
        fields.append(
            "AllAuthor microsite"
            if _allauthor_microsite_url(record)
            else "Website"
        )
    fields.extend(
        label
        for key, label in (
            ("email", "Email"),
            ("phone", "Phone"),
            ("state_region", "State / Region"),
        )
        if record.get(key)
    )
    return fields


def _is_html_document(html: str) -> bool:
    lowered = html.lower()
    return "<html" in lowered or "<!doctype" in lowered


def _discover_microsite_website(
    record: dict[str, Any],
    fetcher: PoliteFetcher,
    settings: Settings,
    controller: Controller,
    fetch_if_missing: bool = True,
) -> bool:
    """Replace an AllAuthor microsite fallback with its linked external website."""
    microsite_url = _allauthor_microsite_url(record)
    if not microsite_url:
        return False

    robots_url = microsite_url.rstrip("/") + "/robots.txt"
    microsite_html = ""
    for cached_url in (robots_url, microsite_url):
        cached_html = fetcher.read_cache(cached_url)
        if cached_html and _is_html_document(cached_html):
            microsite_html = cached_html
            break

    if not microsite_html and fetch_if_missing and controller.should_continue():
        microsite_settings = Settings.from_dict(settings.to_dict())
        microsite_fetcher = PoliteFetcher(microsite_settings, controller)
        robots = microsite_fetcher.fetch(robots_url)

        if _is_html_document(robots.html):
            microsite_html = robots.html
        elif robots.status in (401, 403) or robots.status >= 500 or (
            robots.status == 0 and robots.error
        ):
            log.warning(
                "could not read AllAuthor microsite %s: %s",
                microsite_url,
                robots.error,
            )
            _append_field_evidence(
                record,
                "website_url",
                parser.make_field_evidence(
                    "failed", robots_url, "microsite_fetch",
                    error=robots.error or f"HTTP {robots.status}",
                ),
            )
            return False
        else:
            rules = RobotFileParser()
            rules.set_url(robots_url)
            rules.parse((robots.html or "").splitlines())
            if not rules.can_fetch(settings.user_agent, microsite_url):
                log.info("AllAuthor robots.txt disallows microsite %s", microsite_url)
                _append_field_evidence(
                    record,
                    "website_url",
                    parser.make_field_evidence(
                        "failed", robots_url, "robots_policy",
                        error="Microsite access disallowed by robots.txt",
                    ),
                )
                return False
            crawl_delay = (
                rules.crawl_delay(settings.user_agent)
                or rules.crawl_delay("*")
                or 0
            )
            microsite_fetcher.s.delay = max(
                microsite_fetcher.s.delay, float(crawl_delay)
            )
            page = microsite_fetcher.fetch(microsite_url)
            if page.error or not page.html:
                log.warning(
                    "could not fetch AllAuthor microsite %s: %s",
                    microsite_url,
                    page.error,
                )
                _append_field_evidence(
                    record,
                    "website_url",
                    parser.make_field_evidence(
                        "failed", microsite_url, "microsite_fetch",
                        error=page.error or "empty response",
                    ),
                )
                return False
            microsite_html = page.html

    if not microsite_html:
        return False
    website_url = parser.extract_microsite_website(microsite_html, microsite_url)
    microsite_dom = rust_scraper.extract_dom(microsite_html, base_url=microsite_url)
    if not website_url:
        text = parser._clean(microsite_dom.get("page_text") or "")
        check = parser.make_field_evidence(
            "not_found", microsite_url, "microsite_contact_link", text=text
        )
        check["excerpt"] = text[:140]
        _append_field_evidence(record, "website_url", check)
        return False

    record["website_url"] = website_url
    record["website_source"] = "allauthor_microsite_contact"
    record["has_website"] = 1

    text = parser._clean(microsite_dom.get("page_text") or "")
    _append_field_evidence(
        record,
        "website_url",
        parser.make_field_evidence(
            "found",
            microsite_url,
            "microsite_contact_link",
            website_url,
            text=text,
        ),
    )
    return True


def _personal_site_robots(
    site_url: str,
    fetcher: PoliteFetcher,
    settings: Settings,
    report_progress: Callable[[str, str, str], None] | None = None,
) -> tuple[RobotFileParser | None, str]:
    from urllib.parse import urljoin, urlsplit

    parsed_url = urlsplit(site_url)
    cache_key = (
        parsed_url.scheme.lower(),
        (parsed_url.hostname or "").lower(),
        parsed_url.port,
    )
    policy_cache = getattr(fetcher, "_personal_site_robots_cache", None)
    if policy_cache is None:
        policy_cache = {}
        setattr(fetcher, "_personal_site_robots_cache", policy_cache)
    if cache_key in policy_cache:
        return policy_cache[cache_key]

    robots_url = urljoin(site_url, "/robots.txt")
    if report_progress:
        report_progress("Checking site crawl rules", robots_url, "Fetching robots.txt")
    response = fetcher.fetch(
        robots_url,
        use_cache=False,
        browser_fallback=False,
        on_progress=(
            lambda message: report_progress("Checking site crawl rules", robots_url, message)
            if report_progress
            else None
        ),
    )
    if response.status == 404:
        rules = RobotFileParser()
        rules.set_url(robots_url)
        rules.parse([])
        result = (rules, "")
    elif response.error or not response.html:
        result = (None, response.error or f"robots.txt HTTP {response.status}")
    else:
        rules = RobotFileParser()
        rules.set_url(robots_url)
        rules.parse(response.html.splitlines())
        crawl_delay = rules.crawl_delay(settings.user_agent) or rules.crawl_delay("*") or 0
        fetcher_settings = getattr(fetcher, "s", None)
        if fetcher_settings is not None and crawl_delay:
            fetcher_settings.delay = max(fetcher_settings.delay, float(crawl_delay))
        result = (rules, "")
    policy_cache[cache_key] = result
    return result


def _enrich_from_personal_website(
    record: dict[str, Any],
    fetcher: PoliteFetcher,
    controller: Controller,
    settings: Settings,
    force: bool = False,
    report_progress: Callable[[str, str, str], None] | None = None,
) -> None:
    """Politely fetch an author's own personal website (never social/Amazon)
    to extract contact details and location data missing from the author record.
    """
    site_url = str(record.get("website_url") or "").strip()
    if not site_url or not site_url.lower().startswith(("http://", "https://")):
        return
    host = parser._host(site_url)
    if not parser._is_personal_host(host):
        return
    edited = set(Store._parse_edited_fields(record.get("edited_fields")))
    needs_location = not record.get("state_region") and "state_region" not in edited
    # The website's reachability is only known once its homepage has been
    # fetched, so an unresolved status keeps the site worth checking even when
    # every contact field is already present.
    needs_status = not str(record.get("website_status") or "").strip()
    if (
        not force
        and record.get("email")
        and record.get("phone")
        and not needs_location
        and not needs_status
    ):
        return
    if not controller.should_continue():
        return

    from urllib.parse import urljoin

    def inference_text(page_dom: dict[str, Any]) -> str:
        return parser._clean(
            page_dom.get("main_text") or page_dom.get("page_text") or ""
        )

    needed_fields = [
        name for name in ("email", "phone")
        if not record.get(name) and name not in edited
    ]

    def retain_check_failure(source_url: str, method: str, error: str) -> None:
        for field_name in ("email", "phone", "state_region"):
            if not record.get(field_name) and field_name not in edited:
                _append_field_evidence(
                    record,
                    field_name,
                    parser.make_field_evidence(
                        "failed", source_url, method, error=error
                    ),
                )

    rules, robots_error = _personal_site_robots(
        site_url, fetcher, settings, report_progress
    )
    if robots_error:
        record["website_status"] = "unreachable"
        retain_check_failure(
            urljoin(site_url, "/robots.txt"), "robots_fetch", robots_error
        )
        return
    if rules is None:
        record["website_status"] = "unreachable"
        retain_check_failure(
            urljoin(site_url, "/robots.txt"),
            "robots_policy",
            "Could not determine whether the site permits crawling",
        )
        return
    # The server answered robots.txt, so the site is reachable even when it asks
    # us not to crawl it. Record that before the crawl decision so a perfectly
    # live site is never left with a blank status.
    record["website_status"] = "reachable"
    if not rules.can_fetch(settings.user_agent, site_url):
        retain_check_failure(
            urljoin(site_url, "/robots.txt"),
            "robots_policy",
            "robots.txt disallows the author website page",
        )
        return

    if report_progress:
        report_progress("Checking author website", site_url, "Fetching the site homepage")
    res = fetcher.fetch(
        site_url,
        browser_fallback=settings.browser_fallback,
        on_progress=(
            lambda message: report_progress("Checking author website", site_url, message)
            if report_progress
            else None
        ),
    )
    if (res.error or not res.html) and settings.browser_fallback and controller.should_continue():
        b_status, b_html, b_err = fetcher._fetch_stealthy(site_url)
        if b_status == 200 and b_html.strip():
            fetcher.write_cache(site_url, b_html, b_status)
            res = type(res)(url=site_url, html=b_html, status=b_status, from_cache=False, attempts=1)
    if res.error or not res.html:
        record["website_status"] = "unreachable"
        retain_check_failure(
            site_url, "website_fetch", res.error or "empty response"
        )
        return
    record["website_status"] = "reachable"

    current_html = res.html
    dom = rust_scraper.extract_dom(current_html, base_url=site_url)
    page_text = parser._clean(dom.get("page_text") or "")
    contacts = extract_contacts_from_html(current_html, page_text)
    def retain_evidence(page_url: str, page_text: str, page_contacts: Any, method: str) -> None:
        for field_name in needed_fields:
            if field_name == "email":
                value, raw_value = page_contacts.email, page_contacts.raw_email
                status = "found" if value else "not_found"
                evidence_method = page_contacts.email_source or method
            else:
                value, raw_value = page_contacts.phone, page_contacts.raw_phone
                status = "found" if value else "failed" if raw_value else "not_found"
                evidence_method = page_contacts.phone_source or method
                if raw_value and not value:
                    evidence_method = "phone_validation"
            _append_field_evidence(
                record,
                field_name,
                parser.make_field_evidence(
                    status, page_url, evidence_method, value, raw_value, page_text
                ),
            )

    def retain_location(page_url: str, page_html: str, page_text: str) -> None:
        if record.get("state_region") or "state_region" in edited:
            return
        country = str(record.get("country") or "")
        region = parser.extract_state_region(
            rust_scraper.extract_dom(page_html, base_url=page_url), country
        )
        method = "website_current_residence_or_address"
        if not region:
            region = parser.extract_current_state_region(page_text, country)
            method = "website_current_residence_text"
        if not region:
            region = parser.extract_structured_state_region(page_html, country)
            method = "website_json_ld_address"
        if region:
            record["state_region"] = region
        _append_field_evidence(
            record,
            "state_region",
            parser.make_field_evidence(
                "found" if region else "not_found",
                page_url,
                method,
                region,
                text=page_text,
            ),
        )

    retain_location(site_url, res.html, page_text)

    # If static HTML looks like an empty JS shell and browser_fallback is on, render with StealthyFetcher.
    if (
        settings.browser_fallback
        and not contacts.email
        and not contacts.phone
        and len(page_text) < 250
        and controller.should_continue()
    ):
        b_status, b_html, _ = fetcher._fetch_stealthy(site_url)
        if b_status == 200 and b_html.strip():
            fetcher.write_cache(site_url, b_html, b_status)
            current_html = b_html
            dom = rust_scraper.extract_dom(current_html, base_url=site_url)
            page_text = parser._clean(dom.get("page_text") or "")
            contacts = extract_contacts_from_html(current_html, page_text)

    inference_pages = {site_url: inference_text(dom)}
    retain_location(site_url, current_html, page_text)
    retain_evidence(site_url, page_text, contacts, "website_html")
    combined_text = page_text

    # Always inspect the conventional About and Contact pages. Queue any
    # additional same-site candidates after them, ordered by likely relevance.
    page_queue: list[tuple[int, int, str]] = []
    queued_urls = {site_url}
    queue_order = 0

    def queue_page(url: str, priority: int) -> None:
        nonlocal queue_order
        if parser._host(url) != host or url in queued_urls:
            return
        queued_urls.add(url)
        heapq.heappush(page_queue, (priority, queue_order, url))
        queue_order += 1

    about_url = urljoin(site_url, "/about")
    contact_url = urljoin(site_url, "/contact")
    queue_page(about_url, 0)
    queue_page(contact_url, 1)

    subpage_kws = (
        "contact", "about", "connect", "press", "media", "inquir",
        "author", "get-in-touch", "get in touch",
    )
    for anchor in dom.get("anchors") or []:
        href = parser._clean(anchor.get("href") or "")
        label = parser._clean(anchor.get("text") or "").lower()
        if not href:
            continue
        href_low = href.lower()
        if not any(keyword in href_low or keyword in label for keyword in subpage_kws):
            continue
        linked_url = urljoin(site_url, href)
        priority = 2 if "about" in href_low or "about" in label else (
            3 if any(term in href_low or term in label for term in ("contact", "inquir", "get in touch"))
            else 4
        )
        queue_page(linked_url, priority)

    for priority, path in enumerate(
        ("/about-us", "/about-me", "/contact-us", "/get-in-touch", "/connect"),
        start=5,
    ):
        queue_page(urljoin(site_url, path), priority)

    checked_subpages = 0
    while page_queue and checked_subpages < 5:
        _, _, sub_url = heapq.heappop(page_queue)
        is_required_page = sub_url in (about_url, contact_url)
        if (
            not is_required_page
            and contacts.email
            and contacts.phone
            and (record.get("state_region") or not needs_location)
        ):
            continue
        if not controller.should_continue():
            break
        checked_subpages += 1
        if not rules.can_fetch(settings.user_agent, sub_url):
            retain_check_failure(
                urljoin(sub_url, "/robots.txt"),
                "robots_policy",
                f"robots.txt disallows {sub_url}",
            )
            continue
        if report_progress:
            report_progress("Checking contact page", sub_url, "Fetching same-site contact/about page")
        cres = fetcher.fetch(
            sub_url,
            browser_fallback=settings.browser_fallback,
            on_progress=(
                lambda message, page_url=sub_url: report_progress(
                    "Checking contact page", page_url, message
                )
                if report_progress
                else None
            ),
        )
        if not cres.error and cres.html:
            cdoc = rust_scraper.extract_dom(cres.html, base_url=sub_url)
            ctext = parser._clean(cdoc.get("page_text") or "")
            if (
                settings.browser_fallback
                and len(ctext) < 250
                and controller.should_continue()
            ):
                b_status, b_html, _ = fetcher._fetch_stealthy(sub_url)
                if b_status == 200 and b_html.strip():
                    fetcher.write_cache(sub_url, b_html, b_status)
                    cdoc = rust_scraper.extract_dom(b_html, base_url=sub_url)
                    ctext = parser._clean(cdoc.get("page_text") or "")
                    cres = type(cres)(url=sub_url, html=b_html, status=b_status, from_cache=False, attempts=1)
            combined_text = f"{combined_text}\n[{sub_url}]\n{ctext}"
            inference_pages[sub_url] = inference_text(cdoc)
            c2 = extract_contacts_from_html(cres.html, ctext)
            retain_location(sub_url, cres.html, ctext)
            retain_evidence(sub_url, ctext, c2, "contact_page_html")
            if not contacts.email and c2.email:
                contacts.email = c2.email
            if not contacts.phone and c2.phone:
                contacts.phone = c2.phone
                contacts.notes = ""
            elif not contacts.phone and not contacts.notes and c2.notes:
                contacts.notes = c2.notes
        else:
            retain_check_failure(
                sub_url, "contact_page_fetch", cres.error or "empty response"
            )

    # Optional local LLM fallback for unstructured personal-site text. A single
    # schema-constrained pass extracts contacts AND location, so an author costs
    # at most ONE inference call no matter how many fields are missing (the old
    # code made up to two separate calls here, which dominated scrape time).
    if settings.llm_enabled and combined_text:
        country_code = str(record.get("country") or "")
        needs_contacts = not contacts.email or not contacts.phone
        needs_region = (
            needs_location
            and not record.get("state_region")
            and country_code in ("USA", "UK")
        )
        if needs_contacts or needs_region:
            page_order = [site_url, about_url, contact_url]
            page_order.extend(url for url in inference_pages if url not in page_order)
            sections: list[str] = []
            for page_url in page_order:
                text = inference_pages.get(page_url)
                if not text:
                    continue
                page_label = (
                    "HOMEPAGE" if page_url == site_url else
                    "ABOUT" if page_url == about_url else
                    "CONTACT" if page_url == contact_url else
                    "OTHER PAGE"
                )
                sections.append(f"[{page_label}: {page_url}]\n{text[:3000]}")
            llm_context = "\n\n".join(sections)

            if llm_context:
                details = llm.extract_site_details_with_llm(
                    llm_context,
                    country=country_code,
                    llm_url=settings.llm_url,
                    model=settings.chat_model,
                )
                if not contacts.email and details["email"]:
                    valid_email = validate_email_syntax(details["email"])
                    if valid_email:
                        contacts.email = valid_email
                        _append_field_evidence(
                            record, "email",
                            parser.make_field_evidence(
                                "found", site_url, "llm_fallback", valid_email,
                                text=combined_text,
                            ),
                        )
                if not contacts.phone and details["phone"]:
                    e164, notes = normalize_phone(details["phone"])
                    if e164:
                        contacts.phone = e164
                        contacts.notes = ""
                        _append_field_evidence(
                            record, "phone",
                            parser.make_field_evidence(
                                "found", site_url, "llm_fallback", e164,
                                text=combined_text,
                            ),
                        )
                    elif notes and not contacts.notes:
                        contacts.notes = notes
                if needs_region and details["region"]:
                    region = parser.normalize_state_region(
                        details["region"], country_code
                    )
                    if region:
                        record["state_region"] = region
                        _append_field_evidence(
                            record,
                            "state_region",
                            parser.make_field_evidence(
                                "found", site_url, "llm_location_fallback", region,
                                text=combined_text,
                            ),
                        )

    if contacts.email and not record.get("email"):
        record["email"] = contacts.email
        record["email_or_contact"] = select_email_or_contact(record)
    if contacts.phone and not record.get("phone"):
        record["phone"] = contacts.phone
        record["notes"] = ""
    elif contacts.notes and not record.get("phone") and not record.get("notes"):
        record["notes"] = contacts.notes
    record["contact"] = select_contact(record)


def _enrich_from_web_search(
    record: dict[str, Any],
    fetcher: PoliteFetcher,
    controller: Controller,
    settings: Settings,
    report_progress: Callable[[str, str, str], None] | None = None,
) -> None:
    """Search the open web for published contacts when the record still lacks them.

    Queries a public search engine (no login, no API key) for the author's name
    plus contact keywords and reads emails, phones and personal-site links from
    the public pages the results point to. A value is accepted only when the
    author's name also appears on the page it came from.
    """
    if not settings.web_search_enabled:
        return
    if not str(record.get("name") or "").strip():
        return
    edited = set(Store._parse_edited_fields(record.get("edited_fields")))
    needs_email = not record.get("email") and "email" not in edited
    needs_phone = not record.get("phone") and "phone" not in edited
    needs_site = (
        not str(record.get("website_url") or "").strip()
        and "website_url" not in edited
    )
    if not (needs_email or needs_phone or needs_site):
        return
    if not controller.should_continue():
        return

    findings = web_search.find_author_contacts(
        record, fetcher, settings, controller, report_progress=report_progress
    )

    if needs_site and findings.website_url:
        record["website_url"] = findings.website_url.value
        record["website_source"] = "web_search"
        record["has_website"] = 1
        _append_field_evidence(
            record,
            "website_url",
            parser.make_field_evidence(
                "found",
                findings.website_url.source_url,
                "web_search",
                findings.website_url.value,
                text=findings.website_url.text,
            ),
        )
    if needs_email and findings.email:
        valid_email = validate_email_syntax(findings.email.value)
        if valid_email:
            record["email"] = valid_email
            _append_field_evidence(
                record,
                "email",
                parser.make_field_evidence(
                    "found",
                    findings.email.source_url,
                    "web_search",
                    valid_email,
                    findings.email.raw,
                    findings.email.text,
                ),
            )
    if needs_phone and findings.phone:
        record["phone"] = findings.phone.value
        _append_field_evidence(
            record,
            "phone",
            parser.make_field_evidence(
                "found",
                findings.phone.source_url,
                "web_search",
                findings.phone.value,
                findings.phone.raw,
                findings.phone.text,
            ),
        )
    if findings.email or findings.phone or findings.website_url:
        record["contact"] = select_contact(record)
        record["email_or_contact"] = select_email_or_contact(record)


def _process_one_lfm(
    handle: str,
    url: str,
    result: Any,
    store: Store,
    settings: Settings,
    state: RunState,
    emitter: EventEmitter,
    fetcher: PoliteFetcher,
) -> dict[str, Any] | None:
    """Alternative extraction path: the Step A–D LFM2 dual-model pipeline.

    Enabled by ``settings.lfm_pipeline_enabled``. The profile page is already
    cached, so Step A's fetch is a cache hit (no extra network request). The
    extracted lead is mapped onto the existing record shape and then flows
    through the unchanged ``filters`` + ``Store.save_author`` layers.
    """
    from .pipeline import lead_to_record, run_lead_pipeline

    try:
        state.current_phase = "LFM2 pipeline (System 1 / System 2)"
        state.current_message = "Running dual-model triage, escalation and synthesis"
        emitter.progress(**state.snapshot())
        pr = run_lead_pipeline(url, fetcher=fetcher, settings=settings)
    except Exception as exc:  # noqa: BLE001 - a pipeline bug must not kill the run
        state.errors += 1
        state.handles_done += 1
        message = f"lfm2 pipeline failed: {type(exc).__name__}: {exc}"
        store.log_fetch(url, result.status, result.from_cache, result.attempts, message)
        state.errors_list.append({"source_url": url, "message": message})
        state.current_phase = "LFM2 pipeline failed"
        state.current_message = message
        emitter.error(message, source_url=url)
        emitter.progress(**state.snapshot())
        return None

    for line in pr.log_lines:
        log.info("lfm2 %s | %s", url, line)

    if pr.error:
        # Transport/model failure (e.g. the router died mid-run). Count it as an
        # error rather than saving a blank author or skipping silently.
        state.errors += 1
        state.handles_done += 1
        message = f"lfm2 pipeline: {pr.error}"
        store.log_fetch(
            url, result.status, result.from_cache, result.attempts, message
        )
        state.errors_list.append({"source_url": url, "message": message})
        state.current_phase = "LFM2 pipeline failed"
        state.current_message = message
        emitter.error(message, source_url=url)
        emitter.progress(**state.snapshot())
        return None

    if pr.is_author_profile is False:
        # System 1 said this is not an author profile -> stop without saving.
        state.skipped += 1
        state.handles_done += 1
        store.log_fetch(
            url, result.status, result.from_cache, result.attempts,
            "not_author_profile",
        )
        state.current_phase = "Not an author profile"
        state.current_message = "System 1 classified this page as not an author profile"
        emitter.progress(**state.snapshot())
        return None

    record = lead_to_record(pr.lead, url, pr.microsite_website)

    # The LFM2 lead deliberately carries no email/phone (the models only triage
    # name/country/website). Scrape the profile page itself deterministically so
    # published contacts are never silently dropped, exactly as the
    # deterministic parser does.
    if result.html:
        profile_dom = rust_scraper.extract_dom(result.html, base_url=url)
        profile_text = parser._clean(profile_dom.get("page_text") or "")

        # The LFM2 lead deliberately omits the plainly-rendered fields (the
        # listed book title and the four social redirect URLs). Extract them
        # from the profile HTML exactly as the deterministic parser does so
        # they are never silently dropped.
        book_title = parser.extract_book_title(profile_dom)
        if book_title and not record.get("book_title"):
            record["book_title"] = book_title
            record["needs_book_lookup"] = 0
        social = parser.extract_social(profile_dom)
        for key in ("facebook", "instagram", "x", "linkedin"):
            if social.get(key) and not record.get(key):
                record[key] = social[key]

        contacts = extract_contacts_from_html(result.html, profile_text)
        if contacts.email and not record.get("email"):
            record["email"] = contacts.email
            _append_field_evidence(
                record, "email",
                parser.make_field_evidence(
                    "found", url, contacts.email_source or "profile_html",
                    contacts.email, contacts.raw_email, profile_text,
                ),
            )
        if contacts.phone and not record.get("phone"):
            record["phone"] = contacts.phone
            _append_field_evidence(
                record, "phone",
                parser.make_field_evidence(
                    "found", url, contacts.phone_source or "profile_html",
                    contacts.phone, contacts.raw_phone, profile_text,
                ),
            )
        elif contacts.notes and not record.get("notes"):
            record["notes"] = contacts.notes
        record["contact"] = select_contact(record)
        record["web_profiles"] = format_web_profiles(record)
        record["email_or_contact"] = select_email_or_contact(record)

    record = filters.apply(record)

    # Contacts and location usually live on the author's own website, not the
    # AllAuthor profile. Enrich from it (and record whether it is reachable).
    if settings.scrape_personal_websites and record.get("has_website"):
        def _report_site_progress(phase: str, page_url: str, message: str) -> None:
            state.current_phase = phase
            state.current_message = message
            emitter.progress(**state.snapshot())

        _enrich_from_personal_website(
            record, fetcher, fetcher.controller, settings,
            report_progress=_report_site_progress,
        )

    if settings.web_search_enabled:
        def _report_search_progress(phase: str, page_url: str, message: str) -> None:
            state.current_phase = phase
            state.current_message = message
            emitter.progress(**state.snapshot())

        _enrich_from_web_search(
            record, fetcher, fetcher.controller, settings,
            report_progress=_report_search_progress,
        )

    record["scraped_at"] = utcnow()
    record["http_status"] = result.status

    store.save_author(record)
    store.log_fetch(url, result.status, result.from_cache, result.attempts, None)

    state.pages += 1
    state.handles_done += 1
    if result.from_cache:
        state.cached += 1
    if record["is_lead"]:
        state.leads += 1
    state.current_name = str(record.get("name") or handle)
    state.current_url = url
    state.current_phase = "Author saved"
    state.found_fields = _found_field_labels(record)
    state.current_message = (
        "Found: " + ", ".join(state.found_fields)
        if state.found_fields
        else "No website, email, phone, or state/region found on checked pages"
    )

    emitter.record(record)
    emitter.progress(**state.snapshot())
    return record


def process_one(
    handle: str,
    store: Store,
    fetcher: PoliteFetcher,
    settings: Settings,
    state: RunState,
    emitter: EventEmitter,
    rescrape_missing: bool = False,
    force: bool = False,
) -> dict[str, Any] | None:
    """Fetch, parse, filter and persist one profile. Returns the record or None."""
    url = profile_url(handle)

    # Already stored -> resume without refetching (unless re-scraping missing/legacy).
    # `force` is used by a targeted retry, where the stored row must be fetched again.
    already_done = False if force else (
        not store.needs_rescrape(url) if rescrape_missing else store.has_author(url)
    )
    if already_done:
        state.skipped += 1
        state.handles_done += 1
        # Make the resume-skip explicit. Without this the results table looks
        # frozen (a re-seen author is updated in place, so it emits no `record`)
        # while the counters keep advancing -- which reads as "stuck on one
        # author". Naming the phase/message tells the user rows are being
        # skipped on purpose, not stalled.
        state.current_phase = "Already stored — skipping (resume)"
        state.current_message = f"{handle} is already saved; continuing"
        state.found_fields = []
        emitter.progress(**state.snapshot())
        return None

    result = fetcher.fetch(url)
    if result.error == "stopped":
        # A stop was requested mid-wait. Not an error: the profile was never
        # fetched, so it stays un-stored and will be picked up on resume.
        return None
    if result.error or not result.html:
        state.errors += 1
        state.handles_done += 1
        message = result.error or "empty response"
        store.log_fetch(
            url, result.status or None, result.from_cache, result.attempts, message
        )
        state.errors_list.append({"source_url": url, "message": message})
        state.current_phase = "Profile fetch failed"
        state.current_message = message
        emitter.error(message, source_url=url, status=result.status)
        emitter.progress(**state.snapshot())
        return None

    if settings.lfm_pipeline_enabled:
        return _process_one_lfm(
            handle, url, result, store, settings, state, emitter, fetcher
        )

    try:
        state.current_phase = "Extracting profile"
        state.current_message = "Profile page loaded; extracting author details"
        emitter.progress(**state.snapshot())
        record = parser.parse_profile(result.html, url)
        record = filters.apply(record)
        if settings.llm_enabled and not record.get("website_url"):
            bio_text = parser._extract_bio_text(result.html)
            if bio_text:
                cand_site = llm.extract_website_with_llm(
                    bio_text, llm_url=settings.llm_url, model=settings.llm_model
                )
                if cand_site:
                    cand_url = cand_site if cand_site.lower().startswith(("http://", "https://")) else "https://" + cand_site
                    cand_host = parser._host(cand_url)
                    if (
                        cand_host
                        and cand_host in bio_text.lower()
                        and parser._is_personal_host(cand_host)
                    ):
                        record["listed_website"] = cand_url
                        record["website_source"] = "bio_llm"
                        record["website_url"] = cand_url
                        record["has_website"] = 1
                        _append_field_evidence(
                            record,
                            "website_url",
                            parser.make_field_evidence(
                                "found", url, "bio_llm", cand_url, text=bio_text
                            ),
                        )
        state.current_phase = "Checking linked author and contact pages"
        state.current_message = "Checking author microsite and published contact pages"
        emitter.progress(**state.snapshot())
        if _allauthor_microsite_url(record):
            existing = store.get_author(url)
            edited = (
                set(store._parse_edited_fields(existing.get("edited_fields")))
                if existing
                else set()
            )
            if not edited.intersection({"website_url", "has_website"}):
                _discover_microsite_website(
                    record, fetcher, settings, fetcher.controller
                )
        if settings.scrape_personal_websites and record.get("has_website"):
            def report_site_progress(phase: str, page_url: str, message: str) -> None:
                state.current_phase = phase
                state.current_message = message
                emitter.progress(**state.snapshot())

            _enrich_from_personal_website(
                record, fetcher, fetcher.controller, settings,
                report_progress=report_site_progress,
            )
        if settings.web_search_enabled:
            def report_search_progress(phase: str, page_url: str, message: str) -> None:
                state.current_phase = phase
                state.current_message = message
                emitter.progress(**state.snapshot())

            _enrich_from_web_search(
                record, fetcher, fetcher.controller, settings,
                report_progress=report_search_progress,
            )
        if settings.llm_enabled and record["country"] == "UNKNOWN":
            profile_text = parser._clean(
                rust_scraper.extract_dom(result.html, base_url=url).get("page_text") or ""
            )
            cls = llm.classify_country(
                profile_text,
                llm_url=settings.llm_url,
                model=settings.llm_model,
            )
            if cls["country"] in ("USA", "UK", "OTHER"):
                record["country"] = cls["country"]
                is_lead, skip_reason = filters.decide(record["country"])
                record["is_lead"] = is_lead
                record["skip_reason"] = skip_reason
            else:
                detail = cls.get("error") or cls.get("evidence") or "unclear"
                store.add_needs_review(url, "ambiguous_country", detail)
        record["scraped_at"] = utcnow()
        record["http_status"] = result.status
    except Exception as exc:  # noqa: BLE001 - a parse bug must not kill the run
        state.errors += 1
        state.handles_done += 1
        message = f"parse failed: {type(exc).__name__}: {exc}"
        store.log_fetch(url, result.status, result.from_cache, result.attempts, message)
        state.errors_list.append({"source_url": url, "message": message})
        state.current_phase = "Profile processing failed"
        state.current_message = message
        emitter.error(message, source_url=url)
        emitter.progress(**state.snapshot())
        return None

    # Persist immediately: a crash or pause never loses completed work.
    store.save_author(record)
    store.log_fetch(
        url, result.status, result.from_cache, result.attempts, None
    )

    state.pages += 1
    state.handles_done += 1
    if result.from_cache:
        state.cached += 1
    if record["is_lead"]:
        state.leads += 1
    state.current_name = str(record.get("name") or handle)
    state.current_url = url
    state.current_phase = "Author saved"
    state.found_fields = _found_field_labels(record)
    state.current_message = (
        "Found: " + ", ".join(state.found_fields)
        if state.found_fields
        else "No website, email, phone, or state/region found on checked pages"
    )

    emitter.record(record)
    emitter.progress(**state.snapshot())
    return record


def run(
    settings: Settings,
    store: Store,
    emitter: EventEmitter | None = None,
    limit: int | None = None,
    countries: tuple[str, ...] = ("USA", "UK"),
    controller: Controller | None = None,
    rescrape_missing: bool = False,
) -> dict[str, Any]:
    """Run the scrape to completion (or until the controller stops it)."""
    emitter = emitter or NullEmitter()
    controller = controller or AlwaysRun()
    settings.ensure_dirs()

    fetcher = PoliteFetcher(settings, controller)
    state = RunState()

    emitter.emit(
        "start",
        delay=settings.delay,
        concurrency=settings.concurrency,
        user_agent=settings.user_agent,
        limit=limit,
        countries=list(countries),
        db=str(settings.db_path),
        **controller.snapshot(),
    )
    emitter.progress(**state.snapshot())

    # Directory pagination must be throttled and stoppable too -- otherwise a
    # Stop click would be ignored for as long as enumeration takes. Enumeration
    # failures are retried inside `iter_handles`; if they persist they end
    # enumeration here instead of aborting the run (see the DirectoryError
    # guard below).
    handles = iter_handles(
        settings,
        countries=countries,
        limit=limit,
        throttle=fetcher.throttle,
        should_continue=controller.should_continue,
    )

    try:
        for handle, code in handles:
            if not controller.should_continue():
                state.stopped = True
                break
            if not controller.wait_if_paused():
                state.stopped = True
                break
            # Re-check after a possible pause: stop may have arrived meanwhile.
            if not controller.should_continue():
                state.stopped = True
                break

            state.handles_total = max(state.handles_total, state.handles_done + 1)
            state.current_name = handle
            state.current_url = profile_url(handle)
            state.current_phase = "Fetching AllAuthor profile"
            state.current_message = f"Loading {state.current_url}"
            state.found_fields = []
            emitter.progress(**state.snapshot())
            try:
                process_one(
                    handle,
                    store,
                    fetcher,
                    settings,
                    state,
                    emitter,
                    rescrape_missing=rescrape_missing,
                )
            except Exception as exc:  # noqa: BLE001 - keep the run alive
                state.errors += 1
                state.handles_done += 1
                message = f"unexpected: {type(exc).__name__}: {exc}"
                log.exception("failed on %s", handle)
                emitter.error(message, source_url=profile_url(handle))
    except DirectoryError as exc:
        # The directory endpoint stayed unreachable after retries. Report it and
        # finish with whatever was already enumerated rather than crashing out of
        # the run into idle.
        state.errors += 1
        message = f"directory enumeration stopped: {exc}"
        log.warning("%s", message)
        emitter.error(message)

    state.stopped = state.stopped or controller.stopped
    stats = store.stats()
    stats.update(state.snapshot())
    stats["state"] = controller.snapshot()["state"]
    emitter.done(stats)
    return stats


def retry_urls(
    settings: Settings,
    store: Store,
    emitter: EventEmitter | None = None,
    urls: tuple[str, ...] = (),
    controller: Controller | None = None,
) -> dict[str, Any]:
    """Fetch and process a fixed list of profile URLs again (no directory pass)."""
    emitter = emitter or NullEmitter()
    controller = controller or AlwaysRun()
    settings.ensure_dirs()

    fetcher = PoliteFetcher(settings, controller)
    state = RunState()
    targets = [url for url in urls if handle_from_url(url)]

    emitter.emit(
        "start",
        delay=settings.delay,
        concurrency=settings.concurrency,
        user_agent=settings.user_agent,
        limit=len(targets),
        countries=[],
        db=str(settings.db_path),
        **controller.snapshot(),
    )
    state.handles_total = len(targets)
    emitter.progress(**state.snapshot())

    for url in targets:
        if not controller.should_continue():
            state.stopped = True
            break
        if not controller.wait_if_paused():
            state.stopped = True
            break
        handle = handle_from_url(url)
        state.current_name = handle
        state.current_url = url
        state.current_phase = "Retrying profile"
        state.current_message = f"Loading {url} again"
        state.found_fields = []
        emitter.progress(**state.snapshot())
        try:
            process_one(
                handle,
                store,
                fetcher,
                settings,
                state,
                emitter,
                force=True,
            )
        except Exception as exc:  # noqa: BLE001 - keep the retry alive
            state.errors += 1
            state.handles_done += 1
            message = f"unexpected: {type(exc).__name__}: {exc}"
            log.exception("retry failed on %s", handle)
            emitter.error(message, source_url=url)

    state.stopped = state.stopped or controller.stopped
    stats = store.stats()
    stats.update(state.snapshot())
    stats["state"] = controller.snapshot()["state"]
    emitter.done(stats)
    return stats
