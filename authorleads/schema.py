"""Shared spreadsheet column definitions, has_website rule, and contact/web-profile logic.

Kept in one place so the exporter, storage migration, sidecar, and UI
cannot drift apart.
"""
from __future__ import annotations

import json
from typing import Any, Mapping

SPREADSHEET_COLUMNS: tuple[dict[str, Any], ...] = (
    {"key": "name", "label": "Author Name", "width": 26, "editable": True},
    {"key": "book_title", "label": "Book Title", "width": 38, "editable": True},
    {"key": "contact", "label": "Contact", "width": 28, "editable": True},
    {"key": "web_profiles", "label": "Web_profiles", "width": 44, "editable": True},
    {"key": "country", "label": "Country", "width": 12, "editable": True},
    {"key": "state_region", "label": "State / Region", "width": 20, "editable": False},
    {"key": "website_url", "label": "Website URL", "width": 38, "editable": True},
    {"key": "website_status", "label": "Site status", "width": 14, "editable": False},
    {"key": "field_evidence", "label": "Evidence", "width": 58, "editable": False},
    {"key": "source_url", "label": "Source URL", "width": 40, "editable": False},
    {"key": "scraped_at", "label": "Scraped At", "width": 24, "editable": False},
)

COLUMN_LABELS: list[str] = [c["label"] for c in SPREADSHEET_COLUMNS]
COLUMN_KEYS: list[str] = [c["key"] for c in SPREADSHEET_COLUMNS]

# Priority order for social/web profile links.
SOCIAL_PRIORITY: tuple[str, ...] = ("facebook", "instagram", "x", "linkedin")


def has_website_from_url(website_url: str | None) -> bool:
    """Deterministic website rule: True when a website URL is present, else False."""
    return bool(str(website_url or "").strip())


def select_contact(record: Mapping[str, Any]) -> str:
    """Return phone if present, else email if present, else ''.

    Never guesses or fabricates a phone number or email address.
    """
    phone = str(record.get("phone") or "").strip()
    if phone:
        return phone
    email = str(record.get("email") or "").strip()
    if email:
        return email
    return ""


def format_web_profiles(record: Mapping[str, Any]) -> str:
    """Return all non-empty social/web profile URLs (FB, IG, X, LinkedIn)."""
    urls: list[str] = []
    for key in SOCIAL_PRIORITY:
        url = str(record.get(key) or "").strip()
        if url and url not in urls:
            urls.append(url)
    return " | ".join(urls)


def select_email_or_contact(record: Mapping[str, Any]) -> str:
    """Return explicit email, else first available social URL, else ''.

    Priority: email > facebook > instagram > x > linkedin.
    Never guesses or fabricates an email address.
    """
    email = str(record.get("email") or "").strip()
    if email:
        return email
    for key in SOCIAL_PRIORITY:
        url = str(record.get(key) or "").strip()
        if url:
            return url
    return ""


def format_field_evidence(record: Mapping[str, Any]) -> str:
    """Render bounded, source-linked evidence for CSV/XLSX exports."""
    raw = record.get("field_evidence") or "{}"
    try:
        evidence = json.loads(raw) if isinstance(raw, str) else raw
    except (ValueError, TypeError):
        return ""
    if not isinstance(evidence, dict):
        return ""

    lines: list[str] = []
    for field in ("website_url", "email", "phone", "contact", "state_region"):
        detail = evidence.get(field)
        if not isinstance(detail, dict):
            lines.append(f"{field}: not_checked")
            continue
        checks = detail.get("checks", [])
        if not isinstance(checks, list):
            continue
        if not checks:
            lines.append(f"{field}: {detail.get('status', 'not_checked')}")
            continue
        for check in checks[-3:]:
            if not isinstance(check, dict):
                continue
            parts = [f"{field}: {check.get('status', 'not_checked')}"]
            if check.get("method"):
                parts.append(f"method={check['method']}")
            if check.get("source_url"):
                parts.append(str(check["source_url"]))
            if check.get("value"):
                parts.append(f"value={str(check['value'])[:180]}")
            if check.get("excerpt"):
                parts.append(str(check["excerpt"])[:180])
            if check.get("error"):
                parts.append(str(check["error"])[:180])
            lines.append(" | ".join(parts))
    return "\n".join(lines)


def record_to_spreadsheet_row(record: Mapping[str, Any]) -> list[str]:
    """Map an author record dict to a list of strings in SPREADSHEET_COLUMNS order."""
    out: list[str] = []
    for col in SPREADSHEET_COLUMNS:
        key = col["key"]
        if key == "contact":
            val = str(record.get("contact") or "").strip()
            if not val:
                val = select_contact(record)
            out.append(val)
        elif key == "web_profiles":
            val = str(record.get("web_profiles") or "").strip()
            if not val:
                val = format_web_profiles(record)
            out.append(val)
        elif key == "field_evidence":
            out.append(format_field_evidence(record))
        else:
            raw = record.get(key, "")
            out.append("" if raw is None else str(raw))
    return out
