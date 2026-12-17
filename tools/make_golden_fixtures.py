"""Generate golden fixtures for the Python -> Rust sidecar port.

The Rust port (``src-tauri/src/core`` + ``src-tauri/src/store.rs``) must match
the Python behaviour byte-for-byte. To make that checkable this script runs the
Python reference implementations over a fixed set of inputs and dumps the
results to ``src-tauri/tests/fixtures/golden.json``. The Rust integration test
``src-tauri/tests/golden.rs`` replays the same inputs through the Rust port and
asserts equality, so extraction/formatting quality cannot silently regress
during the migration.

Regenerate after changing any of the ported Python modules::

    python tools/make_golden_fixtures.py
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from authorleads import filters, phonemail, schema  # noqa: E402

OUT = ROOT / "src-tauri" / "tests" / "fixtures" / "golden.json"


# --- inputs ------------------------------------------------------------------
# Records deliberately exercise the awkward cases: an int flag, a present-null,
# a list field, duplicated social URLs, and evidence carrying a status-only
# entry, an empty checks list and a non-list checks value.
RECORDS = [
    {},
    {
        "name": "Ada Lovelace",
        "book_title": "Notes on the Analytical Engine",
        "email": "ada@writersite.net",
        "phone": "",
        "country": "UK",
        "state_region": "London",
        "website_url": "https://ada.example.net",
        "website_status": "reachable",
        "source_url": "https://allauthor.com/author/ada/",
        "scraped_at": "2026-01-01T00:00:00",
        "has_website": 1,
    },
    {
        "name": "Bea Writer",
        "phone": "+15551230000",
        "email": "bea@writersite.net",
        "instagram": "https://instagram.com/bea",
        "facebook": "https://facebook.com/bea",
        "x": "https://instagram.com/bea",  # duplicate URL on purpose
        "linkedin": "",
        "has_website": 0,
        "source_url": "https://allauthor.com/author/bea/",
    },
    {
        "name": None,
        "contact": "  ",
        "web_profiles": "",
        "field_evidence": {
            "email": {
                "status": "found",
                "checks": [
                    {"status": "miss", "method": "profile"},
                    {"status": "found", "method": "mailto",
                     "source_url": "https://x", "value": "a@b.com"},
                ],
            },
            "phone": {"status": "not_checked"},
            "website_url": {"status": "unreachable", "checks": []},
            "contact": {"status": "found", "checks": "garbage"},
        },
    },
    {
        "name": "Zero Flags",
        "phone": 0,
        "email": "",
        "facebook": "https://facebook.com/zero",
        "field_evidence": "not json",
        "has_website": 0,
    },
]

EVIDENCE_RECORDS = [
    {"field_evidence": {}},
    {"field_evidence": "{}"},
    {
        "field_evidence": {
            "website_url": {"status": "found", "checks": [
                {"status": "found", "method": "microsite", "value": "https://site",
                 "excerpt": "x" * 200, "error": "timeout"},
            ]},
            "state_region": {"status": "found"},
        },
    },
    {"field_evidence": [1, 2]},
    {"field_evidence": True},
]

FILTER_CASES = [
    ("United States", "https://me.example.net"),
    ("USA", ""),
    ("united kingdom", "https://uk.example.net"),
    ("", ""),
    ("Canada", ""),
    ("  England  ", ""),
    ("u.s.a.", "https://me.example.net"),
]

EMAIL_CASES = [
    "ada@writersite.net",
    "hello@writersite.net",
    "contact@writersite.net",
    "info@writersite.net",
    "admin@writersite.net",
    "support@writersite.net",
    "noreply@writersite.net",
    "john.doe@example.com",
    "user@yourdomain.com",
    "abc@webuzo.com",
    "0123456789abcdef0123456789abcdef@collector.sentry.io",
    "42ab7f0e4a6c4a2f8f3d6e5b1c2a3d4e@sentry.io",
    "name@localhost",
]

PHONE_CASES = [
    "+15551234567",
    "+445551234567",
    "+1 555 123 4567",
    "555-123-4567",
    "4444444444",
    "0123456789",
    "+12025550143",
    "123",
    "+14707222222",
]


def main() -> None:
    data = {
        "schema": {
            "columns": [
                {
                    "key": c["key"],
                    "label": c["label"],
                    "width": c["width"],
                    "editable": c["editable"],
                }
                for c in schema.SPREADSHEET_COLUMNS
            ],
            "rows": [
                {"record": rec, "row": schema.record_to_spreadsheet_row(rec)}
                for rec in RECORDS
            ],
        },
        "contacts": [
            {
                "record": rec,
                "contact": schema.select_contact(rec),
                "web_profiles": schema.format_web_profiles(rec),
                "email_or_contact": schema.select_email_or_contact(rec),
            }
            for rec in RECORDS
        ],
        "evidence": [
            {"record": rec, "text": schema.format_field_evidence(rec)}
            for rec in EVIDENCE_RECORDS
        ],
        "filters": [
            {
                "country_raw": raw,
                "website_url": website,
                **filters.apply({"country_raw": raw, "website_url": website}),
            }
            for raw, website in FILTER_CASES
        ],
        "phonemail": {
            "emails": [
                {"value": v, "rejectable": phonemail.is_rejectable_email(v)}
                for v in EMAIL_CASES
            ],
            "phones": [
                {"value": v, "filler": phonemail.is_filler_phone(v)}
                for v in PHONE_CASES
            ],
        },
    }

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(
        json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    print(f"wrote {OUT} ({OUT.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
