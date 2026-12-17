"""Unit tests for CSV and XLSX export: 10 columns, scopes, UTF-8 BOM,
single-sheet XLSX with frozen header and column widths.

Run:  python -m tests.test_exporter
"""
from __future__ import annotations

import csv
import sys
import tempfile
from pathlib import Path

from openpyxl import load_workbook

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads.exporter import BOM, COLUMNS, export_csv, export_xlsx  # noqa: E402


def check(label: str, actual, expected) -> None:
    status = "ok " if actual == expected else "FAIL"
    print(f"[{status}] {label}: {actual!r}" + ("" if actual == expected else f" != {expected!r}"))
    assert actual == expected, label


def main() -> int:
    expected_cols = [
        "Author Name",
        "Book Title",
        "Contact",
        "Web_profiles",
        "Country",
        "State / Region",
        "Website URL",
        "Site status",
        "Evidence",
        "Source URL",
        "Scraped At",
    ]
    check("column order", COLUMNS, expected_cols)

    records = [
        {
            "name": "Kathleen Stone",
            "book_title": "Mystery in the Mist",
            "phone": "",              # absent -> empty, never invented
            "email": "",
            "facebook": "https://allauthor.com/fb/196827/",
            "instagram": "https://allauthor.com/insta/196827/",
            "x": "https://allauthor.com/tw/196827/",
            "linkedin": "",
            "country": "USA",
            "state_region": "New Jersey",
            "has_website": 0,
            "website_url": "",
            "field_evidence": '{"email":{"status":"not_found","checks":[{"status":"not_found","source_url":"https://allauthor.com/author/kstone/","method":"profile_text","excerpt":"Email not listed"}]}}',
            "source_url": "https://allauthor.com/author/kstone/",
            "scraped_at": "2026-12-08T22:00:00+00:00",
        },
        {
            "name": "Derek R. King",
            "book_title": None,       # None must become empty, not "None"
            "phone": "+442079460958",
            "email": "derek@example.co.uk",
            "facebook": "https://allauthor.com/fb/91166/",
            "instagram": "",
            "x": "https://allauthor.com/tw/91166/",
            "linkedin": "https://allauthor.com/ln/91166/",
            "country": "UK",
            "state_region": "Wales",
            "has_website": 1,
            "website_url": "https://derekking.co.uk",
            "source_url": "https://allauthor.com/author/drk/",
            "scraped_at": "2026-12-08T22:00:01+00:00",
        },
        # Missing keys entirely must also render as empty.
        {"country": "USA", "name": "No Socials", "source_url": "https://allauthor.com/author/x/"},
    ]

    with tempfile.TemporaryDirectory() as td:
        csv_path = Path(td) / "out.csv"
        count = export_csv(records, csv_path)
        check("csv row count", count, 3)

        raw = csv_path.read_bytes()
        check("starts with UTF-8 BOM", raw[:3], BOM)

        text = raw.decode("utf-8-sig")
        rows = list(csv.reader(text.splitlines()))
        check("csv header", rows[0], expected_cols)
        check("csv data rows", len(rows), 4)

        # Row 1: contact empty (no phone/email), web_profiles has fb/ig/x.
        check("r1 book_title", rows[1][1], "Mystery in the Mist")
        check("r1 contact empty", rows[1][2], "")
        check(
            "r1 web_profiles",
            rows[1][3],
            "https://allauthor.com/fb/196827/ | https://allauthor.com/insta/196827/ | https://allauthor.com/tw/196827/",
        )
        check("r1 state region", rows[1][5], "New Jersey")
        check("r1 website url empty", rows[1][6], "")
        check("r1 evidence contains source URL", "https://allauthor.com/author/kstone/" in rows[1][8], True)

        # Row 2: phone wins over email in Contact; None book_title -> ''.
        check("r2 book_title None->''", rows[2][1], "")
        check("r2 phone wins contact", rows[2][2], "+442079460958")
        check(
            "r2 web_profiles",
            rows[2][3],
            "https://allauthor.com/fb/91166/ | https://allauthor.com/tw/91166/ | https://allauthor.com/ln/91166/",
        )
        check("r2 state region", rows[2][5], "Wales")
        check("r2 website url", rows[2][6], "https://derekking.co.uk")

        # Row 3: missing keys -> empty strings.
        check("r3 has 11 cols", len(rows[3]), 11)
        check("r3 contact empty", rows[3][2], "")
        check("r3 evidence marks fields not checked", "email: not_checked" in rows[3][8], True)
        check("r3 scraped_at empty", rows[3][10], "")

        # Scoped CSV exports.
        no_site_csv = Path(td) / "no_site.csv"
        check("csv no_website count", export_csv(records, no_site_csv, scope="no_website"), 2)
        has_site_csv = Path(td) / "has_site.csv"
        check("csv has_website count", export_csv(records, has_site_csv, scope="has_website"), 1)

        # XLSX export checks: one sheet with no website-status grouping.
        xlsx_path = Path(td) / "out.xlsx"
        xcount = export_xlsx(records, xlsx_path, scope="all")
        check("xlsx row count", xcount, 3)
        wb = load_workbook(xlsx_path)
        check("xlsx sheet names", wb.sheetnames, ["Authors"])

        for sheet_name in wb.sheetnames:
            ws = wb[sheet_name]
            check(f"{sheet_name} freeze_panes", ws.freeze_panes, "A2")
            check(f"{sheet_name} header", [c.value for c in ws[1]], expected_cols)
            check(f"{sheet_name} col A width set", (ws.column_dimensions["A"].width or 0) > 0, True)

        check("author row count", wb["Authors"].max_row, 4)  # header + 3
        check("r1 empty contact is None", wb["Authors"].cell(2, 3).value, None)
        check("r1 state region exported", wb["Authors"].cell(2, 6).value, "New Jersey")
        check("r1 evidence exported", "Email not listed" in wb["Authors"].cell(2, 9).value, True)
        check("r2 state region exported", wb["Authors"].cell(3, 6).value, "Wales")
        check("r2 empty book is None", wb["Authors"].cell(3, 2).value, None)

    print("\nALL EXPORTER TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
