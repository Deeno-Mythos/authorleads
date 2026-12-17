"""Step A–D lead pipeline: RUSTScrapling fetch + dual LFM2 (System 1 / System 2).

Exact order required by the migration spec:

    Step A  fetch the AllAuthor profile URL with RUSTScrapling (via
            ``PoliteFetcher``) and convert the result to clean Markdown/text.
    Step B  System 1 (LFM2.5-350M) classifies the page and extracts the strict
            lead JSON in a single call.
    Step C  System 2 (LFM2.5-1.2B-Instruct) escalation: when the profile is
            recognised but key fields are missing (or confidence is low) it
            picks the single best next URL; that page is fetched and Step B is
            run on it again.
    Step D  System 2 merges the System 1 records into one final lead.

Everything downstream of this module (``filters``, ``Store.save_author``, the
spreadsheet schema) is untouched — ``lead_to_record`` maps the six-field lead
back onto the existing author record shape.

The Qwen3.5-0.8B hook is evaluation-only and never runs unless
``settings.lfm_debug_compare`` is set.
"""
from __future__ import annotations

import json
import logging
import re
import time
import urllib.parse
from dataclasses import dataclass, field
from typing import Any

from . import dual_llm, parser, rust_scraper
from .config import Settings
from .dual_llm import LEAD_FIELDS, diff_leads, normalise_lead
from .fetcher import FetchResult, PoliteFetcher
from .schema import (
    format_web_profiles,
    has_website_from_url,
    select_contact,
    select_email_or_contact,
)

log = logging.getLogger("authorleads.pipeline")

# At most one followed page per profile, exactly as Step C describes.
MAX_FOLLOW_PAGES = 1

# Host -> canonical social key. AllAuthor stores social links as redirects
# (allauthor.com/fb/{id}/), which ``parser._SOCIAL_PATTERNS`` matches; these
# host rules cover the case where System 1 returns a real social URL.
_SOCIAL_HOSTS: tuple[tuple[str, str], ...] = (
    ("facebook.com", "facebook"),
    ("fb.com", "facebook"),
    ("twitter.com", "x"),
    ("x.com", "x"),
    ("instagram.com", "instagram"),
    ("linkedin.com", "linkedin"),
)

# Elements whose text must never reach the models (see `_strip_noise_html`).
_NOISE_BLOCK_RE = re.compile(r"(?is)<(script|style|noscript)\b[^>]*>.*?</\1\s*>")
_COMMENT_RE = re.compile(r"(?s)<!--.*?-->")

# Analytics/embed endpoints AllAuthor ships; never a lead field.
_TRACKING_HOSTS: tuple[str, ...] = (
    "googletagmanager.com",
    "google-analytics.com",
    "doubleclick.net",
    "gstatic.com",
    "google.com",
    "facebook.com",
)

# Social platforms. Only the AllAuthor *redirect* anchors are author-specific;
# a plain link to one of these hosts is the site's own account (AllAuthor links
# its corporate twitter/linkedin/instagram in the footer), so it is dropped from
# the "other links" list rather than offered to the model as the author's.
_SOCIAL_DOMAINS: tuple[str, ...] = (
    "facebook.com",
    "fb.com",
    "twitter.com",
    "x.com",
    "instagram.com",
    "linkedin.com",
    "pinterest.com",
    "youtube.com",
    "tiktok.com",
)


@dataclass
class PageLog:
    """Per-page record of what the fetch layer and System 1 did."""

    url: str
    stage: str  # "profile" | "followed"
    status: int = 0
    used_browser: bool = False
    fetch_latency_ms: int = 0
    text_chars: int = 0
    model: str = ""
    s1_latency_ms: int = 0
    is_author_profile: bool | None = None
    confidence: str = ""
    error: str | None = None


