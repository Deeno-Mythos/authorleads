"""Tests for safe URL handling and local-LLM website verification."""
from __future__ import annotations

import socket
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from authorleads.config import Settings  # noqa: E402
from authorleads.website_search import (  # noqa: E402
    WebsiteVerificationError,
    validate_candidate_url,
    verify_candidate_website,
)


class FakeFetcher:
    def __init__(self, html: str):
        self.html = html
        self.requested_url = ""
        self.follow_redirects = True

    def fetch(self, url: str, **kwargs):
        self.requested_url = url
        self.follow_redirects = kwargs.get("follow_redirects", True)
        return SimpleNamespace(error=None, html=self.html, status=200)


def main() -> int:
    public_dns = [
        (socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_TCP, "", ("8.8.8.8", 443))
    ]
    with patch("authorleads.website_search.socket.getaddrinfo", return_value=public_dns):
        check_url = validate_candidate_url(" https://jane.example/about, ")
        assert check_url == "https://jane.example/about"

        page = """
        <html><head><title>Jane Doe | Author</title>
        <meta name="description" content="Official author website"></head>
        <body>Jane Doe writes novels and shares her books here.</body></html>
        """
        fetcher = FakeFetcher(page)
        with patch(
            "authorleads.website_search.llm.verify_website_candidate",
            return_value={
                "verified": True,
                "evidence": "Jane Doe writes novels and shares her books here.",
            },
        ) as verify:
            result = verify_candidate_website(
                "Jane Doe",
                "https://jane.example/about",
                fetcher,
                Settings(),
                identity_context={"Known book title": "The Quiet Harbor"},
            )
        assert result["verified"] is True
        assert result["url"] == "https://jane.example/about"
        assert fetcher.follow_redirects is False
        assert verify.call_args.args[0:2] == ("Jane Doe", "https://jane.example/about")
        assert verify.call_args.kwargs["identity_context"] == {
            "Known book title": "The Quiet Harbor"
        }

        with patch(
            "authorleads.website_search.llm.verify_website_candidate",
            return_value={"verified": True, "evidence": "Jane Doe lives in Georgia."},
        ):
            unsupported_claim = verify_candidate_website(
                "Jane Doe", "https://jane.example/about", fetcher, Settings()
            )
        assert unsupported_claim["verified"] is False
        assert "could not be matched" in unsupported_claim["evidence"]

    for rejected in (
        "ftp://jane.example",
        "https://user:pass@jane.example",
        "http://127.0.0.1/private",
        "http://localhost/",
        "https://facebook.com/jane",
        "https://jane.example:8080/",
    ):
        try:
            validate_candidate_url(rejected)
        except WebsiteVerificationError:
            pass
        else:
            raise AssertionError(f"unsafe or unsupported URL accepted: {rejected}")

    with patch(
        "authorleads.website_search.socket.getaddrinfo",
        return_value=[
            (socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_TCP, "", ("10.0.0.4", 443))
        ],
    ):
        try:
            validate_candidate_url("https://jane.example")
        except WebsiteVerificationError:
            pass
        else:
            raise AssertionError("private DNS result was accepted")

    print("ALL WEBSITE-VERIFICATION TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
