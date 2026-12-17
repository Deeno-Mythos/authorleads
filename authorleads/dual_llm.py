"""Dual LFM2 model layer: System 1 triage+extraction, System 2 escalation+synthesis.

Both models are served by a *single* llama.cpp server in router mode and are
addressed by name through its OpenAI-compatible endpoint
(``{llm_url}/v1/chat/completions``):

  * System 1 — ``settings.lfm_model_system1`` (LFM2.5-350M, Q8_0): one call
    that classifies the page and extracts the strict lead JSON.
  * System 2 — ``settings.lfm_model_system2`` (LFM2.5-1.2B-Instruct, Q4_K_M):
    picks the next URL to follow and later merges the extracted records.

Hard rule (mirrors the rest of the pipeline): a model may only return a value
that is *explicitly present* in the supplied page text. Anything absent is
returned as an empty string by the grammar and normalised to ``None`` here —
never guessed, never inferred.

The Qwen3.5-0.8B comparison hook at the bottom of this file is evaluation-only
and never runs inside the main pipeline.
"""
from __future__ import annotations

import json
import logging
import urllib.error
import urllib.request
from typing import Any, Iterable

log = logging.getLogger("authorleads.dual_llm")

# Strings a small model may emit to mean "no value present".
_NULLISH = frozenset(
    {"", "null", "none", "n/a", "na", "nil", "undefined", "-", "--", "unknown"}
)

# ---------------------------------------------------------------------------
# Prompt constants
# ---------------------------------------------------------------------------

SYSTEM1_PROMPT = (
    "You are a strict information extraction engine for a lead-generation "
    "crawler working on AllAuthor author profile pages.\n"
    "You are given the clean Markdown text of ONE web page.\n"
    "\n"
    "Do two things in a single answer:\n"
    "1. CLASSIFY: decide whether the page is an author profile page. An author "
    "profile page is a page about one specific author (their biography, books, "
    "or contact details). A book listing, a search result page, a shop, a blog "
    "post or an error page is NOT an author profile.\n"
    "2. EXTRACT exactly these fields:\n"
    "   author_name      - the author's full name, as written.\n"
    "   country          - the author's country, as written on the page.\n"
    "   state            - the author's US state or UK region, as written.\n"
    "   personal_website - a link to the author's OWN website (not social "
    "media, not a retailer, not a review site).\n"
    "   contact_page_url - a link to a contact page on the author's OWN site "
    "(never a social profile).\n"
    "   social_links     - every social profile link (facebook, instagram, x / "
    "twitter, linkedin, tiktok, youtube) found on the page.\n"
    "\n"
    "The page text may end with a \"LINKS ON THIS PAGE:\" list. Every URL in "
    "that list is present on the page and is the best source for "
    "personal_website, contact_page_url and social_links. Lines marked "
    "\"social:\" are the author's own social profiles; use only those for "
    "social_links.\n"
    "\n"
    "RULES (mandatory):\n"
    "- Use ONLY text that literally appears in the provided page. Copy values "
    "verbatim.\n"
    "- If a value is not explicitly present, return an EMPTY STRING for it. "
    "Never guess, infer, expand, or invent emails, states, names or URLs.\n"
    "- Never turn a navigation link, a footer link or another author's link into "
    "this author's website.\n"
    "- Set confidence to \"low\" when the page is only partly readable, "
    "ambiguous, or you are unsure of the classification; otherwise \"high\".\n"
    "- Output JSON only. No prose, no explanation, no markdown fences."
)