@dataclass
class PipelineResult:
    """Full, loggable outcome of one profile run."""

    source_url: str
    lead: dict[str, Any]
    is_author_profile: bool | None = None
    escalated: bool = False
    next_url: str | None = None
    next_url_reason: str = ""
    synthesis_latency_ms: int = 0
    # External website recovered from the author's AllAuthor microsite (see
    # `_discover_microsite_website`); empty when the microsite was not needed.
    microsite_website: str = ""
    pages: list[PageLog] = field(default_factory=list)
    null_gaps: list[str] = field(default_factory=list)
    debug_diff: dict[str, Any] | None = None
    log_lines: list[str] = field(default_factory=list)
    error: str | None = None


def _empty_lead() -> dict[str, Any]:
    return {f: None for f in LEAD_FIELDS}


def _classify_social(url: str) -> str:
    """Map a social URL to its record key ('facebook'|'instagram'|'x'|'linkedin')."""
    for key, pattern in parser._SOCIAL_PATTERNS.items():
        if pattern.match(url):
            return key
    host = parser._host(url)
    for suffix, key in _SOCIAL_HOSTS:
        if host == suffix or host.endswith("." + suffix):
            return key
    return ""


def _ground_in_text(lead: dict[str, Any], text: str) -> dict[str, Any]:
    """Enforce the no-hallucination rule: keep only values present in `text`.

    A model may only report a field that literally appears in the page it was
    given. Anything else is discarded to ``None`` here, so a weak System 1 can
    never invent a state, a name or a URL that the page does not contain.
    """
    haystack = text.casefold()
    out = dict(lead)
    for field in ("author_name", "country", "state"):
        value = out.get(field)
        if value and str(value).casefold() not in haystack:
            out[field] = None
    for field in ("personal_website", "contact_page_url"):
        value = out.get(field)
        if value:
            needle = str(value).casefold()
            host = parser._host(str(value))
            if needle not in haystack and (not host or host.casefold() not in haystack):
                out[field] = None
    # A "personal website" must not be AllAuthor/social/retailer, mirroring the
    # rule the deterministic parser already applies to declared websites.
    website = out.get("personal_website")
    if website and not parser._is_declared_website_host(parser._host(str(website))):
        out["personal_website"] = None
    # An AllAuthor redirect (allauthor.com/fb/{id}/) is not the author's own
    # contact page either.
    if _is_allauthor_host(out.get("contact_page_url")):
        out["contact_page_url"] = None
    links = out.get("social_links")
    if links:
        kept = [
            url for url in links
            if parser._host(str(url)) and str(url).casefold() in haystack
        ]
        out["social_links"] = kept or None
    return out


def _normalise_next_url(url: str | None) -> str | None:
    """Give a scheme-less ``host/path`` the https:// prefix so it is fetchable."""
    if not url:
        return None
    url = url.strip()
    if url.lower().startswith(("http://", "https://")):
        return url
    if re.match(r"^[\w.\-]+\.[a-z]{2,24}(?:[/?#].*)?$", url, re.I):
        return "https://" + url
    return url


def _is_allauthor_host(url: str | None) -> bool:
    """True for an AllAuthor property in any TLD (auto-generated placeholders).

    AllAuthor also answers on ``allauthor.net``; a follow there can never yield
    an off-site personal website, so it is rejected exactly like
    ``allauthor.com``.
    """
    host = parser._host(url or "")
    return "allauthor" in host.split(".")


def _strip_noise_html(html: str) -> str:
    """Remove elements whose *contents* leak into the extracted page text.

    The Rust text extraction walks the DOM with no ignore-tags, so `<script>`
    bodies, `<style>` CSS and the markup inside `<noscript>` all become text.
    On AllAuthor that is ~13 KB of gtag/jQuery before the profile starts, which
    pushes ``Country: …`` and ``BIOGRAPHY`` past the System 1 window and leaves
    every field null.
    """
    if not html:
        return html
    return _COMMENT_RE.sub(" ", _NOISE_BLOCK_RE.sub(" ", html))


