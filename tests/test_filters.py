"""Unit tests for filter logic: country normalisation and the lead decision.

Run:  python -m tests.test_filters
"""
from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads import filters  # noqa: E402


def check(label: str, actual, expected) -> None:
    status = "ok " if actual == expected else "FAIL"
    print(f"[{status}] {label}: {actual!r}" + ("" if actual == expected else f" != {expected!r}"))
    assert actual == expected, label


def main() -> int:
    # --- country normalisation ------------------------------------------
    check("US long form", filters.normalise_country("United States"), "USA")
    check("UK long form", filters.normalise_country("United Kingdom"), "UK")
    check("USA alias", filters.normalise_country("USA"), "USA")
    check("UK alias", filters.normalise_country("UK"), "UK")
    check("England->UK", filters.normalise_country("England"), "UK")
    check("Scotland->UK", filters.normalise_country("Scotland"), "UK")
    check("Romania->OTHER", filters.normalise_country("Romania"), "OTHER")
    check("Australia->OTHER", filters.normalise_country("Australia"), "OTHER")
    check("empty->UNKNOWN", filters.normalise_country(""), "UNKNOWN")
    check("whitespace->UNKNOWN", filters.normalise_country("   "), "UNKNOWN")
    check("None->UNKNOWN", filters.normalise_country(None), "UNKNOWN")  # type: ignore[arg-type]
    check("case-insensitive", filters.normalise_country("united states"), "USA")

    # --- lead decision ---------------------------------------------------
    check("USA no site => lead", filters.decide("USA", ""), (1, ""))
    check("UK no site => lead", filters.decide("UK", ""), (1, ""))
    check("USA with site => still saved as lead", filters.decide("USA", "https://x.com/a"), (1, ""))
    check("OTHER no site => skip", filters.decide("OTHER", ""), (0, "country=OTHER"))
    check("UNKNOWN no site => skip", filters.decide("UNKNOWN", ""), (0, "country=UNKNOWN"))
    check(
        "OTHER + site => country reason only",
        filters.decide("OTHER", "https://a.com"),
        (0, "country=OTHER"),
    )
    check("whitespace site counts", filters.decide("USA", "   "), (1, ""))

    # --- apply() fills the record ---------------------------------------
    rec = {"country_raw": "United States", "listed_website": ""}
    filters.apply(rec)
    check("apply country", rec["country"], "USA")
    check("apply has_website 0", rec["has_website"], 0)
    check("apply is_lead", rec["is_lead"], 1)
    check("apply skip_reason", rec["skip_reason"], "")

    rec2 = {"country_raw": "United Kingdom", "listed_website": "https://me.com"}
    filters.apply(rec2)
    check("apply2 country", rec2["country"], "UK")
    check("apply2 has_website 1", rec2["has_website"], 1)
    check("apply2 website_url", rec2["website_url"], "https://me.com")
    check("apply2 is_lead", rec2["is_lead"], 1)
    check("apply2 skip_reason", rec2["skip_reason"], "")

    print("\nALL FILTER TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
