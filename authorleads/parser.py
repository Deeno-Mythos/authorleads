"""Extract author fields from a cached allauthor.com profile page.

Selectors were verified against live pages (see notes in README):

    name    -> <h1 class="product_title" itemprop="name">
    country -> <li>Country: <span itemprop='nationality'>United States</span></li>
    social  -> <a href="https://allauthor.com/fb|tw|insta|ln/{id}/"> in Contact tab
    website -> external <a href> not in NON_PERSONAL_HOSTS, else bio free-text

Social hrefs are stored **exactly as shown on the profile** (allauthor.com
redirects). Resolving them would require fetching Facebook/Instagram/X/
LinkedIn, which rule 5 forbids.
"""
from __future__ import annotations

import json
import re
from typing import Any
from urllib.parse import urljoin

from . import rust_scraper
from .config import NON_PERSONAL_HOSTS
from .phonemail import extract_contacts_from_html
from .schema import (
    format_web_profiles,
    has_website_from_url,
    select_contact,
    select_email_or_contact,
)

# --- social redirect patterns ------------------------------------------------
# Profile contact links look like: https://allauthor.com/fb/211004/
_SOCIAL_PATTERNS: dict[str, re.Pattern[str]] = {
    "facebook": re.compile(r"^https?://(?:www\.)?allauthor\.com/fb/\d+/?$", re.I),
    "x": re.compile(r"^https?://(?:www\.)?allauthor\.com/tw/\d+/?$", re.I),
    "instagram": re.compile(r"^https?://(?:www\.)?allauthor\.com/insta/\d+/?$", re.I),
    "linkedin": re.compile(r"^https?://(?:www\.)?allauthor\.com/ln/\d+/?$", re.I),
}

# --- bio ---------------------------------------------------------------------
_BIO_RE = re.compile(r"BIOGRAPHY", re.I)
_TAG_RE = re.compile(r"<[^>]+>")
_WS_RE = re.compile(r"\s+")

_URL_IN_BIO_RE = re.compile(
    r"https?://([a-z0-9][a-z0-9\-]{0,62}(?:\.[a-z0-9][a-z0-9\-]{0,62})*\.[a-z]{2,24}(?:/[^\s<>\"']*)?)",
    re.I,
)
    # Domain-shaped token, not preceded by @ or word char (avoids email locals).
# demand >=2 dots and silently drop plain two-part domains like
# "myrettarobens.com", which is the common case for an author's own site.
_DOMAIN_RE = re.compile(
    r"(?<![\w@.\-])((?:www\.)?[a-z0-9][a-z0-9\-]{0,62}(?:\.[a-z0-9][a-z0-9\-]{0,62})*\.[a-z]{2,24})(?![\w-])",
    re.I,
)

# A domain in a bio is only the author's OWN site when an ownership cue sits
# next to it. Without this, publication lists become false positives:
#
#   kstone : "Her work has appeared in ... Apolloslyre.com, Trails.com,
#            Livestrong.com ..."   -> publications she wrote FOR, not her site
#   myretta: "You can find her online at myrettarobens.com"  -> her site
#
# The cue window is deliberately tight so a list of credits can never trigger.
_OWNERSHIP_RE = re.compile(
    r"(?:"
    r"web\s*site"                                     # "website" / "web site"
    r"|online\s+at"                                   # "online at X"
    r"|find\s+\w+\s+(?:online\s+)?at"                 # "find her at X"
    r"|(?:my|her|his|their|your|own)\s+(?:official\s+|personal\s+|author\s+)?site"
    r"|personal\s+(?:web\s*)?site"
    r"|visit\s+(?:her|his|them|my|your)?\s*(?:at\b|website|site)"
    r")",
    re.I,
)