def _page_links_block(anchors: list[dict[str, Any]]) -> str:
    """A short, verbatim list of the page's useful hrefs for the models.

    The plain-text fallback used for cached pages contains no hrefs at all, so
    System 1 can neither ground a social link nor a website URL. Listing the
    real anchors restores that; since every entry is copied verbatim into the
    prompt, the no-hallucination guard still only accepts URLs the page shows.
    AllAuthor social redirects (``allauthor.com/fb/{id}``) are kept — they are
    the only social source — other AllAuthor links, trackers and bare social
    hosts (the site's own accounts) are not.
    """
    social: list[str] = []
    other: list[str] = []
    for anchor in anchors:
        href = str(anchor.get("href") or "").strip()
        if not href.lower().startswith(("http://", "https://")):
            continue
        if any(p.match(href) for p in parser._SOCIAL_PATTERNS.values()):
            if href not in social:
                social.append(href)
            continue
        host = parser._host(href)
        if not host or "allauthor" in host.split("."):
            continue
        if any(host == h or host.endswith("." + h) for h in _TRACKING_HOSTS):
            continue
        if any(host == h or host.endswith("." + h) for h in _SOCIAL_DOMAINS):
            continue
        if href not in other:
            other.append(href)
    lines: list[str] = []
    if social:
        lines += [f"- social: {url}" for url in social[:6]]
    if other:
        lines += [f"- {url}" for url in other[:8]]
    if not lines:
        return ""
    return "\n".join([dual_llm.LINKS_HEADING, *lines])


def _fetch_text(fetcher: PoliteFetcher, url: str) -> tuple[str, PageLog]:
    """Step A for one URL: fetch via RUSTScrapling, prefer clean Markdown."""
    page = PageLog(url=url, stage="profile")
    started = time.perf_counter()
    result: FetchResult = fetcher.fetch(url)
    page.fetch_latency_ms = int((time.perf_counter() - started) * 1000)
    page.status = result.status
    page.used_browser = result.used_browser
    page.error = result.error
    if result.error and not (result.markdown or result.html):
        return "", page
    text = result.markdown or ""
    if result.html:
        # Scripts/styles/noscript are stripped before parsing in both paths:
        # their text is where the biography *doesn't* live, and on the fallback
        # path it is what pushed the profile past the System 1 window.
        dom = rust_scraper.extract_dom(_strip_noise_html(result.html), base_url=url)
        if not text:
            # Legacy cache entries predate Markdown: derive the text from HTML.
            text = parser._clean(dom.get("page_text") or "")
        # The links are listed explicitly because they are the only source of
        # social/website URLs and they sit far outside the trimmed window.
        links = _page_links_block(dom.get("anchors") or [])
        if links:
            text = f"{text}\n\n{links}"
    page.text_chars = len(text)
    return text, page


_MICROSITE_HANDLE_RE = re.compile(r"/author/([^/?#]+)")


def _microsite_url(profile_url: str) -> str | None:
    """The author's own AllAuthor microsite URL, derived from the profile URL.

    Every author is published twice: at ``allauthor.com/author/<handle>/`` and
    at ``<handle>.allauthor.com``. Only the microsite carries the "Ways to
    reach <name>" block that links the author's real website; the public profile
    page does not reference it at all.
    """
    parsed = urllib.parse.urlsplit(profile_url or "")
    if (parsed.hostname or "").lower() not in ("allauthor.com", "www.allauthor.com"):
        return None
    match = _MICROSITE_HANDLE_RE.search(parsed.path or "")
    if not match:
        return None
    handle = urllib.parse.unquote(match.group(1)).strip().lower()
    if not re.fullmatch(r"[a-z0-9][a-z0-9._-]*", handle):
        return None
    return f"https://{handle}.allauthor.com"


def _discover_microsite_website(fetcher: PoliteFetcher, profile_url: str) -> str:
    """Fetch the author's microsite and return the external website it links.

    This is the one place a profile's ``personal_website`` can come from: the
    public profile page never contains the author's domain. The extraction is
    the deterministic, offline ``parser.extract_microsite_website`` (no model),
    so the value cannot be invented or hallucinated, and
    ``parser._is_declared_website_host`` guarantees an AllAuthor or social host
    can never end up as the website.

    A throwaway fetcher is used so the microsite request does not wait out the
    profile's crawl delay; the on-disk cache is shared, so a microsite already
    fetched (by this run or the legacy parser) costs nothing.
    """
    microsite = _microsite_url(profile_url)
    if not microsite:
        return ""
    microsite_fetcher = PoliteFetcher(fetcher.s, fetcher.controller)
    try:
        page = microsite_fetcher.fetch(microsite)
    except Exception as exc:  # noqa: BLE001 - discovery must never fail a run
        log.warning("microsite fetch failed for %s: %s", microsite, exc)
        return ""
    if not page.html:
        return ""
    website = parser.extract_microsite_website(page.html, microsite)
    if not website or not parser._is_declared_website_host(parser._host(website)):
        return ""
    return website


