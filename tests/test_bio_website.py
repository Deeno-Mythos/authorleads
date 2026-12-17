"""Regression tests for bio website detection: ownership cue vs publication list.

The failure this guards against:

    kstone  -> "Her work has appeared in ... Apolloslyre.com, Trails.com,
               Livestrong.com ..."   <- publications, NOT her site
    myretta -> "You can find her online at myrettarobens.com" <- her site

Run:  python -m tests.test_bio_website
"""
from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads import parser  # noqa: E402
from authorleads import rust_scraper  # noqa: E402


def check(label: str, actual, expected) -> None:
    ok = actual == expected
    print(f"[{'ok ' if ok else 'FAIL'}] {label}: {actual!r}" + ("" if ok else f" != {expected!r}"))
    assert ok, label


def site_from_bio(bio: str) -> tuple[str, str]:
    """Run the bio branch of extract_website against a synthetic biography."""
    html = f"""
    <html><body>
    <h1 class="product_title" itemprop="name">Test Author</h1>
    <ul><li>Country: <span itemprop='nationality'>United States</span></li></ul>
    <div>BIOGRAPHY</div>
    <p class="author-desc" itemprop="description">{bio}</p>
    <div class="page-menu">Books</div>
    </body></html>
    """
    doc = rust_scraper.extract_dom(html, base_url="https://allauthor.com/author/test/")
    return parser.extract_website(doc, html)


def main() -> int:
    # --- TRUE POSITIVES: genuine ownership phrasing -----------------------
    check(
        "online at (myretta real bio)",
        site_from_bio(
            "When Myretta is not in the Regency, she lives outside Boston. "
            "You can find her online at myrettarobens.com, @Myretta and "
            "facebook.com/myrettarobens Just Say Yes, her second novel."
        ),
        ("https://myrettarobens.com", "bio"),
    )
    check(
        "website at X",
        site_from_bio("Follow her work on her website at janedoe.com for updates."),
        ("https://janedoe.com", "bio"),
    )
    check(
        "her website is X",
        site_from_bio("Her website is janedoe.com and she blogs weekly."),
        ("https://janedoe.com", "bio"),
    )
    check(
        "my personal site",
        site_from_bio("You can read more on my personal site janedoe.com today."),
        ("https://janedoe.com", "bio"),
    )
    check(
        "find her at X",
        site_from_bio("Readers can find her at janedoe.com or at book signings."),
        ("https://janedoe.com", "bio"),
    )

    # --- FALSE POSITIVES that must be rejected ----------------------------
    check(
        "publication list (kstone real bio)",
        site_from_bio(
            "Her work has appeared in Doll World Magazine, Apolloslyre.com, "
            "The Lake County Journals, Trails.com; USA Today, Livestrong.com, "
            "Essortment, eHow, Answerbag, Examiner.com, Suite101 and YahooVoices."
        ),
        ("", ""),
    )
    check(
        "credits only, no cue",
        site_from_bio("Her stories ran in BigMagazine.com and OtherJournal.net."),
        ("", ""),
    )
    check(
        "no domain at all",
        site_from_bio("She lives in Ohio with two cats and writes at dawn."),
        ("", ""),
    )
    check(
        "social domain in bio is not a site",
        site_from_bio("You can find her online at facebook.com/janedoe."),
        ("", ""),
    )

    # --- external link branch still wins without a cue --------------------
    html_link = """
    <html><body>
    <h1 class="product_title" itemprop="name">Link Author</h1>
    <ul><li>Country: <span itemprop='nationality'>United States</span></li></ul>
    <a href="https://janedoe.com">janedoe.com</a>
    <div>BIOGRAPHY</div>
    <p class="author-desc">She writes thrillers.</p>
    <div class="page-menu">Books</div>
    </body></html>
    """
    doc = rust_scraper.extract_dom(html_link, base_url="https://allauthor.com/author/linkauthor/")
    check("outbound link detected", parser.extract_website(doc, html_link),
          ("https://janedoe.com", "link"))

    # Retain the author's AllAuthor microsite when no independent site exists.
    html_micro = """
    <html><body>
    <h1 class="product_title" itemprop="name">Micro Author</h1>
    <span class="author-tags"><a href="https://micro.allauthor.com"
       itemprop="url">micro.allauthor.com</a></span>
    <div>BIOGRAPHY</div>
    <p class="author-desc">She writes thrillers.</p>
    <div class="page-menu">Books</div>
    </body></html>
    """
    doc = rust_scraper.extract_dom(html_micro, base_url="https://allauthor.com/author/micro/")
    check(
        "allauthor microsite retained",
        parser.extract_website(doc, html_micro),
        ("https://micro.allauthor.com", "allauthor_microsite"),
    )

    microsite_html = """
    <html><body>
    <div class="info eight cols">
      <h3>Ways to reach Test Author</h3>
      <span><i class="fa fa-globe"></i>
        <a href="https://testauthor.com/" target="_blank">https://testauthor.com/</a>
      </span>
    </div>
    <div id="social_share">
      <a href="https://www.facebook.com/testauthor"><span>Facebook</span></a>
    </div>
    </body></html>
    """
    check(
        "external website extracted from microsite contact block",
        parser.extract_microsite_website(
            microsite_html, "https://testauthor.allauthor.com"
        ),
        "https://testauthor.com/",
    )

    print("\nALL BIO-WEBSITE TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