_US_STATE_ABBREVIATIONS = {
    "AL": "Alabama", "AK": "Alaska", "AZ": "Arizona", "AR": "Arkansas",
    "CA": "California", "CO": "Colorado", "CT": "Connecticut", "DE": "Delaware",
    "FL": "Florida", "GA": "Georgia", "HI": "Hawaii", "ID": "Idaho",
    "IL": "Illinois", "IN": "Indiana", "IA": "Iowa", "KS": "Kansas",
    "KY": "Kentucky", "LA": "Louisiana", "ME": "Maine", "MD": "Maryland",
    "MA": "Massachusetts", "MI": "Michigan", "MN": "Minnesota",
    "MS": "Mississippi", "MO": "Missouri", "MT": "Montana", "NE": "Nebraska",
    "NV": "Nevada", "NH": "New Hampshire", "NJ": "New Jersey",
    "NM": "New Mexico", "NY": "New York", "NC": "North Carolina",
    "ND": "North Dakota", "OH": "Ohio", "OK": "Oklahoma", "OR": "Oregon",
    "PA": "Pennsylvania", "RI": "Rhode Island", "SC": "South Carolina",
    "SD": "South Dakota", "TN": "Tennessee", "TX": "Texas", "UT": "Utah",
    "VT": "Vermont", "VA": "Virginia", "WA": "Washington",
    "WV": "West Virginia", "WI": "Wisconsin", "WY": "Wyoming",
}
_US_STATE_NAMES = tuple(
    sorted(set(_US_STATE_ABBREVIATIONS.values()), key=len, reverse=True)
)
_UK_REGIONS = ("Northern Ireland", "England", "Scotland", "Wales")
_US_CITY_TO_STATE = {
    "atlanta": "Georgia",
    "austin": "Texas",
    "baltimore": "Maryland",
    "boston": "Massachusetts",
    "chicago": "Illinois",
    "cleveland": "Ohio",
    "columbus": "Ohio",
    "denver": "Colorado",
    "detroit": "Michigan",
    "honolulu": "Hawaii",
    "indianapolis": "Indiana",
    "las vegas": "Nevada",
    "los angeles": "California",
    "miami": "Florida",
    "minneapolis": "Minnesota",
    "nashville": "Tennessee",
    "new orleans": "Louisiana",
    "new york city": "New York",
    "philadelphia": "Pennsylvania",
    "phoenix": "Arizona",
    "richmond": "Virginia",
    "sacramento": "California",
    "san diego": "California",
    "san francisco": "California",
    "seattle": "Washington",
    "salt lake city": "Utah",
    "tampa": "Florida",
}
_LOCATION_LABEL_RE = re.compile(
    r"^(?:state|region|location|address)\s*:\s*(.+)$", re.I
)
_RESIDENCE_RE = re.compile(
    r"\b(?:currently\s+)?(?:lives?|resides?|is based|based|is located|located)\s+"
    r"(?:in|near|outside|around|on)\s+([^.;!?]{1,120})",
    re.I,
)
_US_CITIES_PATTERN = "|".join(
    re.escape(city)
    for city in sorted(_US_CITY_TO_STATE, key=len, reverse=True)
)
_CITY_HOME_RE = re.compile(
    rf"\b(?P<city>{_US_CITIES_PATTERN})\s+native\b"
    r"[^.!?]{0,120}\b(?:still\s+)?calls?\s+the\s+city\s+home\b",
    re.I,
)
_CALLS_CITY_HOME_RE = re.compile(
    rf"\b(?:still\s+)?calls?\s+(?P<city>{_US_CITIES_PATTERN})\s+home\b",
    re.I,
)
_LOCATION_TRAIL_RE = re.compile(
    r"\s+(?:with|where|who|and|while|working|writing|surrounded|since)\b.*$",
    re.I,
)
_JSON_LD_RE = re.compile(
    r"<script\b[^>]*type\s*=\s*['\"]application/ld\+json['\"][^>]*>(.*?)</script\s*>",
    re.I | re.S,
)

# Characters of context examined either side of a candidate domain.
_CUE_LOOKBACK = 70
_CUE_LOOKAHEAD = 45