SYSTEM1_SCHEMA: dict[str, Any] = {
    "type": "json_schema",
    "json_schema": {
        "name": "author_profile_extraction",
        "strict": True,
        "schema": {
            "type": "object",
            "properties": {
                "is_author_profile": {"type": "boolean"},
                "confidence": {"type": "string", "enum": ["high", "low"]},
                "author_name": {"type": "string"},
                "country": {"type": "string"},
                "state": {"type": "string"},
                "personal_website": {"type": "string"},
                "contact_page_url": {"type": "string"},
                "social_links": {"type": "array", "items": {"type": "string"}},
            },
            "required": [
                "is_author_profile",
                "confidence",
                "author_name",
                "country",
                "state",
                "personal_website",
                "contact_page_url",
                "social_links",
            ],
            "additionalProperties": False,
        },
    },
}

SYSTEM2_ESCALATION_PROMPT = (
    "You are a navigation planner for a lead-generation crawler that finds "
    "authors' OWN websites.\n"
    "You are given the clean Markdown text of one AllAuthor page plus the "
    "fields already extracted from it, some of which are still missing.\n"
    "\n"
    "Choose the SINGLE best URL to visit next to fill the missing fields. "
    "Prefer, in order: the author's own external website, the author's contact "
    "page on that external site, then an about or biography page.\n"
    "\n"
    "The page text may end with a \"LINKS ON THIS PAGE:\" list; a URL taken "
    "from that list is present on the page.\n"
    "\n"
    "RULES:\n"
    "- The next URL MUST be on a host OTHER than allauthor.com. Never return a "
    "URL on any AllAuthor domain — allauthor.com, allauthor.net, or any "
    "subdomain of either, such as <handle>.allauthor.com. Those are "
    "auto-generated placeholder pages, not the author's real site.\n"
    "- Return a URL only if it literally appears in the provided page text "
    "(copy it exactly).\n"
    "- Never invent or construct a URL. Never return a social media, Amazon, "
    "Goodreads, BookBub or other retailer/review URL.\n"
    "- If the page contains no off-allauthor URL worth visiting, return an "
    "empty string for next_url.\n"
    "- Output JSON only: {\"next_url\": string, \"reason\": string}."
)

SYSTEM2_ESCALATION_SCHEMA: dict[str, Any] = {
    "type": "json_schema",
    "json_schema": {
        "name": "next_url_choice",
        "strict": True,
        "schema": {
            "type": "object",
            "properties": {
                "next_url": {"type": "string"},
                "reason": {"type": "string"},
            },
            "required": ["next_url", "reason"],
            "additionalProperties": False,
        },
    },
}

SYSTEM2_SYNTHESIS_PROMPT = (
    "You merge extracted author lead records into ONE final record.\n"
    "You are given one or more JSON objects extracted from different pages "
    "about the SAME author (the profile page and, optionally, a followed "
    "contact or personal website page).\n"
    "\n"
    "Merge them into a single record using the same fields:\n"
    "author_name, country, state, personal_website, contact_page_url, "
    "social_links.\n"
    "\n"
    "RULES (mandatory):\n"
    "- Keep a value only when it is present in one of the provided records. "
    "Drop any value that no record supplies.\n"
    "- Prefer the more specific / more complete value when two records "
    "disagree; union the social_links.\n"
    "- Use an EMPTY STRING for any field that no source supports. Never guess, "
    "infer or invent.\n"
    "- Output JSON only with exactly these six fields. No prose."
)

SYSTEM2_SYNTHESIS_SCHEMA: dict[str, Any] = {
    "type": "json_schema",
    "json_schema": {
        "name": "lead_synthesis",
        "strict": True,
        "schema": {
            "type": "object",
            "properties": {
                "author_name": {"type": "string"},
                "country": {"type": "string"},
                "state": {"type": "string"},
                "personal_website": {"type": "string"},
                "contact_page_url": {"type": "string"},
                "social_links": {"type": "array", "items": {"type": "string"}},
            },
            "required": [
                "author_name",
                "country",
                "state",
                "personal_website",
                "contact_page_url",
                "social_links",
            ],
            "additionalProperties": False,
        },
    },
}

# The six lead fields, in output order.
LEAD_FIELDS: tuple[str, ...] = (
    "author_name",
    "country",
    "state",
    "personal_website",
    "contact_page_url",
    "social_links",
)

