"""Tests for shared schema, has_website rule, contact-selection logic,
book title parsing, SQLite migration, and manual-edit protection.

Run:  python -m tests.test_schema_and_db
"""
from __future__ import annotations

import sqlite3
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads import parser  # noqa: E402
from authorleads.db import Store  # noqa: E402
from authorleads.phonemail import extract_contacts_from_html  # noqa: E402
from authorleads.schema import (  # noqa: E402
    COLUMN_LABELS,
    SPREADSHEET_COLUMNS,
    format_web_profiles,
    has_website_from_url,
    select_contact,
    select_email_or_contact,
)


def check(label: str, actual, expected) -> None:
    ok = actual == expected
    print(f"[{'ok ' if ok else 'FAIL'}] {label}: {actual!r}" + ("" if ok else f" != {expected!r}"))
    assert ok, label


def main() -> int:
    # 1. Shared column order -------------------------------------------------
    check(
        "spreadsheet column labels",
        COLUMN_LABELS,
        [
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
        ],
    )
    check("11 columns", len(SPREADSHEET_COLUMNS), 11)

    # 2. has_website rule ----------------------------------------------------
    check("empty url -> False", has_website_from_url(""), False)
    check("whitespace url -> False", has_website_from_url("   "), False)
    check("None url -> False", has_website_from_url(None), False)
    check("non-empty url -> True", has_website_from_url("https://author.com"), True)
    # 2b. Unified Contact (phone > email) and Web_profiles -----------------
    check("phone wins contact", select_contact({"phone": "+12125550199", "email": "a@b.com"}), "+12125550199")
    check("email fallback contact", select_contact({"phone": "", "email": "a@b.com"}), "a@b.com")
    check("empty contact", select_contact({}), "")
    check(
        "web_profiles joins socials",
        format_web_profiles({"facebook": "fb", "instagram": "ig", "x": "", "linkedin": "li"}),
        "fb | ig | li",
    )

    # 3. Contact-selection priority: email > facebook > instagram > x > linkedin
    check(
        "email beats all socials",
        select_email_or_contact({
            "email": "a@b.com",
            "facebook": "https://allauthor.com/fb/1/",
            "instagram": "https://allauthor.com/insta/1/",
            "x": "https://allauthor.com/tw/1/",
            "linkedin": "https://allauthor.com/ln/1/",
        }),
        "a@b.com",
    )
    check(
        "facebook beats instagram/x/linkedin",
        select_email_or_contact({
            "email": "",
            "facebook": "https://allauthor.com/fb/1/",
            "instagram": "https://allauthor.com/insta/1/",
            "x": "https://allauthor.com/tw/1/",
            "linkedin": "https://allauthor.com/ln/1/",
        }),
        "https://allauthor.com/fb/1/",
    )
    check(
        "instagram beats x/linkedin",
        select_email_or_contact({
            "email": "",
            "facebook": "",
            "instagram": "https://allauthor.com/insta/1/",
            "x": "https://allauthor.com/tw/1/",
            "linkedin": "https://allauthor.com/ln/1/",
        }),
        "https://allauthor.com/insta/1/",
    )
    check(
        "x beats linkedin",
        select_email_or_contact({
            "x": "https://allauthor.com/tw/1/",
            "linkedin": "https://allauthor.com/ln/1/",
        }),
        "https://allauthor.com/tw/1/",
    )
    check(
        "linkedin when only linkedin present",
        select_email_or_contact({"linkedin": "https://allauthor.com/ln/1/"}),
        "https://allauthor.com/ln/1/",
    )
    check("empty when none present", select_email_or_contact({}), "")
    check("whitespace treated as empty", select_email_or_contact({"email": "   ", "facebook": ""}), "")

    # 3b. Personal website HTML contact extraction (mailto:/tel:/labelled) -
    html_contact = """
    <html><body>
      <a href="mailto:hello@author-site.com">Email me</a>
      <a href="tel:+12125550199">Call</a>
    </body></html>
    """
    cres = extract_contacts_from_html(html_contact, "Email me Call")
    check("mailto extracted", cres.email, "hello@author-site.com")
    check("tel normalized E.164", cres.phone, "+12125550199")
    check("mailto source retained", cres.email_source, "mailto")
    obfuscated = extract_contacts_from_html(
        "<html><body>Contact: author [at] writersite [dot] net</body></html>",
        "Contact: author [at] writersite [dot] net",
    )
    check("obfuscated email decoded", obfuscated.email, "author@writersite.net")
    check("obfuscated email source retained", obfuscated.email_source, "obfuscated_text")
    structured = extract_contacts_from_html(
        """<script type="application/ld+json">
        {"@type":"Person","email":"writer@writersite.org","telephone":"+1-212-555-0199"}
        </script>""",
        "",
    )
    check("JSON-LD email extracted", structured.email, "writer@writersite.org")
    check("JSON-LD email source retained", structured.email_source, "json_ld")
    check("JSON-LD phone extracted", structured.phone, "+12125550199")
    check("JSON-LD phone source retained", structured.phone_source, "json_ld")

    # 4. Book title extraction + needs_book_lookup + has_website -------------
    html_with_book = """
    <html><body>
    <h1 class="product_title" itemprop="name">Alice Writer</h1>
    <ul class="profileinfo"><li>Country: <span itemprop='nationality'>United States</span></li></ul>
    <div id="bookListingTab">
      <table id="bookDirectoryTbl"><tbody>
        <tr><td><div class="book-detail-main"><strong class="bookname"><a href="https://allauthor.com/book/1/first-book/">First Book: A Novel</a></strong></div></td></tr>
        <tr><td><div class="book-detail-main"><strong class="bookname"><a href="https://allauthor.com/book/2/second/">Second Book</a></strong></div></td></tr>
      </tbody></table>
    </div>
    </body></html>
    """
    rec1 = parser.parse_profile(html_with_book, "https://allauthor.com/author/alice/")
    check("first book extracted", rec1["book_title"], "First Book: A Novel")
    check("needs_book_lookup is 0", rec1["needs_book_lookup"], 0)
    check("has_website is 0", rec1["has_website"], 0)

    html_no_book = """
    <html><body>
    <h1 class="product_title" itemprop="name">Bob Writer</h1>
    <ul class="profileinfo"><li>Country: <span itemprop='nationality'>United Kingdom</span></li></ul>
    <a href="https://bobwriter.co.uk">My Website</a>
    <div id="bookListingTab"></div>
    </body></html>
    """
    rec2 = parser.parse_profile(html_no_book, "https://allauthor.com/author/bob/")
    check("missing book empty", rec2["book_title"], "")
    check("needs_book_lookup is 1", rec2["needs_book_lookup"], 1)
    check("has_website is 1", rec2["has_website"], 1)
    check("website_url saved", rec2["website_url"], "https://bobwriter.co.uk")

    # 5. Migration on legacy SQLite DB (preserves existing data) -------------
    with tempfile.TemporaryDirectory() as td:
        db_path = Path(td) / "legacy.sqlite3"
        conn = sqlite3.connect(str(db_path))
        conn.executescript("""
            CREATE TABLE authors (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source_url TEXT NOT NULL UNIQUE,
                handle TEXT,
                name TEXT,
                country_raw TEXT,
                country TEXT,
                phone TEXT NOT NULL DEFAULT '',
                email TEXT NOT NULL DEFAULT '',
                facebook TEXT NOT NULL DEFAULT '',
                instagram TEXT NOT NULL DEFAULT '',
                x TEXT NOT NULL DEFAULT '',
                linkedin TEXT NOT NULL DEFAULT '',
                listed_website TEXT NOT NULL DEFAULT '',
                website_source TEXT NOT NULL DEFAULT '',
                notes TEXT NOT NULL DEFAULT '',
                scraped_at TEXT,
                http_status INTEGER,
                is_lead INTEGER NOT NULL DEFAULT 0,
                skip_reason TEXT
            );
            INSERT INTO authors (source_url, handle, name, country, facebook, is_lead, skip_reason)
            VALUES ('https://allauthor.com/author/legacy/', 'legacy', 'Legacy Author', 'USA', 'https://allauthor.com/fb/99/', 1, '');
            INSERT INTO authors (source_url, handle, name, country, listed_website, is_lead, skip_reason)
            VALUES ('https://allauthor.com/author/skipped/', 'skipped', 'Skipped Author', 'UK', 'https://skipped.co.uk', 0, 'has_website');
        """)
        conn.commit()
        conn.close()

        with Store(db_path) as store:
            rows = store.leads()
            check("legacy lead preserved", len(rows), 1)
            check("legacy email_or_contact backfilled", rows[0]["email_or_contact"], "https://allauthor.com/fb/99/")
            check("legacy needs_book_lookup set", rows[0]["needs_book_lookup"], 1)
            check("legacy review_status default", rows[0]["review_status"], "pending")
            check(
                "legacy evidence is explicitly not checked",
                __import__("json").loads(rows[0]["field_evidence"])["email"]["status"],
                "not_checked",
            )
            check("legacy has_website 0", rows[0]["has_website"], 0)
            check("needs_rescrape True for old skipped", store.needs_rescrape("https://allauthor.com/author/skipped/"), True)
            check("needs_rescrape True while book title missing", store.needs_rescrape("https://allauthor.com/author/legacy/"), True)
            check("stats reports legacy_skipped_website", store.stats()["legacy_skipped_website"], 1)

            # 6. Inline edit + manual Website Status flip protection ---------
            updated = store.update_author(
                "https://allauthor.com/author/legacy/",
                {"book_title": "Manual Book Title", "review_status": "done", "has_website": 1},
            )
            assert updated is not None
            check("manual book_title saved", updated["book_title"], "Manual Book Title")
            check("needs_book_lookup cleared", updated["needs_book_lookup"], 0)
            check("needs_rescrape False once book title present", store.needs_rescrape("https://allauthor.com/author/legacy/"), False)
            check("review_status updated", updated["review_status"], "done")
            check("has_website flipped to 1", updated["has_website"], 1)
            manual_contact = store.update_author(
                "https://allauthor.com/author/legacy/",
                {"contact": "manual@example.com"},
            )
            assert manual_contact is not None
            contact_evidence = __import__("json").loads(manual_contact["field_evidence"])
            check("manual contact has evidence status", contact_evidence["contact"]["status"], "found")
            check("manual contact evidence has manual method", contact_evidence["contact"]["checks"][-1]["method"], "manual")

            # Simulate a re-scrape with empty book_title, pending status, and has_website=0.
            store.save_author({
                "source_url": "https://allauthor.com/author/legacy/",
                "handle": "legacy",
                "name": "Legacy Author",
                "country_raw": "United States",
                "country": "USA",
                "phone": "",
                "email": "",
                "facebook": "https://allauthor.com/fb/99/",
                "instagram": "",
                "x": "",
                "linkedin": "",
                "listed_website": "",
                "website_source": "",
                "website_url": "",
                "has_website": 0,
                "book_title": "",
                "email_or_contact": "https://allauthor.com/fb/99/",
                "needs_book_lookup": 1,
                "review_status": "pending",
                "notes": "",
                "scraped_at": "2026-12-08T23:00:00+00:00",
                "http_status": 200,
                "is_lead": 1,
                "skip_reason": "",
            })
            after = store.leads()[0]
            check("manual book_title survived re-scrape", after["book_title"], "Manual Book Title")
            check("needs_book_lookup stayed 0", after["needs_book_lookup"], 0)
            check("manual review_status survived re-scrape", after["review_status"], "done")
            check("manual has_website survived re-scrape", after["has_website"], 1)
            check(
                "manual contact evidence survived re-scrape",
                __import__("json").loads(after["field_evidence"])["contact"]["checks"][-1]["method"],
                "manual",
            )

            # A manually supplied URL is marked verified and protected.
            store.save_verified_website(
                "https://allauthor.com/author/legacy/", "https://example.org"
            )
            discovered = store.get_author("https://allauthor.com/author/legacy/")
            check("verified website URL saved", discovered["website_url"], "https://example.org")
            check("verified website source saved", discovered["website_source"], "llm_verified")
            check("verified website status saved", discovered["has_website"], 1)
            check("verified URL is protected", "website_url" in store._parse_edited_fields(discovered["edited_fields"]), True)
            check(
                "verified website evidence recorded",
                __import__("json").loads(discovered["field_evidence"])["website_url"]["checks"][-1]["method"],
                "llm_verified",
            )

    print("\nALL SCHEMA & DB TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