def _clean(text: str | None) -> str:
    if not text:
        return ""
    return _WS_RE.sub(" ", text).strip()


def _walk_json(value: Any):
    if isinstance(value, dict):
        yield value
        for child in value.values():
            yield from _walk_json(child)
    elif isinstance(value, list):
        for child in value:
            yield from _walk_json(child)


def _json_ld_objects(html: str) -> list[dict[str, Any]]:
    items: list[dict[str, Any]] = []
    for match in _JSON_LD_RE.finditer(html or ""):
        try:
            data = json.loads(match.group(1).strip())
        except (ValueError, TypeError):
            continue
        items.extend(item for item in _walk_json(data) if isinstance(item, dict))
    return items


def extract_structured_state_region(html: str, country: str) -> str:
    """Extract an explicitly published JSON-LD addressRegion for a known country."""
    country_key = _clean(country).lower()
    known_us = country_key in (
        "united states", "united states of america", "usa", "u.s.a.", "us", "u.s.", "america",
    )
    known_uk = country_key in (
        "united kingdom", "uk", "u.k.", "great britain", "britain",
        "england", "scotland", "wales", "northern ireland",
    )
    for item in _json_ld_objects(html):
        region = item.get("addressRegion")
        if not isinstance(region, str):
            continue
        region = _clean(region)
        is_us, is_uk = known_us, known_uk
        if not (is_us or is_uk):
            address_country = item.get("addressCountry")
            if isinstance(address_country, dict):
                address_country = address_country.get("name") or address_country.get("@id")
            country_value = _clean(str(address_country or "")).lower()
            is_us = country_value in (
                "us", "usa", "united states", "united states of america",
            )
            is_uk = country_value in (
                "uk", "gb", "united kingdom", "great britain",
                "england", "scotland", "wales", "northern ireland",
            )
        if is_us:
            region_code = re.sub(r"^(?:US|USA)-", "", region.upper())
            state = _US_STATE_ABBREVIATIONS.get(region_code)
            if state:
                return state
            for state in _US_STATE_NAMES:
                if region.casefold() == state.casefold():
                    return state
        elif any(region.casefold() == candidate.casefold() for candidate in _UK_REGIONS):
            return next(candidate for candidate in _UK_REGIONS if region.casefold() == candidate.casefold())
    return ""


def extract_current_state_region(text: str, country: str) -> str:
    """Extract a US state or UK region only from clear current-residence wording."""
    country_key = _clean(country).lower()
    is_us = country_key in (
        "united states", "united states of america", "usa", "u.s.a.", "us", "u.s.", "america",
    )
    is_uk = country_key in (
        "united kingdom", "uk", "u.k.", "great britain", "britain",
        "england", "scotland", "wales", "northern ireland",
    )
    if not (is_us or is_uk):
        return ""

    text = _clean(text)
    for match in _RESIDENCE_RE.finditer(text):
        location = _clean(_LOCATION_TRAIL_RE.sub("", match.group(1))).strip(" ,")
        for state in _US_STATE_NAMES if is_us else _UK_REGIONS:
            if re.search(rf"(?<!\w){re.escape(state)}(?!\w)", location, re.I):
                return state
        if is_us:
            for city_match in _CALLS_CITY_HOME_RE.finditer(location):
                state = _US_CITY_TO_STATE.get(city_match.group("city").casefold())
                if state:
                    return state
            abbreviation = re.search(
                r"(?:,\s*|\bstate\s+of\s+)([A-Z]{2})\b", location
            )
            if abbreviation:
                state = _US_STATE_ABBREVIATIONS.get(abbreviation.group(1).upper())
                if state:
                    return state
        elif is_uk:
            continue

    if is_us:
        for pattern in (_CITY_HOME_RE, _CALLS_CITY_HOME_RE):
            for match in pattern.finditer(text):
                state = _US_CITY_TO_STATE.get(match.group("city").casefold())
                if state:
                    return state
    return ""


