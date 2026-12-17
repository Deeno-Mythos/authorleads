"""Filter logic: country normalisation and the lead decision.

Rules:
    * Keep only country in {USA, UK}
    * Authors with a listed website are NOT skipped: every USA/UK author is
      saved and tagged via `has_website` ('Has website' / 'No website').
    * Dedupe by source_url  -> enforced by UNIQUE(source_url) in SQLite
"""
from __future__ import annotations

from typing import Any

from .schema import has_website_from_url

TARGET_COUNTRIES = ("USA", "UK")

_US_ALIASES = {
    "united states",
    "united states of america",
    "usa",
    "u.s.a.",
    "us",
    "u.s.",
    "america",
}
_UK_ALIASES = {
    "united kingdom",
    "uk",
    "u.k.",
    "great britain",
    "britain",
    "england",
    "scotland",
    "wales",
    "northern ireland",
}


def normalise_country(raw: str) -> str:
    """Map a published country string to USA | UK | OTHER | UNKNOWN."""
    value = (raw or "").strip().lower()
    if not value:
        return "UNKNOWN"
    if value in _US_ALIASES:
        return "USA"
    if value in _UK_ALIASES:
        return "UK"
    return "OTHER"


def decide(country: str, listed_website: str = "") -> tuple[int, str]:
    """Return (is_lead, skip_reason). skip_reason is '' when is_lead == 1."""
    if country not in TARGET_COUNTRIES:
        return 0, f"country={country or 'UNKNOWN'}"
    return 1, ""


def apply(record: dict[str, Any]) -> dict[str, Any]:
    """Fill `country`, `has_website`, `is_lead` and `skip_reason` in place."""
    country = normalise_country(record.get("country_raw", ""))
    website_url = str(
        record.get("website_url") or record.get("listed_website") or ""
    ).strip()
    is_lead, skip_reason = decide(country, website_url)
    record["country"] = country
    record["website_url"] = website_url
    record["has_website"] = int(has_website_from_url(website_url))
    record["is_lead"] = is_lead
    record["skip_reason"] = skip_reason
    return record
