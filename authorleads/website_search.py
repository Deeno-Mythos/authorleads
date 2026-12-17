"""Validate and verify user-selected author websites."""
from __future__ import annotations

import ipaddress
import re
import socket
import unicodedata
from typing import Any
from urllib.parse import urlparse

from . import llm
from . import parser
from . import rust_scraper
from .config import Settings
from .fetcher import PoliteFetcher


def _words(text: str) -> list[str]:
    normalized = unicodedata.normalize("NFKD", text)
    ascii_text = normalized.encode("ascii", "ignore").decode("ascii").lower()
    return re.findall(r"[a-z0-9]+", ascii_text)


def _name_matches(name: str, text: str) -> bool:
    expected = _words(name)
    actual = _words(text)
    significant = [word for word in expected if len(word) > 1]
    if len(significant) >= 2:
        return all(word in actual for word in significant)

    # Initials are common in author names. Require the surname and the
    # initials together rather than accepting a surname-only match.
    initials = "".join(word for word in expected if len(word) == 1)
    surname = significant[0] if significant else ""
    compact_actual = "".join(actual)
    return bool(initials and surname and surname in actual and initials in compact_actual)


def _normalized_text(text: str) -> str:
    return " ".join((text or "").casefold().split())


class WebsiteVerificationError(RuntimeError):
    """The candidate site could not be safely fetched or verified."""


def validate_candidate_url(raw_url: str) -> str:
    """Allow only public HTTP(S) sites, never local or non-author services."""
    url = (raw_url or "").strip().rstrip(".,;)")
    parsed = urlparse(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise WebsiteVerificationError("Enter a full http:// or https:// website URL.")
    if parsed.username or parsed.password:
        raise WebsiteVerificationError("URLs containing credentials are not allowed.")
    try:
        port = parsed.port or (443 if parsed.scheme == "https" else 80)
    except ValueError as exc:
        raise WebsiteVerificationError("The website URL has an invalid port.") from exc
    if port not in (80, 443):
        raise WebsiteVerificationError("Only standard HTTP/HTTPS ports are allowed.")

    host = parsed.hostname.lower().rstrip(".")
    if (
        "." not in host
        or host.endswith((".localhost", ".local", ".internal"))
    ):
        raise WebsiteVerificationError("Local network hostnames are not allowed.")
    if not parser._is_personal_host(host):
        raise WebsiteVerificationError("That domain is a social, retail, or profile service, not a personal website.")

    try:
        resolved = [ipaddress.ip_address(host)]
    except ValueError:
        try:
            resolved = [
                ipaddress.ip_address(info[4][0])
                for info in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
            ]
        except (OSError, ValueError) as exc:
            raise WebsiteVerificationError(f"Could not resolve website host: {host}") from exc
    if not resolved or any(not address.is_global for address in resolved):
        raise WebsiteVerificationError("Local, private, or reserved network addresses are not allowed.")
    return url


def verify_candidate_website(
    author_name: str,
    raw_url: str,
    fetcher: PoliteFetcher,
    settings: Settings,
    identity_context: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Fetch a user-selected URL and verify it using the configured local LLM."""
    url = validate_candidate_url(raw_url)
    result = fetcher.fetch(url, use_cache=False, follow_redirects=False)
    if result.error:
        if result.status in range(300, 400):
            raise WebsiteVerificationError(
                "The site redirected. Paste its final URL from the browser address bar."
            )
        raise WebsiteVerificationError(f"Could not fetch website: {result.error}")
    if not result.html:
        raise WebsiteVerificationError("The website returned an empty page.")

    dom = rust_scraper.extract_dom(result.html, base_url=url)
    title = parser._clean(dom.get("title") or "")
    description = parser._clean(dom.get("description") or "")
    page_text = parser._clean(
        " ".join((title, description, dom.get("page_text") or ""))
    )[:5000]
    if not page_text:
        raise WebsiteVerificationError("The website has no readable text to verify.")
    if not _name_matches(author_name, page_text):
        return {
            "verified": False,
            "evidence": "The page does not clearly identify the author by name.",
        }

    verification = llm.verify_website_candidate(
        author_name,
        url,
        page_text,
        identity_context=identity_context,
        llm_url=settings.llm_url,
        model=settings.chat_model,
    )
    if verification.get("error"):
        raise WebsiteVerificationError(
            f"Local LLM verification failed: {verification['error']}"
        )
    evidence = str(verification.get("evidence") or "").strip()
    if verification.get("verified") and (
        not evidence or _normalized_text(evidence) not in _normalized_text(page_text)
    ):
        return {
            "verified": False,
            "evidence": "The model's cited text could not be matched to the fetched page.",
        }
    return {
        "verified": bool(verification.get("verified")),
        "evidence": evidence,
        "url": url,
    }