def normalize_state_region(raw: str, country: str) -> str:
    """Map a free-text US state or UK region mention to its canonical name.

    Accepts a full state name, a two-letter US abbreviation, a known US city, or
    a UK constituent country. Returns "" when the value does not clearly belong
    to `country`. Used to validate unconstrained model output before storing it.
    """
    value = _clean(raw)
    if not value:
        return ""
    country_key = _clean(country).lower()
    if country_key in (
        "united states", "united states of america", "usa", "u.s.a.", "us", "u.s.", "america",
    ):
        for state in _US_STATE_NAMES:
            if re.search(rf"(?<!\w){re.escape(state)}(?!\w)", value, re.I):
                return state
        abbreviation = re.fullmatch(r"\s*([A-Za-z]{2})\s*", value)
        if abbreviation:
            state = _US_STATE_ABBREVIATIONS.get(abbreviation.group(1).upper())
            if state:
                return state
        return _US_CITY_TO_STATE.get(value.casefold(), "")
    if country_key in (
        "united kingdom", "uk", "u.k.", "great britain", "britain",
        "england", "scotland", "wales", "northern ireland",
    ):
        for region in _UK_REGIONS:
            if re.search(rf"(?<!\w){re.escape(region)}(?!\w)", value, re.I):
                return region
    return ""


def make_field_evidence(
    status: str,
    source_url: str,
    method: str,
    value: str = "",
    raw_value: str = "",
    text: str = "",
    error: str = "",
) -> dict[str, Any]:
    """Build a bounded, source-linked evidence record for one extraction check."""
    excerpt = ""
    for candidate in (raw_value, value):
        candidate = _clean(candidate)
        if not candidate:
            continue
        match_at = text.casefold().find(candidate.casefold())
        if match_at >= 0:
            start = max(0, match_at - 70)
            end = min(len(text), match_at + len(candidate) + 70)
            excerpt = _clean(text[start:end])
            break
    return {
        "status": status,
        "source_url": source_url,
        "method": method,
        "value": value or raw_value,
        "excerpt": excerpt,
        **({"error": error[:250]} if error else {}),
    }


def _host(url: str) -> str:
    m = re.match(r"^[a-z][a-z0-9+.\-]*://([^/:?#]+)", url.strip(), re.I)
    if not m:
        return ""
    host = m.group(1).lower()
    return host[4:] if host.startswith("www.") else host


def _is_personal_host(host: str) -> bool:
    """True when `host` could plausibly be an author's own website."""
    if not host:
        return False
    if re.search(r"(?:^|\.)amazon\.[a-z.]+$", host):
        return False
    if host in NON_PERSONAL_HOSTS:
        return False
    # any subdomain of a blocked host, e.g. media.allauthor.com
    for blocked in NON_PERSONAL_HOSTS:
        if host == blocked or host.endswith("." + blocked):
            return False
    # AllAuthor-hosted pages (allauthor.com, allauthor.net, …) are not
    # independent personal websites, whatever the TLD.
    if "allauthor" in host.split("."):
        return False
    return True


# Author-profile platforms that are not "personal" hosts, but that an author may
# legitimately list as their *declared* website behind the AllAuthor globe icon
# (e.g. a BookBub or Goodreads author page). Trusted only for that declared link.
_DECLARED_WEBSITE_HOSTS = ("bookbub.com", "goodreads.com")


def _is_declared_website_host(host: str) -> bool:
    """True when `host` is acceptable for an author-declared website link."""
    if _is_personal_host(host):
        return True
    return any(host == h or host.endswith("." + h) for h in _DECLARED_WEBSITE_HOSTS)


# ---------------------------------------------------------------- extraction
def extract_name(dom: dict[str, Any]) -> str:
    return _clean(dom.get("name") or "")


def extract_country(dom: dict[str, Any]) -> str:
    """Return the raw country string exactly as published ('', if absent)."""
    return _clean(dom.get("country") or "")