def run_lead_pipeline(
    start_url: str,
    *,
    fetcher: PoliteFetcher,
    settings: Settings,
    llm_url: str | None = None,
    system1_model: str | None = None,
    system2_model: str | None = None,
    max_tokens: int | None = None,
    timeout: float = 60.0,
) -> PipelineResult:
    """Run Steps A–D for one author profile URL."""
    llm_url = llm_url or settings.llm_url
    model1 = system1_model or settings.lfm_model_system1
    model2 = system2_model or settings.lfm_model_system2
    max_tokens = max_tokens or settings.lfm_max_tokens

    result = PipelineResult(source_url=start_url, lead=_empty_lead())
    s1_records: list[dict[str, Any]] = []
    visited = {start_url}

    # ---- Step A + Step B on the profile page -------------------------------
    profile_text, profile_log = _fetch_text(fetcher, start_url)
    result.pages.append(profile_log)
    result.log_lines.append(
        f"page=profile url={profile_log.url} status={profile_log.status} "
        f"browser={profile_log.used_browser} fetch_ms={profile_log.fetch_latency_ms} "
        f"chars={profile_log.text_chars} err={profile_log.error or '-'}"
    )
    if not profile_text:
        result.error = profile_log.error or "empty page text"
        result.log_lines.append(f"abort=no_text reason={result.error}")
        return result

    b_started = time.perf_counter()
    s1 = dual_llm.system1_triage_extract(
        profile_text, llm_url=llm_url, model=model1,
        max_tokens=max_tokens, timeout=timeout,
    )
    profile_log.s1_latency_ms = int((time.perf_counter() - b_started) * 1000)
    profile_log.model = model1
    profile_log.is_author_profile = bool(s1.get("is_author_profile"))
    profile_log.confidence = str(s1.get("confidence") or "")
    profile_log.error = profile_log.error or s1.get("error")
    result.is_author_profile = profile_log.is_author_profile
    s1_records.append(
        _ground_in_text(
            normalise_lead(s1),
            dual_llm.trim_for_llm(profile_text, dual_llm.SYSTEM1_MAX_CHARS),
        )
    )
    result.log_lines.append(
        f"step=B page=profile model={model1} latency_ms={profile_log.s1_latency_ms} "
        f"is_author_profile={profile_log.is_author_profile} "
        f"confidence={profile_log.confidence or '-'} err={s1.get('error') or '-'}"
    )

    if s1.get("error"):
        # A model/transport failure is NOT "this page is not an author": surface
        # it so the caller counts an error instead of silently dropping the
        # profile with an empty lead.
        result.error = f"system1: {s1['error']}"
        result.log_lines.append(f"abort=system1_error reason={s1['error']}")
        result.lead = _empty_lead()
        _finalise_logging(result, s1_records)
        return result

    if not s1.get("is_author_profile"):
        # Step C: not an author profile -> stop and log.
        result.log_lines.append("step=C decision=stop reason=not_author_profile")
        result.lead = _empty_lead()
        _finalise_logging(result, s1_records)
        return result

    # ---- Step C: escalation ------------------------------------------------
    known = s1_records[0]

    # The profile page never links the author's own domain (AllAuthor keeps it
    # on the author's microsite), so no amount of model escalation can fill
    # `personal_website`. Recover it from the microsite deterministically first.
    if not known.get("personal_website"):
        microsite_website = _discover_microsite_website(fetcher, start_url)
        result.microsite_website = microsite_website
        result.log_lines.append(
            f"step=A2 microsite={_microsite_url(start_url) or '-'} "
            f"website={microsite_website or '-'}"
        )
        if microsite_website:
            known = {**known, "personal_website": microsite_website}

    needs_url = any(known.get(f) is None for f in ("personal_website", "contact_page_url", "state"))
    low_confidence = profile_log.confidence == "low"
    escalated = False
    if needs_url or low_confidence:
        escalated = True
        result.escalated = True
        s2 = dual_llm.system2_next_url(
            profile_text, known, llm_url=llm_url, model=model2,
            max_tokens=max(64, max_tokens // 2), timeout=timeout,
        )
        next_url = _normalise_next_url(s2.get("next_url"))
        reason = str(s2.get("reason") or "")
        if next_url and not _appears_in_text(
            next_url, dual_llm.trim_for_llm(profile_text, dual_llm.SYSTEM2_MAX_CHARS)
        ):
            # System 2 named a page it was never shown: an invented URL.
            reason = (reason + " [rejected not in page text]").strip()
            next_url = None
        if next_url and _is_allauthor_host(next_url):
            # An AllAuthor follow can never yield an off-site personal
            # website, so skip it rather than waste a fetch.
            reason = (reason + " [rejected on-allauthor next_url]").strip()
            next_url = None
        result.next_url = next_url
        result.next_url_reason = reason
        result.log_lines.append(
            f"step=C escalated=True model={model2} next_url={next_url or '-'} "
            f"reason={result.next_url_reason or '-'} err={s2.get('error') or '-'}"
        )
        if _is_followable(next_url, visited):
            followed_text, followed_log = _fetch_text(fetcher, next_url)
            followed_log.stage = "followed"
            result.pages.append(followed_log)
            result.log_lines.append(
                f"page=followed url={followed_log.url} status={followed_log.status} "
                f"browser={followed_log.used_browser} fetch_ms={followed_log.fetch_latency_ms} "
                f"chars={followed_log.text_chars} err={followed_log.error or '-'}"
            )
            if followed_text:
                visited.add(next_url)
                fb_started = time.perf_counter()
                s1_follow = dual_llm.system1_triage_extract(
                    followed_text, llm_url=llm_url, model=model1,
                    max_tokens=max_tokens, timeout=timeout,
                )
                followed_log.s1_latency_ms = int((time.perf_counter() - fb_started) * 1000)
                followed_log.model = model1
                followed_log.is_author_profile = bool(s1_follow.get("is_author_profile"))
                followed_log.confidence = str(s1_follow.get("confidence") or "")
                followed_log.error = followed_log.error or s1_follow.get("error")
                if not s1_follow.get("error"):
                    s1_records.append(
                        _ground_in_text(
                            normalise_lead(s1_follow),
                            dual_llm.trim_for_llm(followed_text, dual_llm.SYSTEM1_MAX_CHARS),
                        )
                    )
                result.log_lines.append(
                    f"step=B page=followed model={model1} "
                    f"latency_ms={followed_log.s1_latency_ms} "
                    f"is_author_profile={followed_log.is_author_profile} "
                    f"confidence={followed_log.confidence or '-'} "
                    f"err={s1_follow.get('error') or '-'}"
                )
    else:
        result.log_lines.append("step=C escalated=False reason=all_fields_present_high_confidence")

    # ---- Step D: synthesis -------------------------------------------------
    result.lead = _synthesise_or_single(
        result, s1_records, llm_url, model2, max_tokens, timeout, run_synthesis=True
    )

    # The microsite website was extracted deterministically, not by a model, so
    # it is restored rather than lost if synthesis dropped it.
    if result.microsite_website and not result.lead.get("personal_website"):
        result.lead["personal_website"] = result.microsite_website

    # ---- Evaluation-only Qwen comparison -----------------------------------
    if settings.lfm_debug_compare:
        ref = dual_llm.qwen_reference_extract(
            profile_text, llm_url=llm_url, model=settings.lfm_debug_model,
            max_tokens=max_tokens, timeout=max(timeout, 90.0),
        )
        result.debug_diff = diff_leads(result.lead, normalise_lead(ref))
        result.log_lines.append(
            "debug=qwen_diff " + json.dumps(result.debug_diff, ensure_ascii=False)
        )

    _finalise_logging(result, s1_records)
    return result


def _is_followable(url: str | None, visited: set[str]) -> bool:
    if not url or url in visited:
        return False
    parsed = urllib.parse.urlsplit(url)
    return parsed.scheme in ("http", "https") and bool(parsed.hostname)


def _appears_in_text(url: str, text: str) -> bool:
    """True when the URL, or at least its host, literally occurs in `text`.

    Same no-hallucination rule the lead fields get: System 2 may only name a
    page it actually read. Without this a small model happily invents a
    plausible-looking domain (observed: ``www.allauthor.net/<handle>``).
    """
    haystack = text.casefold()
    if url.casefold() in haystack:
        return True
    host = parser._host(url)
    return bool(host) and host.casefold() in haystack


def _synthesise_or_single(
    result: PipelineResult,
    s1_records: list[dict[str, Any]],
    llm_url: str,
    model2: str,
    max_tokens: int,
    timeout: float,
    *,
    run_synthesis: bool,
) -> dict[str, Any]:
    """Step D: merge records with System 2 (falls back to the first record)."""
    if not s1_records:
        return _empty_lead()
    if not run_synthesis or len(s1_records) == 1:
        # A single record needs no reconciliation; avoid a pointless 1.2B call.
        return dict(s1_records[0])
    started = time.perf_counter()
    merged = dual_llm.system2_synthesize(
        s1_records, llm_url=llm_url, model=model2,
        max_tokens=max_tokens, timeout=timeout,
    )
    result.synthesis_latency_ms = int((time.perf_counter() - started) * 1000)
    merged.pop("error", None)
    result.log_lines.append(
        f"step=D synthesis model={model2} records={len(s1_records)} "
        f"latency_ms={result.synthesis_latency_ms}"
    )
    return normalise_lead(merged)


def _finalise_logging(result: PipelineResult, s1_records: list[dict[str, Any]]) -> None:
    """Record null-on-both-sides gaps and the final lead, then emit the log."""
    gaps = [
        f for f in LEAD_FIELDS
        if all((r.get(f) is None) for r in s1_records) and result.lead.get(f) is None
    ]
    result.null_gaps = gaps
    result.log_lines.append(
        "null_gaps=" + (",".join(gaps) if gaps else "(none)")
    )
    result.log_lines.append(
        "final_json=" + json.dumps(result.lead, ensure_ascii=False)
    )
    log.info(
        "pipeline %s escalated=%s lead=%s gaps=%s",
        result.source_url, result.escalated,
        json.dumps(result.lead, ensure_ascii=False), gaps,
    )


# ---------------------------------------------------------------------------
# Lead -> existing author record (schema/db layer stays untouched)
# ---------------------------------------------------------------------------

def lead_to_record(
    lead: dict[str, Any], source_url: str, microsite_website: str = ""
) -> dict[str, Any]:
    """Map the six-field LFM2 lead onto the existing author record shape.

    The deterministic post-processing helpers (personal-host check, state
    normalisation, social classification) are reused so a model value can never
    invent a website or a state that the downstream rules would have rejected.

    `microsite_website` is a website recovered from the author's AllAuthor
    microsite by rules rather than by a model (see
    ``run_lead_pipeline``/``PipelineResult``); it is used only when the model
    found no website of its own.
    """
    lead = normalise_lead(lead)
    country_raw = lead.get("country") or ""
    raw_state = lead.get("state") or ""

    state_region = (
        parser.normalize_state_region(raw_state, country_raw) if raw_state else ""
    )

    # Social links -> the four record columns.
    social = {"facebook": "", "instagram": "", "x": "", "linkedin": ""}
    for url in lead.get("social_links") or []:
        key = _classify_social(url)
        if key and not social[key]:
            social[key] = url

    # Personal website: only accept hosts the existing rules trust. System 1's
    # value wins; the rule-extracted microsite link is the fallback, and it is
    # tagged with its own source so the record says where the URL came from.
    website_url = ""
    website_source = ""
    for candidate, source in (
        ((lead.get("personal_website") or "").strip(), "lfm2_system1"),
        ((microsite_website or "").strip(), "allauthor_microsite_contact"),
    ):
        if not candidate.lower().startswith(("http://", "https://")):
            continue
        if not parser._is_declared_website_host(parser._host(candidate)):
            continue
        website_url = candidate
        website_source = source
        break

    contact_page_url = (lead.get("contact_page_url") or "").strip()

    m = re.search(r"/author/([^/?#]+)/?", source_url)
    handle = m.group(1) if m else ""

    record: dict[str, Any] = {
        "source_url": source_url,
        "handle": handle,
        "name": lead.get("author_name") or "",
        "country_raw": country_raw,
        "country": "",  # filled by filters.normalise_country
        "state_region": state_region,
        "phone": "",
        "email": "",
        "facebook": social["facebook"],
        "instagram": social["instagram"],
        "x": social["x"],
        "linkedin": social["linkedin"],
        "listed_website": website_url,
        "website_source": website_source,
        "website_url": website_url,
        "website_status": "",
        "has_website": int(has_website_from_url(website_url)),
        "book_title": "",
        "contact": select_contact({"phone": "", "email": ""}),
        "web_profiles": format_web_profiles(social),
        "email_or_contact": select_email_or_contact({"email": "", **social}),
        "needs_book_lookup": 1,
        "review_status": "pending",
        "edited_fields": "[]",
        "notes": "",
        "field_evidence": json.dumps(
            _lead_field_evidence(
                lead, source_url, website_url, contact_page_url, state_region
            ),
            ensure_ascii=False,
        ),
        "http_status": 200,
        "is_lead": 0,
        "skip_reason": "",
    }
    return record


def _lead_field_evidence(
    lead: dict[str, Any],
    source_url: str,
    website_url: str,
    contact_page_url: str,
    state_region: str,
) -> dict[str, Any]:
    """Minimal evidence entries mirroring the parser's field_evidence shape."""
    def check(status: str, value: str, method: str) -> list[dict[str, Any]]:
        return [parser.make_field_evidence(status, source_url, method, value)]

    return {
        "website_url": {
            "status": "found" if website_url else "not_found",
            "checks": check("found" if website_url else "not_found",
                            website_url, "lfm2_system1"),
        },
        "state_region": {
            "status": "found" if state_region else "not_found",
            "checks": check("found" if state_region else "not_found",
                            state_region, "lfm2_system1"),
        },
        "contact": {
            "status": "found" if contact_page_url else "not_found",
            "checks": check("found" if contact_page_url else "not_found",
                            contact_page_url, "lfm2_system1_contact_page"),
        },
    }


# ---------------------------------------------------------------------------
# Single-URL test entry point:  python -m authorleads.pipeline <URL>
# ---------------------------------------------------------------------------

def _main(argv: list[str]) -> int:
    import argparse
    import sys

    logging.basicConfig(
        level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s"
    )
    ap = argparse.ArgumentParser(
        prog="python -m authorleads.pipeline",
        description="Run one URL through the Step A–D LFM2 lead pipeline.",
    )
    ap.add_argument("url", help="AllAuthor profile URL to test")
    ap.add_argument("--delay", type=float, default=0.0,
                    help="crawl delay between network requests (default 0 for a single test)")
    ap.add_argument("--debug-compare", action="store_true",
                    help="also run Qwen3.5-0.8B and log a diff (evaluation only)")
    ap.add_argument("--json", action="store_true", help="print the final lead as JSON")
    args = ap.parse_args(argv)

    settings = Settings(delay=args.delay, lfm_debug_compare=args.debug_compare)
    fetcher = PoliteFetcher(settings, None)
    result = run_lead_pipeline(args.url, fetcher=fetcher, settings=settings)

    for line in result.log_lines:
        print(line)
    print("")
    print(json.dumps(result.lead, indent=2, ensure_ascii=False))
    return 0 if not result.error else 1


if __name__ == "__main__":
    import sys

    raise SystemExit(_main(sys.argv[1:]))