# Content is trimmed to keep System 1/2 inside the router's context window.
# Measured on LFM2.5-350M: the ~400-token System 1 prompt plus 1300 chars of
# URL-dense Markdown is ~1240 tokens, which does NOT fit a 1024-token context
# (observed: "request (1242 tokens) exceeds the available context size"). The
# sidecar therefore launches the router with `-c 2048`; at ~0.65 tokens/char a
# 1800-char window plus a 192-token reply stays well inside it.
SYSTEM1_MAX_CHARS = 1800
SYSTEM2_MAX_CHARS = 1800

# Heading the fetch layer uses when it has to derive text from cached HTML:
# that path has no Markdown, hence no hrefs, so it appends the page's links
# verbatim. The trim below keeps this block whole (see `trim_for_llm`).
LINKS_HEADING = "LINKS ON THIS PAGE:"


# ---------------------------------------------------------------------------
# HTTP client
# ---------------------------------------------------------------------------

def _completions_url(base_url: str) -> str:
    url = (base_url or "http://127.0.0.1:8080").strip().rstrip("/")
    if url.endswith("/v1/chat/completions"):
        return url
    if url.endswith("/v1"):
        return f"{url}/chat/completions"
    return f"{url}/v1/chat/completions"


def _models_url(base_url: str) -> str:
    url = (base_url or "http://127.0.0.1:8080").strip().rstrip("/")
    if url.endswith("/v1"):
        return f"{url}/models"
    return f"{url}/v1/models"


def served_models(base_url: str, timeout: float = 2.0) -> list[str]:
    """Model ids the server at `base_url` currently advertises ([] if down)."""
    try:
        with urllib.request.urlopen(_models_url(base_url), timeout=timeout) as resp:
            payload = json.loads(resp.read().decode("utf-8", "replace"))
    except (urllib.error.URLError, ValueError, OSError, TimeoutError):
        return []
    return [str(m.get("id") or "") for m in (payload.get("data") or [])]


def router_ready(base_url: str, system1: str, system2: str) -> bool:
    """True when one llama.cpp router serves BOTH LFM2 models.

    A plain single-model server (e.g. the old Qwen launch) exposes only one id,
    so this is what tells the app apart from a stale server on port 8080.
    """
    served = served_models(base_url)
    return all(
        any(name in model_id for model_id in served)
        for name in (system1, system2)
    )