def extract_state_region(dom: dict[str, Any], country: str, html: str = "") -> str:
    """Extract a clearly stated US state or UK constituent country from location text."""
    country_key = _clean(country).lower()
    if country_key in (
        "united states",
        "united states of america",
        "usa",
        "u.s.a.",
        "us",
        "u.s.",
        "america",
    ):
        location_kind = "us"
    elif country_key in ("united kingdom", "uk", "u.k.", "great britain", "britain"):
        location_kind = "uk"
    else:
        return ""

    candidates: list[tuple[str, bool]] = []
    for text in dom.get("li_texts") or []:
        text = _clean(text)
        match = _LOCATION_LABEL_RE.match(text)
        if match:
            candidates.append((match.group(1), True))
    for text in dom.get("address_texts") or []:
        text = _clean(text)
        if text:
            candidates.append((text, True))

    bio = _extract_bio_text(html)
    current_region = extract_current_state_region(bio, country)
    if current_region:
        return current_region
    candidates.extend((match.group(1), False) for match in _RESIDENCE_RE.finditer(bio))

    for raw_location, explicit_label in candidates:
        location = _clean(_LOCATION_TRAIL_RE.sub("", raw_location)).strip(" ,")
        if not location:
            continue
        if location_kind == "us":
            for state in _US_STATE_NAMES:
                if re.search(rf"(?<!\w){re.escape(state)}(?!\w)", location, re.I):
                    return state
            abbreviation_text = location if explicit_label else raw_location
            abbreviation = re.search(
                r"(?:,\s*|\bstate\s+of\s+)([A-Z]{2})(?:\s+\d{5}(?:-\d{4})?)?\b",
                abbreviation_text,
            )
            if explicit_label and not abbreviation:
                abbreviation = re.fullmatch(
                    r"\s*([A-Z]{2})(?:\s+\d{5}(?:-\d{4})?)?\s*",
                    abbreviation_text,
                    re.I,
                )
            if abbreviation:
                return _US_STATE_ABBREVIATIONS.get(abbreviation.group(1).upper(), "")
        else:
            for region in _UK_REGIONS:
                if re.search(rf"(?<!\w){re.escape(region)}(?!\w)", location, re.I):
                    return region
    return ""


def extract_book_title(dom: dict[str, Any]) -> str:
    """Return the first book title listed on the profile, exactly as written."""
    return _clean(dom.get("book_title") or "")


def extract_social(dom: dict[str, Any]) -> dict[str, str]:
    """Collect the four social redirect URLs exactly as shown on the profile."""
    out: dict[str, str] = {"facebook": "", "instagram": "", "x": "", "linkedin": ""}
    for anchor in dom.get("anchors") or []:
        href = _clean(anchor.get("href") or "")
        if not href:
            continue
        for key, pat in _SOCIAL_PATTERNS.items():
            if pat.match(href) and not out[key]:
                out[key] = href
    return out


def _extract_bio_text(html: str) -> str:
    """Return the text following the BIOGRAPHY heading, tags stripped."""
    html = html or ""
    m = _BIO_RE.search(html)
    if not m:
        return ""
    chunk = html[m.end() : m.end() + 8000]
    # Stop at the next major section marker so we don't crawl into the books tab.
    for stop in ("page-menu", "bookListingTab", "id=\"contactUsTab\"", "heading-box"):
        idx = chunk.find(stop)
        if idx > 0:
            chunk = chunk[:idx]
    return _clean(_TAG_RE.sub(" ", chunk))


def _bio_has_ownership_cue(bio: str, start: int, end: int) -> bool:
    """True when an ownership phrase sits close enough to claim the domain."""
    left = bio[max(0, start - _CUE_LOOKBACK) : start]
    right = bio[end : end + _CUE_LOOKAHEAD]
    return bool(_OWNERSHIP_RE.search(left) or _OWNERSHIP_RE.search(right))


