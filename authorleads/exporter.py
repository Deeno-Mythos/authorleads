"""CSV and XLSX export.

Columns (in order, from `authorleads.schema.SPREADSHEET_COLUMNS`):
    Author Name, Book Title, Contact, Web_profiles, Country, Website URL,
    Source URL, Scraped At

CSV encoding is UTF-8 **with BOM** (`utf-8-sig`) so Excel opens it correctly.
XLSX writes a single sheet for the selected scope, with column widths and a
frozen header row (`A2`).
Missing fields are left empty -- never fabricated.
"""
from __future__ import annotations

import csv
import re
from pathlib import Path
from typing import Any, Iterable

from .schema import (
    COLUMN_LABELS,
    SPREADSHEET_COLUMNS,
    has_website_from_url,
    record_to_spreadsheet_row,
)

COLUMNS = COLUMN_LABELS

BOM = b"\xef\xbb\xbf"

# One or more line breaks, with any spaces or tabs around them.
_LINE_BREAK = re.compile(r"[ \t]*[\r\n]+[ \t]*")


def _one_line(value: str) -> str:
    """Keep a cell on one line so each record is one CSV line."""
    return _LINE_BREAK.sub(" | ", value).strip()


def _record_has_website(rec: dict[str, Any]) -> bool:
    if "has_website" in rec and rec["has_website"] is not None:
        return bool(rec["has_website"])
    site = rec.get("website_url") or rec.get("listed_website") or ""
    return has_website_from_url(str(site))


def filter_by_scope(
    records: Iterable[dict[str, Any]], scope: str = "all"
) -> list[dict[str, Any]]:
    """Filter records by export scope: 'all' | 'no_website' | 'has_website'."""
    items = list(records)
    if scope == "no_website":
        return [r for r in items if not _record_has_website(r)]
    if scope == "has_website":
        return [r for r in items if _record_has_website(r)]
    return items


def export_csv(
    records: Iterable[dict[str, Any]], path: Path, scope: str = "all"
) -> int:
    """Write leads to `path` as UTF-8-with-BOM CSV. Returns the row count."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)

    filtered = filter_by_scope(records, scope)
    rows = [
        [_one_line(str(cell)) for cell in record_to_spreadsheet_row(r)]
        for r in filtered
    ]

    # newline="" is required by csv on Windows to avoid blank lines.
    with open(path, "w", encoding="utf-8-sig", newline="") as fh:
        writer = csv.writer(fh, quoting=csv.QUOTE_MINIMAL)
        writer.writerow(COLUMNS)
        writer.writerows(rows)

    # Sanity-check the BOM landed (Excel's actual requirement).
    with open(path, "rb") as fh:
        head = fh.read(3)
    if head != BOM:  # pragma: no cover - would mean a broken encoding arg
        raw = path.read_bytes()
        path.write_bytes(BOM + raw)

    return len(rows)


def _write_sheet(ws: Any, rows: list[dict[str, Any]]) -> None:
    from openpyxl.styles import Font
    from openpyxl.utils import get_column_letter

    ws.append(COLUMNS)
    for cell in ws[1]:
        cell.font = Font(bold=True)
    ws.freeze_panes = "A2"

    for rec in rows:
        row = record_to_spreadsheet_row(rec)
        # Keep empty cells genuinely empty in Excel (None instead of "").
        ws.append([val if val != "" else None for val in row])

    for idx, col in enumerate(SPREADSHEET_COLUMNS, start=1):
        letter = get_column_letter(idx)
        ws.column_dimensions[letter].width = col["width"]


def export_xlsx(
    records: Iterable[dict[str, Any]], path: Path, scope: str = "all"
) -> int:
    """Write leads to `path` as .xlsx with frozen header and column widths.

    Returns the number of rows exported for the selected scope.
    """
    from openpyxl import Workbook

    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)

    all_rows = list(records)
    wb = Workbook()
    ws = wb.active
    ws.title = "Authors"
    selected_rows = filter_by_scope(all_rows, scope)
    _write_sheet(ws, selected_rows)
    count = len(selected_rows)

    wb.save(path)
    return count
