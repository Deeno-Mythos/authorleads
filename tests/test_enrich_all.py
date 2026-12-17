"""Regression coverage for enriching stored authors without resetting data."""
from __future__ import annotations

import json
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads.config import Settings  # noqa: E402
from authorleads.control import Controller  # noqa: E402
from authorleads.db import Store  # noqa: E402
from authorleads.events import NullEmitter  # noqa: E402
from authorleads.fetcher import FetchResult  # noqa: E402
from authorleads.parser import parse_profile  # noqa: E402
from authorleads.sidecar import Sidecar  # noqa: E402


class CapturingEmitter:
    def __init__(self) -> None:
        self.events: list[tuple[str, dict]] = []

    def emit(self, event: str, **payload) -> None:
        self.events.append((event, payload))


def main() -> int:
    with tempfile.TemporaryDirectory() as temp_dir:
        settings = Settings(data_dir=Path(temp_dir), delay=0, browser_fallback=False)
        settings.ensure_dirs()
        store = Store(settings.db_path)
        controller = Controller()

        cached_url = "https://allauthor.com/author/cached/"
        cached_html = """
        <html><body>
        <h1 class="product_title">Cached Author</h1>
        <ul><li>Country: <span itemprop="nationality">United States</span></li></ul>
        <a href="https://cached-author-site.com">Website</a>
        <script type="application/ld+json">
        {"@type":"Person","address":{"@type":"PostalAddress","addressRegion":"CA"}}
        </script>
        </body></html>
        """
        manual_record = parse_profile(cached_html, cached_url)
        manual_record["email"] = "manual@example.net"
        manual_record["state_region"] = ""
        manual_record["edited_fields"] = json.dumps(["email"])
        manual_record.update(
            scraped_at="2026-01-01T00:00:00+00:00",
            http_status=200,
            is_lead=0,
            skip_reason="",
        )
        store.save_author(manual_record)

        uncached_url = "https://allauthor.com/author/uncached/"
        uncached_record = parse_profile(
            '<html><body><h1 class="product_title">Uncached Author</h1></body></html>',
            uncached_url,
        )
        uncached_record.update(
            scraped_at="2026-01-01T00:00:01+00:00",
            http_status=200,
            is_lead=0,
            skip_reason="",
        )
        store.save_author(uncached_record)

        class FakeFetcher:
            def __init__(self, _settings, _controller) -> None:
                pass

            def read_cache(self, url: str) -> str | None:
                return cached_html if url == cached_url else None

            def fetch(self, url: str, **_kwargs) -> FetchResult:
                html = """
                <html><body>
                <script type="application/ld+json">
                {"@type":"Person","email":"site@example.org","telephone":"+1-212-555-0199"}
                </script>
                </body></html>
                """
                return FetchResult(url=url, html=html, status=200, from_cache=False, attempts=1)

        sidecar = Sidecar.__new__(Sidecar)
        sidecar.settings = settings
        sidecar.store = store
        sidecar.controller = controller
        sidecar.out = CapturingEmitter()

        with patch("authorleads.fetcher.PoliteFetcher", FakeFetcher):
            result = sidecar._cmd_enrich({"all_authors": True})
        saved_manual = store.get_author(cached_url)
        total_rows = len(store.all_authors(limit=10))
        store.close()
        assert saved_manual is not None
        assert result["checked"] == 2
        assert result["enriched"] >= 1
        assert result["profile_cache_misses"] == 1
        assert saved_manual["email"] == "manual@example.net"
        assert saved_manual["state_region"] == "California"
        assert saved_manual["website_url"] == "https://cached-author-site.com"
        assert saved_manual["listed_website"] == "https://cached-author-site.com"
        assert saved_manual["phone"] == "+12125550199"
        assert total_rows == 2
        progress_events = [
            payload for event, payload in sidecar.out.events if event == "progress"
        ]
        assert progress_events[0]["current_phase"] == "Refreshing cached author profiles"
        assert any(
            payload["current_phase"] == "Starting contact checks"
            for payload in progress_events
        )

        controller.start()
        try:
            sidecar._cmd_enrich({"all_authors": True})
        except RuntimeError as exc:
            assert "cannot enrich while running" in str(exc)
        else:
            raise AssertionError("enrichment during a scrape was not rejected")
        controller.reset()

    print("ALL ENRICH-ALL TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