def extract_website(dom: dict[str, Any], html: str = "") -> tuple[str, str]:
    """Return (url, source) for an author site or their AllAuthor microsite.

    A bio mention only counts when an ownership cue (\"website\", \"online at\",
    \"find her at\", \"my site\" ...) sits next to it, so a list of publications
    an author has written for is never mistaken for their own site. If no
    independent site is found, the profile's author-specific AllAuthor
    microsite is retained as a website URL.
    """
    anchors = dom.get("anchors") or []

    # 1) A real outbound link on the profile is the strongest signal.
    for a in anchors:
        href = _clean(a.get("href") or "")
        if not href or not href.lower().startswith(("http://", "https://")):
            continue
        host = _host(href)
        if _is_personal_host(host):
            return href, "link"

    # 2) Explicit http(s):// URL in the biography text (excluding non-personal hosts).
    bio = _extract_bio_text(html)
    if bio:
        for m in _URL_IN_BIO_RE.finditer(bio):
            full_url = "https://" + m.group(1).rstrip(".,;)") if m.group(0).lower().startswith("https://") else "http://" + m.group(1).rstrip(".,;)")
            host = _host(full_url)
            if _is_personal_host(host):
                return full_url, "bio"

        # 3) Bare domain in biography free-text, ownership cue (or explicit www.) required.
        for m in _DOMAIN_RE.finditer(bio):
            raw_dom = m.group(1)
            host = _host("https://" + raw_dom)
            if not _is_personal_host(host):
                continue
            if raw_dom.lower().startswith("www.") or _bio_has_ownership_cue(bio, m.start(), m.end()):
                # Normalise host case; keep the path as written.
                return "https://" + raw_dom.lower(), "bio"

    # Keep the author's own AllAuthor microsite as a usable website link.
    for a in anchors:
        href = _clean(a.get("href") or "")
        if not href or not href.lower().startswith(("http://", "https://")):
            continue
        host = _host(href)
        if host.endswith(".allauthor.com") and host != "media.allauthor.com":
            return href, "allauthor_microsite"

    return "", ""


def _anchor_is_declared_website(anchor: dict[str, Any]) -> bool:
    """True when an anchor is AllAuthor's author-declared website link.

    AllAuthor renders the author's own website with a globe icon and
    ``title="Visit my Website"``.
    """
    title = _clean(anchor.get("title") or "").lower()
    if "website" in title:
        return True
    markup = (anchor.get("html") or "").lower()
    return "fa-globe" in markup


def extract_microsite_website(html: str, microsite_url: str) -> str:
    """Return an external author website linked from an AllAuthor microsite."""
    dom = rust_scraper.extract_dom(html, base_url=microsite_url)

    def _resolve(anchor: dict[str, Any]) -> str:
        href = _clean(anchor.get("href") or "")
        if not href or href.lower().startswith(("mailto:", "tel:")):
            return ""
        return urljoin(microsite_url, href)

    # 1. The website the author themselves declared (globe icon / "Visit my
    #    Website"). Trusted even on platform hosts such as BookBub/Goodreads.
    primary = dom.get("social_icon_anchors") or dom.get("anchors") or []
    for anchor in primary:
        if not _anchor_is_declared_website(anchor):
            continue
        url = _resolve(anchor)
        if url and _is_declared_website_host(_host(url)):
            return url

    # 2. Otherwise accept any external personal-website link.
    preferred = (dom.get("info_anchors") or []) + (dom.get("contact_anchors") or [])
    for anchor in preferred or dom.get("anchors") or []:
        url = _resolve(anchor)
        if url and _is_personal_host(_host(url)):
            return url
    return ""