def _chat(
    *,
    base_url: str,
    model: str,
    system: str,
    user: str,
    schema: dict[str, Any],
    max_tokens: int,
    timeout: float,
    extra_body: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """POST one schema-constrained chat completion; return the parsed JSON."""
    payload = {
        "model": model,
        "temperature": 0,
        "max_tokens": max_tokens,
        "response_format": schema,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    }
    if extra_body:
        payload.update(extra_body)
    req = urllib.request.Request(
        _completions_url(base_url),
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = json.loads(resp.read().decode("utf-8", "replace"))
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")[:300]
        raise ValueError(f"HTTP {exc.code}: {detail}") from exc
    content = body["choices"][0]["message"]["content"] or ""
    return json.loads(content)


# ---------------------------------------------------------------------------
# Text helpers
# ---------------------------------------------------------------------------

def _strip_nav_lines(text: str) -> str:
    """Drop lines that are essentially a single Markdown link (nav/footer)."""
    kept: list[str] = []
    for line in text.splitlines():
        stripped = line.strip()
        # A lone Markdown link (nav/footer entry) — e.g. "- [Free Books](https://…)".
        if stripped.startswith(("- [", "* [", "[", "![", "| [")):
            inner = stripped.lstrip("-*| ").strip()
            if inner.startswith("[") or inner.startswith("!["):
                # Keep the line only if it carries other prose as well.
                if inner.endswith(")") and inner.count("](") == 1:
                    continue
        kept.append(line)
    cleaned = "\n".join(kept)
    while "\n\n\n" in cleaned:
        cleaned = cleaned.replace("\n\n\n", "\n\n")
    return cleaned.strip()


def trim_for_llm(text: str, max_chars: int) -> str:
    """Drop Markdown navigation link-lists, then cap the length.

    A 350M model has no room for a site's nav menu, so lines that are
    essentially a single Markdown link are removed before the remaining prose
    is truncated to `max_chars`.

    A trailing ``LINKS ON THIS PAGE:`` block is kept whole: on cached pages it
    is the only place the social and website URLs occur, so truncating it away
    would leave those fields permanently empty. The prose gets whatever room is
    left.
    """
    if not text:
        return ""
    body, sep, links = text.partition(LINKS_HEADING)
    cleaned = _strip_nav_lines(body)
    if not sep:
        return cleaned[:max_chars]
    tail = f"{LINKS_HEADING}{links}".strip()
    room = max(0, max_chars - len(tail) - 2)
    prose = cleaned[:room].rstrip()
    return f"{prose}\n\n{tail}" if prose else tail


def _to_nullable(value: Any) -> str | None:
    if value is None:
        return None
    text = str(value).strip()
    if text.casefold() in _NULLISH:
        return None
    return text or None


def _nullable_list(value: Any) -> list[str] | None:
    if not value:
        return None
    if isinstance(value, str):
        value = [value]
    out: list[str] = []
    for item in value:
        text = str(item).strip()
        if text and text.casefold() not in _NULLISH and text not in out:
            out.append(text)
    return out or None


def normalise_lead(raw: dict[str, Any]) -> dict[str, Any]:
    """Map a raw model object to the strict six-field lead shape (nulls kept)."""
    raw = raw or {}
    return {
        "author_name": _to_nullable(raw.get("author_name")),
        "country": _to_nullable(raw.get("country")),
        "state": _to_nullable(raw.get("state")),
        "personal_website": _to_nullable(raw.get("personal_website")),
        "contact_page_url": _to_nullable(raw.get("contact_page_url")),
        "social_links": _nullable_list(raw.get("social_links")),
    }


# ---------------------------------------------------------------------------
# Step B — System 1
# ---------------------------------------------------------------------------

def system1_triage_extract(
    page_text: str,
    *,
    llm_url: str,
    model: str,
    max_tokens: int = 192,
    timeout: float = 60.0,
    extra_body: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Classify + extract in one call. Never raises; errors land in `error`."""
    trimmed = trim_for_llm(page_text, SYSTEM1_MAX_CHARS)
    if not trimmed:
        return {
            "is_author_profile": False,
            "confidence": "low",
            **{f: None for f in LEAD_FIELDS},
            "error": "empty page text",
        }
    user = f"PAGE TEXT (Markdown):\n{trimmed}"
    try:
        parsed = _chat(
            base_url=llm_url,
            model=model,
            system=SYSTEM1_PROMPT,
            user=user,
            schema=SYSTEM1_SCHEMA,
            max_tokens=max_tokens,
            timeout=timeout,
            extra_body=extra_body,
        )
    except (urllib.error.URLError, ValueError, KeyError, OSError, TimeoutError) as exc:
        return {
            "is_author_profile": False,
            "confidence": "low",
            **{f: None for f in LEAD_FIELDS},
            "error": f"{type(exc).__name__}: {exc}",
        }
    result = {
        "is_author_profile": bool(parsed.get("is_author_profile")),
        "confidence": str(parsed.get("confidence") or "low").strip().lower(),
        **normalise_lead(parsed),
        "error": None,
    }
    return result


# ---------------------------------------------------------------------------
# Step C — System 2 escalation
# ---------------------------------------------------------------------------

def system2_next_url(
    page_text: str,
    known: dict[str, Any],
    *,
    llm_url: str,
    model: str,
    max_tokens: int = 96,
    timeout: float = 60.0,
) -> dict[str, Any]:
    """Ask System 2 for the single best URL to follow. Never raises."""
    trimmed = trim_for_llm(page_text, SYSTEM2_MAX_CHARS)
    if not trimmed:
        return {"next_url": None, "reason": "", "error": "empty page text"}
    missing = [f for f in LEAD_FIELDS if not known.get(f)]
    user = (
        f"Fields already found: {json.dumps(known, ensure_ascii=False)}\n"
        f"Still missing: {', '.join(missing) or '(none)'}\n\n"
        f"PAGE TEXT (Markdown):\n{trimmed}"
    )
    try:
        parsed = _chat(
            base_url=llm_url,
            model=model,
            system=SYSTEM2_ESCALATION_PROMPT,
            user=user,
            schema=SYSTEM2_ESCALATION_SCHEMA,
            max_tokens=max_tokens,
            timeout=timeout,
        )
    except (urllib.error.URLError, ValueError, KeyError, OSError, TimeoutError) as exc:
        return {"next_url": None, "reason": "", "error": f"{type(exc).__name__}: {exc}"}
    return {
        "next_url": _to_nullable(parsed.get("next_url")),
        "reason": str(parsed.get("reason") or "").strip(),
        "error": None,
    }


# ---------------------------------------------------------------------------
# Step D — System 2 synthesis
# ---------------------------------------------------------------------------

def system2_synthesize(
    records: Iterable[dict[str, Any]],
    *,
    llm_url: str,
    model: str,
    max_tokens: int = 192,
    timeout: float = 60.0,
) -> dict[str, Any]:
    """Merge System 1 records into one final lead. Never raises."""
    materialised = [
        {k: r.get(k) for k in LEAD_FIELDS}
        for r in records
        if isinstance(r, dict)
    ]
    if not materialised:
        return {**{f: None for f in LEAD_FIELDS}, "error": "no records to merge"}
    user = "RECORDS:\n" + json.dumps(materialised, ensure_ascii=False, indent=2)
    try:
        parsed = _chat(
            base_url=llm_url,
            model=model,
            system=SYSTEM2_SYNTHESIS_PROMPT,
            user=user,
            schema=SYSTEM2_SYNTHESIS_SCHEMA,
            max_tokens=max_tokens,
            timeout=timeout,
        )
    except (urllib.error.URLError, ValueError, KeyError, OSError, TimeoutError) as exc:
        return {**{f: None for f in LEAD_FIELDS}, "error": f"{type(exc).__name__}: {exc}"}
    merged = normalise_lead(parsed)
    merged["error"] = None
    return merged


# ---------------------------------------------------------------------------
# Evaluation-only: Qwen3.5-0.8B comparison (NEVER used in the main loop)
# ---------------------------------------------------------------------------

def qwen_reference_extract(
    page_text: str,
    *,
    llm_url: str,
    model: str,
    max_tokens: int = 256,
    timeout: float = 90.0,
) -> dict[str, Any]:
    """Run the same triage+extraction prompt through the reference model.

    Debug/evaluation only — used to log a diff against the LFM2 output. Qwen3.5
    is a thinking model, so thinking is switched off for this call only; with
    thinking on it spends the whole token budget in ``reasoning_content`` and
    returns an empty answer, which would make the diff meaningless.
    """
    return system1_triage_extract(
        page_text,
        llm_url=llm_url,
        model=model,
        max_tokens=max_tokens,
        timeout=timeout,
        extra_body={"chat_template_kwargs": {"enable_thinking": False}},
    )


def diff_leads(a: dict[str, Any], b: dict[str, Any]) -> dict[str, Any]:
    """Return a per-field comparison of two lead dicts (for debug logging)."""
    diff: dict[str, Any] = {}
    for field in LEAD_FIELDS:
        left = a.get(field)
        right = b.get(field)
        if left != right:
            diff[field] = {"lfm2": left, "reference": right}
    return diff
