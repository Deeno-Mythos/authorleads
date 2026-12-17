"""Regression tests for bio website detection + domain regex.

Run:  python -m tests.test_parser
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads import parser  # noqa: E402
from authorleads import rust_scraper  # noqa: E402


def check(label: str, actual, expected) -> None:
    ok = actual == expected
    print(f"[{'ok ' if ok else 'FAIL'}] {label}: {actual!r}" + ("" if ok else f" != {expected!r}"))
    assert ok, label


def find_domain(text: str) -> str:
    for m in parser._DOMAIN_RE.finditer(text):
        return m.group(1)
    return ""


def main() -> int:
    # --- domain regex: the bug that was shipped and fixed -----------------
    check("two-part domain", find_domain("myrettarobens.com"), "myrettarobens.com")
    check("two-part with www", find_domain("visit www.mysite.co.uk now"), "www.mysite.co.uk")
    check("three-part domain", find_domain("see blog.example.com"), "blog.example.com")
    check("bare tld not matched", find_domain("com"), "")
    check("single label not matched", find_domain("myretta"), "")
    check("version number not a domain", find_domain("version 1.2 released"), "")
    # The lookbehind must reject the domain half of an email address: an
    # email is handled separately by phonemail, and must not double as a site.
    check("email domain not treated as site",
          find_domain("mail me at bob@example.com"), "")

    # --- _is_personal_host ------------------------------------------------
    check("allauthor microsite rejected",
          parser._is_personal_host("lloydlofthouse.allauthor.com"), False)
    check("bare allauthor rejected", parser._is_personal_host("allauthor.com"), False)
    check("media.allauthor rejected", parser._is_personal_host("media.allauthor.com"), False)
    check("facebook rejected", parser._is_personal_host("facebook.com"), False)
    check("amazon subdomain rejected", parser._is_personal_host("smile.amazon.com"), False)
    check("Amazon Canada rejected", parser._is_personal_host("amazon.ca"), False)
    check("Amazon Australia subdomain rejected", parser._is_personal_host("www.amazon.com.au"), False)
    check("real site accepted", parser._is_personal_host("myrettarobens.com"), True)
    check("real site www stripped", parser._is_personal_host("www.mysite.co.uk"), True)
    check("empty rejected", parser._is_personal_host(""), False)

    # --- _host ------------------------------------------------------------
    check("host strips scheme", parser._host("https://MySite.com/path"), "mysite.com")
    check("host strips www", parser._host("https://www.mysite.com/"), "mysite.com")
    check("host no scheme", parser._host("mysite.com"), "")

    # --- _clean -----------------------------------------------------------
    check("clean collapses ws", parser._clean("  Kath\nleen  Stone "), "Kath leen Stone")
    check("clean None", parser._clean(None), "")

    # --- social pattern matching -----------------------------------------
    for key, url in [
        ("facebook", "https://allauthor.com/fb/211004/"),
        ("x", "https://allauthor.com/tw/91166/"),
        ("instagram", "https://allauthor.com/insta/16056/"),
        ("linkedin", "https://allauthor.com/ln/211004/"),
    ]:
        check(f"social {key} matches", bool(parser._SOCIAL_PATTERNS[key].match(url)), True)

    # Real social sites must NOT match (rule 5: never store/resolve those).
    check("facebook.com does not match",
          bool(parser._SOCIAL_PATTERNS["facebook"].match("https://www.facebook.com/allauthorpage")), False)
    check("x.com does not match",
          bool(parser._SOCIAL_PATTERNS["x"].match("https://x.com/someone")), False)

    # --- name/country helpers on synthetic markup -------------------------
    html = """
    <html><body>
    <h1 class="product_title" itemprop="name">Jane Doe <i class="AuthorBadgeLarge"></i></h1>
    <ul class="profileinfo">
      <li>Country: <span itemprop='nationality'>United Kingdom</span></li>
      <li>Books: <span>3</span></li>
    </ul>
    <p>Contact Author on:<span>
      <a href="https://allauthor.com/fb/111/">Facebook</a>,
      <a href="https://allauthor.com/tw/111/">Twitter</a>
    </span></p>
    </body></html>
    """
    doc = rust_scraper.extract_dom(html, base_url="https://allauthor.com/author/janedoe/")
    check("name extracted", parser.extract_name(doc), "Jane Doe")
    check("country extracted", parser.extract_country(doc), "United Kingdom")
    check("no state/region inferred without location", parser.extract_state_region(doc, "United Kingdom"), "")
    labeled_location = rust_scraper.extract_dom("<ul><li>State: CA</li></ul>")
    address_location = rust_scraper.extract_dom("<address>Los Angeles, CA 90001</address>")
    check(
        "state from explicit address markup",
        parser.extract_state_region(address_location, "United States"),
        "California",
    )
    check(
        "state code from labeled location",
        parser.extract_state_region(labeled_location, "United States"),
        "California",
    )

    location_us_html = """
    <html><body>
    <div>BIOGRAPHY</div>
    <p class="author-desc">She lives in Virginia Beach, VA with her family.</p>
    <div class="page-menu">Books</div>
    </body></html>
    """
    location_us = rust_scraper.extract_dom(location_us_html)
    check(
        "US state from current residence",
        parser.extract_state_region(location_us, "United States", location_us_html),
        "Virginia",
    )
    overview_style_text = (
        "Author Abigail Aaronson is based in Georgia—she is an Atlanta native "
        "who still calls the city home."
    )
    check(
        "state from current residence on an author site",
        parser.extract_current_state_region(overview_style_text, "USA"),
        "Georgia",
    )
    check(
        "current city can identify its state when the text says home",
        parser.extract_current_state_region(
            "Abigail is an Atlanta native who still calls the city home.", "USA"
        ),
        "Georgia",
    )
    check(
        "historical state mention is not current residence",
        parser.extract_current_state_region(
            "She was born in Georgia and now lives in London.", "USA"
        ),
        "",
    )
    check(
        "current state is not inferred for unknown country",
        parser.extract_current_state_region("She is based in Georgia.", "UNKNOWN"),
        "",
    )
    location_record = parser.parse_profile(
        """
        <html><body>
        <h1 class="product_title">Test Author</h1>
        <ul><li>Country: <span itemprop='nationality'>United States</span></li></ul>
        <div>BIOGRAPHY</div>
        <p class="author-desc">She lives in Virginia Beach, VA with her family.</p>
        <div class="page-menu">Books</div>
        </body></html>
        """,
        "https://allauthor.com/author/test/",
    )
    check("state region included in parsed record", location_record["state_region"], "Virginia")
    structured_location = parser.parse_profile(
        """
        <html><body>
        <h1 class="product_title">Structured Author</h1>
        <ul><li>Country: <span itemprop='nationality'>United States</span></li></ul>
        <script type="application/ld+json">
        {"@type":"Person","address":{"@type":"PostalAddress","addressRegion":"CA"}}
        </script>
        </body></html>
        """,
        "https://allauthor.com/author/structured/",
    )
    check("JSON-LD address region extracted", structured_location["state_region"], "California")
    check(
        "JSON-LD address evidence method",
        json.loads(structured_location["field_evidence"])["state_region"]["checks"][0]["method"],
        "profile_json_ld_address",
    )
    check(
        "JSON-LD address country enables region extraction",
        parser.extract_structured_state_region(
            """<script type="application/ld+json">
            {"address":{"addressCountry":"US","addressRegion":"US-CA"}}
            </script>""",
            "",
        ),
        "California",
    )

    location_uk_html = """
    <html><body>
    <div>BIOGRAPHY</div>
    <p class="author-desc">He resides in Cardiff, Wales with his family.</p>
    <div class="page-menu">Books</div>
    </body></html>
    """
    location_uk = rust_scraper.extract_dom(location_uk_html)
    check(
        "UK constituent country from current residence",
        parser.extract_state_region(location_uk, "United Kingdom", location_uk_html),
        "Wales",
    )

    history_only_html = """
    <html><body>
    <div>BIOGRAPHY</div>
    <p class="author-desc">She was born in Texas and later moved abroad.</p>
    <div class="page-menu">Books</div>
    </body></html>
    """
    history_only = rust_scraper.extract_dom(history_only_html)
    check(
        "past location is not treated as current",
        parser.extract_state_region(history_only, "United States", history_only_html),
        "",
    )

    social = parser.extract_social(doc)
    check("social facebook", social["facebook"], "https://allauthor.com/fb/111/")
    check("social x", social["x"], "https://allauthor.com/tw/111/")
    check("social instagram empty", social["instagram"], "")

    # No labelled contact fields => no fabricated phone/email.
    rec = parser.parse_profile(html, "https://allauthor.com/author/janedoe/")
    check("no phone invented", rec["phone"], "")
    check("no email invented", rec["email"], "")
    check("no website invented", rec["listed_website"], "")
    check("handle parsed", rec["handle"], "janedoe")
    evidence = json.loads(rec["field_evidence"])
    check("website status not found", evidence["website_url"]["status"], "not_found")
    check("missing email records checked status", evidence["email"]["status"], "not_found")
    check("profile evidence includes source URL", evidence["email"]["checks"][0]["source_url"], "https://allauthor.com/author/janedoe/")

    contact_html = """
    <html><body>
    <h1 class="product_title">Contact Author</h1>
    <a href="mailto:writer@janedoe.net">Email</a>
    <p>Message me on WhatsApp at +1 (518) 760-5516.</p>
    </body></html>
    """
    contact_rec = parser.parse_profile(
        contact_html, "https://allauthor.com/author/contactauthor/"
    )
    check("mailto email extracted", contact_rec["email"], "writer@janedoe.net")
    check("WhatsApp phone extracted", contact_rec["phone"], "+15187605516")
    contact_evidence = json.loads(contact_rec["field_evidence"])
    check("email evidence records found", contact_evidence["email"]["status"], "found")
    check("phone evidence records found", contact_evidence["phone"]["status"], "found")
    check("email evidence identifies mailto", contact_evidence["email"]["checks"][0]["method"], "profile_mailto")

    # Explicit https:// URL in bio -> detected; bare publication list -> not detected.
    bio_html_url = """
    <html><body>
    <h1 class="product_title">Pat Adeff</h1>
    <div>BIOGRAPHY</div>
    <p>She loves coffee. https://www.patadeff.com</p>
    <div id="bookListingTab"></div>
    </body></html>
    """
    rec_url = parser.parse_profile(bio_html_url, "https://allauthor.com/author/patadeff/")
    check("explicit https bio url detected", rec_url["listed_website"], "https://www.patadeff.com")

    bio_html_pub = """
    <html><body>
    <h1 class="product_title">Kathleen Stone</h1>
    <div>BIOGRAPHY</div>
    <p>Her work has appeared in Apolloslyre.com, Trails.com, Livestrong.com.</p>
    <div id="bookListingTab"></div>
    </body></html>
    """
    rec_pub = parser.parse_profile(bio_html_pub, "https://allauthor.com/author/kstone/")
    check("bare publication credits not website", rec_pub["listed_website"], "")

    print("\nALL PARSER TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