def parse_profile(html: str, source_url: str) -> dict[str, Any]:
    """Parse one profile page into a flat record.

    Every field is present; missing values are empty strings. Nothing is
    inferred or invented.
    """
    dom = rust_scraper.extract_dom(html, base_url=source_url)

    name = extract_name(dom)
    country_raw = extract_country(dom)
    state_region = extract_state_region(dom, country_raw, html)
    state_region_method = "profile_biography"
    if not state_region:
        state_region = extract_structured_state_region(html, country_raw)
        if state_region:
            state_region_method = "profile_json_ld_address"
    book_title = extract_book_title(dom)
    social = extract_social(dom)
    listed_website, website_source = extract_website(dom, html)

    # Contacts: only what is explicitly rendered.
    page_text = _clean(dom.get("page_text") or "")
    contacts = extract_contacts_from_html(html, page_text)
    phone_status = "found" if contacts.phone else "failed" if contacts.raw_phone else "not_found"
    phone_method = {
        "json_ld": "profile_json_ld",
        "tel": "profile_tel",
        "labelled_text": "profile_text",
        "page_text": "profile_text",
    }.get(
        contacts.phone_source,
        "phone_validation" if contacts.raw_phone and not contacts.phone else "profile_html",
    )
    email_status = "found" if contacts.email else "failed" if contacts.raw_email else "not_found"
    email_method = {
        "mailto": "profile_mailto",
        "json_ld": "profile_json_ld",
        "obfuscated_text": "profile_obfuscated_text",
        "labelled_text": "profile_text",
        "page_text": "profile_text",
    }.get(contacts.email_source, "")
    if not email_method and "@" in contacts.raw_email:
        email_method = "profile_mailto" if re.search(r"href\s*=\s*['\"]mailto:", html, re.I) else "profile_text"
        if not contacts.email:
            email_method = "email_validation"
    elif not email_method:
        email_method = "profile_html"
    website_is_microsite = website_source == "allauthor_microsite"
    website_status = (
        "not_checked" if website_is_microsite
        else "found" if listed_website
        else "not_found"
    )
    website_method = {
        "link": "profile_link",
        "bio": "profile_biography",
        "allauthor_microsite": "profile_microsite_link",
    }.get(website_source, "profile_html")
    field_evidence = {
        "website_url": {
            "status": website_status,
            "checks": [make_field_evidence(
                website_status,
                source_url,
                website_method,
                listed_website,
                text=page_text,
            )],
        },
        "email": {
            "status": email_status,
            "checks": [make_field_evidence(
                email_status,
                source_url,
                email_method,
                contacts.email,
                contacts.raw_email,
                page_text,
            )],
        },
        "phone": {
            "status": phone_status,
            "checks": [make_field_evidence(
                phone_status,
                source_url,
                phone_method,
                contacts.phone,
                contacts.raw_phone,
                page_text,
            )],
        },
        "state_region": {
            "status": "found" if state_region else "not_found",
            "checks": [make_field_evidence(
                "found" if state_region else "not_found",
                source_url,
                state_region_method,
                state_region,
                text=page_text,
            )],
        },
    }
    email_or_contact = select_email_or_contact(
        {"email": contacts.email, **social}
    )

    # Handle = the slug in the source URL.
    m = re.search(r"/author/([^/?#]+)/?", source_url)
    handle = m.group(1) if m else ""

    return {
        "source_url": source_url,
        "handle": handle,
        "name": name,
        "country_raw": country_raw,
        "country": "",          # filled by filters.normalise_country
        "state_region": state_region,
        "field_evidence": json.dumps(field_evidence, ensure_ascii=False),
        "phone": contacts.phone,
        "email": contacts.email,
        "facebook": social["facebook"],
        "instagram": social["instagram"],
        "x": social["x"],
        "linkedin": social["linkedin"],
        "listed_website": listed_website,
        "website_source": website_source,
        "website_url": listed_website,
        "website_status": "",
        "has_website": int(has_website_from_url(listed_website)),
        "book_title": book_title,
        "contact": select_contact({"phone": contacts.phone, "email": contacts.email}),
        "web_profiles": format_web_profiles(social),
        "email_or_contact": email_or_contact,
        "needs_book_lookup": 0 if book_title else 1,
        "review_status": "pending",
        "edited_fields": "[]",
        "notes": contacts.notes,
        "http_status": 200,
        "is_lead": 0,
        "skip_reason": "",
    }
