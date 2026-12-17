"""Phone and email extraction.

Contract (from the spec):
* Extract ONLY what is explicitly rendered on the profile page.
* Never guess, infer or generate. A missing field is empty, never invented.
* Phones -> E.164 via `phonenumbers` (region US/GB); on failure the raw text
  goes to `notes` and the field stays empty.
* Emails -> syntax-only validation via `email-validator`, no DNS/network calls.

Reality check from inspection: allauthor.com profiles expose neither `mailto:`
nor `tel:` links nor any labelled phone/email. These functions therefore return
empty in practice, but they are written defensively so a markup change is
picked up rather than silently missed.
"""
from __future__ import annotations

import html
import json
import re
from dataclasses import dataclass, field

import phonenumbers
from email_validator import EmailNotValidError, validate_email

# Labeled contact fields. The value must sit next to the label on purpose:
# bare digit runs elsewhere in the page are timestamps / IDs, not phone numbers.
_EMAIL_PATTERNS = [
    re.compile(r"\b(?:e-?mail)\s*[:\-]\s*([A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,})\b", re.I),
    re.compile(r"\bcontact\s*(?:e-?mail|address)\s*[:\-]\s*([A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,})\b", re.I),
]

_PHONE_PATTERNS = [
    re.compile(r"\b(?:phone|mobile|tel|telephone|cell)\s*(?:number|no\.?|#)?\s*[:\-]\s*(\+?[\d][\d\s().\-]{6,}\d)", re.I),
    re.compile(r"\bcontact\s*(?:number|phone|no\.?)\s*[:\-]\s*(\+?[\d][\d\s().\-]{6,}\d)", re.I),
]

# Fallback region when a number has no +country prefix.
DEFAULT_REGIONS = ("US", "GB")

# Telemetry/monitoring domains. Wix sites embed Sentry DSNs (e.g.
# "8c40...e3f4@sentry.io") that otherwise win over the real contact email, so
# these are rejected on every extraction path.
_TELEMETRY_EMAIL_DOMAINS = (
    "sentry.io",
    "sentry.wixpress.com",
    "sentry-next.wixpress.com",
    "wixpress.com",
)

# Reserved/documentation placeholder domains (RFC 2606 plus common site-builder
# defaults). These only ever appear in template copy ("you@example.com",
# "user@domain.com"), never as a real contact.
_PLACEHOLDER_EMAIL_DOMAINS = (
    "example.com",
    "example.org",
    "example.net",
    "example.edu",
    "domain.com",
    "mysite.com",
    "yourdomain.com",
    "your-site.com",
    "test.com",
    "localhost",
    "invalid",
)

# Hosting/control-panel vendor addresses that leak into a page footer (the
# panel's own support mailbox), not the author's contact.
_PLATFORM_EMAIL_DOMAINS = ("webuzo.com",)

# Email-system and administrative mailboxes: valid syntax, but never an
# actionable personal contact. Generic greeting/inbox aliases (hello@, info@,
# contact@) are deliberately NOT listed -- those are commonly an author's real
# primary inbox, so they stay valid.
_ROLE_LOCAL_PARTS = frozenset({
    "admin", "administrator", "root", "sysadmin", "postmaster", "webmaster",
    "hostmaster", "abuse", "noreply", "no-reply", "no_reply", "donotreply",
    "do-not-reply", "do_not_reply", "mailer-daemon", "mailerdaemon", "bounce",
    "bounces", "notifications", "notification",
})

# Template placeholder local parts ("your name", "example", "john.doe").
_PLACEHOLDER_LOCAL_PARTS = frozenset({
    "example", "user", "username", "yourname", "your.name", "your-email",
    "your.email", "name", "firstname", "lastname", "fullname", "someone",
    "test", "demo", "john.doe", "jane.doe", "email", "you",
})

# Straight-line / repeated-digit dummy numbers. `phonenumbers` parses some of
# these as valid E.164 (e.g. +445551234567, the allauthor template filler), so
# they must be rejected explicitly rather than trusted to the validator.
_FILLER_PHONE_SEQUENCES = (
    "5551234567", "555123456", "55512345", "1234567890", "0123456789",
    "123456789", "12345678", "1234567",
)

# A 32-character hex local part is a Sentry/Wix public key, not a mailbox.
_TELEMETRY_LOCAL_RE = re.compile(r"^[0-9a-f]{32}$", re.I)


def _domain_matches(host: str, domains: tuple[str, ...]) -> bool:
    host = (host or "").lower()
    return any(host == d or host.endswith("." + d) for d in domains)


def _is_telemetry_email(address: str) -> bool:
    """True for telemetry/monitoring addresses that are never a real contact."""
    address = (address or "").strip()
    local, _, host = address.rpartition("@")
    if not host:
        return False
    if _domain_matches(host, _TELEMETRY_EMAIL_DOMAINS):
        return True
    return bool(_TELEMETRY_LOCAL_RE.match(local))


def _is_placeholder_email(address: str) -> bool:
    """True for reserved/site-builder placeholder domains or local parts."""
    local, _, host = (address or "").strip().rpartition("@")
    if not host:
        return False
    if _domain_matches(host, _PLACEHOLDER_EMAIL_DOMAINS):
        return True
    return local.lower() in _PLACEHOLDER_LOCAL_PARTS


def _is_role_email(address: str) -> bool:
    """True for generic role mailboxes (admin@, support@, noreply@, ...)."""
    local, _, host = (address or "").strip().rpartition("@")
    if not host:
        return False
    return local.lower() in _ROLE_LOCAL_PARTS


def _is_platform_email(address: str) -> bool:
    """True for hosting/control-panel vendor addresses seen in page footers."""
    _, _, host = (address or "").strip().rpartition("@")
    return bool(host) and _domain_matches(host, _PLATFORM_EMAIL_DOMAINS)


def is_rejectable_email(address: str) -> bool:
    """True when an address is telemetry, a placeholder, a role mailbox, or a
    platform/vendor artifact -- i.e. never an actionable author contact."""
    return (
        _is_telemetry_email(address)
        or _is_placeholder_email(address)
        or _is_role_email(address)
        or _is_platform_email(address)
    )


def is_filler_phone(value: str) -> bool:
    """True for dummy/placeholder numbers (repeated or straight-line digits)."""
    digits = re.sub(r"\D", "", value or "")
    if len(digits) < 7:
        return False
    if re.fullmatch(r"(\d)\1{6,}", digits):
        return True
    for seq in _FILLER_PHONE_SEQUENCES:
        if digits.endswith(seq):
            return True
    body = digits[-9:]
    return len(set(body)) <= 2


@dataclass
class ContactResult:
    email: str = ""
    phone: str = ""          # E.164, '' when absent or unparseable
    notes: str = ""          # raw phone text when E.164 conversion failed
    raw_email: str = ""
    raw_phone: str = ""
    email_source: str = ""
    phone_source: str = ""


def extract_emails(text: str) -> list[str]:
    """Return published email addresses, decoding common textual obfuscations."""
    decoded = html.unescape(text or "")
    obfuscated = re.compile(
        r"([A-Z0-9._%+\-]+)\s*(?:\[at\]|\(at\)|\{at\}|\s+at\s+)\s*"
        r"([A-Z0-9\-]+(?:(?:\s*(?:\[dot\]|\(dot\)|\{dot\}|\s+dot\s+)\s*)"
        r"[A-Z0-9\-]+)+)",
        re.I,
    )
    decoded = obfuscated.sub(
        lambda match: match.group(1)
        + "@"
        + re.sub(r"\s*(?:\[dot\]|\(dot\)|\{dot\}|\s+dot\s+)\s*", ".", match.group(2), flags=re.I),
        decoded,
    )
    found: list[str] = []
    for pat in _EMAIL_PATTERNS:
        for m in pat.finditer(decoded):
            value = m.group(1).strip().rstrip(".,;)")
            if value and not is_rejectable_email(value) and value not in found:
                found.append(value)
    for match in _PLAIN_EMAIL_RE.finditer(decoded):
        value = match.group(1).strip().rstrip(".,;)")
        if value and not is_rejectable_email(value) and value not in found:
            found.append(value)
    return found


def validate_email_syntax(address: str) -> str:
    """Syntax-only validation. Returns the normalised address or ''.

    Placeholder/role/platform addresses (john.doe@example.com, admin@...,
    support@webuzo.com) pass syntax but are never actionable contacts, so this
    single gatekeeper drops them for every caller (profile, LLM, web search).
    """
    if not address:
        return ""
    try:
        result = validate_email(
            address,
            check_deliverability=False,   # NO network/DNS calls during scrape
            allow_smtputf8=True,
        )
    except EmailNotValidError:
        return ""
    normalized = result.normalized or ""
    if is_rejectable_email(normalized):
        return ""
    return normalized


def extract_phones(text: str) -> list[str]:
    """Return explicitly-labelled phone strings, in order of appearance."""
    found: list[str] = []
    for pat in _PHONE_PATTERNS:
        for m in pat.finditer(text):
            value = m.group(1).strip().rstrip(".,;)")
            if value and not is_filler_phone(value) and value not in found:
                found.append(value)
    return found


def normalize_phone(raw: str, regions: tuple[str, ...] = DEFAULT_REGIONS) -> tuple[str, str]:
    """Convert a raw phone string to E.164.

    Returns (e164, notes). On failure e164 is '' and `notes` holds the raw text
    exactly as it appeared on the page, so nothing is lost and nothing is
    invented.
    """
    if not raw:
        return "", ""
    candidate = raw.strip()
    # Placeholder/dummy numbers (e.g. +445551234567) parse as valid E.164 but
    # are never a real contact -- drop them without keeping junk in `notes`.
    if is_filler_phone(candidate):
        return "", ""
    # Try an explicit international prefix first.
    for region in regions:
        try:
            parsed = phonenumbers.parse(candidate, None if candidate.startswith("+") else region)
            if phonenumbers.is_valid_number(parsed):
                e164 = phonenumbers.format_number(parsed, phonenumbers.PhoneNumberFormat.E164)
                if e164:
                    return e164, ""
        except phonenumbers.NumberParseException:
            continue
    # Nothing validated -> keep the raw text, leave the field empty.
    return "", candidate


def extract_contacts(page_text: str) -> ContactResult:
    """Pull phone/email out of the rendered profile text, strictly as shown."""
    out = ContactResult()

    emails = extract_emails(page_text)
    if emails:
        out.raw_email = emails[0]
        out.email = validate_email_syntax(emails[0])
        if out.email:
            out.email_source = (
                "obfuscated_text"
                if not _PLAIN_EMAIL_RE.search(page_text or "")
                else "labelled_text"
                if any(pattern.search(page_text or "") for pattern in _EMAIL_PATTERNS)
                else "page_text"
            )

    phones = extract_phones(page_text)
    if phones:
        out.raw_phone = phones[0]
        e164, notes = normalize_phone(phones[0])
        out.phone = e164
        out.notes = notes  # raw text preserved when E.164 conversion failed
        out.phone_source = "labelled_text"

    return out


_MAILTO_RE = re.compile(r'href\s*=\s*["\']mailto:([^"\'?#]+)', re.I)
_TEL_RE = re.compile(r'href\s*=\s*["\']tel:([^"\'?#]+)', re.I)
_PLAIN_EMAIL_RE = re.compile(r"\b([A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,})\b")
_JSON_LD_RE = re.compile(
    r"<script\b[^>]*type\s*=\s*['\"]application/ld\+json['\"][^>]*>(.*?)</script\s*>",
    re.I | re.S,
)


def _walk_json(value):
    if isinstance(value, dict):
        yield value
        for child in value.values():
            yield from _walk_json(child)
    elif isinstance(value, list):
        for child in value:
            yield from _walk_json(child)


def _json_ld_contacts(html_text: str, regions: tuple[str, ...]) -> ContactResult:
    out = ContactResult()
    for match in _JSON_LD_RE.finditer(html_text or ""):
        try:
            data = json.loads(html.unescape(match.group(1)).strip())
        except (ValueError, TypeError):
            continue
        for item in _walk_json(data):
            if not out.email:
                raw_email = item.get("email")
                if isinstance(raw_email, str):
                    candidate_email = next(
                        iter(extract_emails(raw_email)), raw_email.strip()
                    )
                    if not is_rejectable_email(candidate_email):
                        out.raw_email = candidate_email
                        out.email = validate_email_syntax(out.raw_email)
                        if out.email:
                            out.email_source = "json_ld"
            if not out.phone:
                raw_phone = item.get("telephone") or item.get("phone")
                if isinstance(raw_phone, str):
                    out.raw_phone = raw_phone.strip()
                    out.phone, out.notes = normalize_phone(out.raw_phone, regions)
                    if out.phone:
                        out.phone_source = "json_ld"
            if out.email and out.phone:
                return out
    return out


def extract_contacts_from_html(
    html: str, page_text: str, regions: tuple[str, ...] = DEFAULT_REGIONS
) -> ContactResult:
    """Extract explicit contacts from mailto:/tel:, labelled text, and personal-site text."""
    out = ContactResult()

    mailto_hits = [m.group(1).strip() for m in _MAILTO_RE.finditer(html or "")]
    for raw in mailto_hits:
        valid = validate_email_syntax(raw)
        if valid and not is_rejectable_email(valid):
            out.raw_email = raw
            out.email = valid
            out.email_source = "mailto"
            break

    tel_hits = [m.group(1).strip() for m in _TEL_RE.finditer(html or "")]
    for raw in tel_hits:
        e164, notes = normalize_phone(raw, regions=regions)
        if e164:
            out.raw_phone = raw
            out.phone = e164
            out.phone_source = "tel"
            break
        if notes and not out.notes:
            out.raw_phone = raw
            out.notes = notes

    if not out.email or (not out.phone and not out.notes):
        structured = _json_ld_contacts(html or "", regions)
        if not out.email and structured.email:
            out.email = structured.email
            out.raw_email = structured.raw_email
            out.email_source = structured.email_source
        if not out.phone and structured.phone:
            out.phone = structured.phone
            out.raw_phone = structured.raw_phone
            out.phone_source = structured.phone_source
        elif not out.phone and not out.notes and structured.notes:
            out.notes = structured.notes
            out.raw_phone = structured.raw_phone

    if not out.email or (not out.phone and not out.notes):
        text_res = extract_contacts(page_text)
        if not out.email and text_res.email:
            out.email = text_res.email
            out.raw_email = text_res.raw_email
            out.email_source = text_res.email_source
        if not out.phone and text_res.phone:
            out.phone = text_res.phone
            out.raw_phone = text_res.raw_phone
            out.notes = ""
            out.phone_source = text_res.phone_source
        elif not out.phone and not out.notes and text_res.notes:
            out.notes = text_res.notes
            out.raw_phone = text_res.raw_phone

    # Fallback on personal websites: plain email & strict PhoneNumberMatcher
    if not out.email and page_text:
        for m in _PLAIN_EMAIL_RE.finditer(page_text):
            valid = validate_email_syntax(m.group(1))
            if valid and not is_rejectable_email(valid):
                out.raw_email = m.group(1)
                out.email = valid
                out.email_source = (
                    "obfuscated_text"
                    if not _PLAIN_EMAIL_RE.search(page_text or "")
                    else "page_text"
                )
                break

    if not out.phone and page_text:
        for region in regions:
            for match in phonenumbers.PhoneNumberMatcher(page_text, region):
                if phonenumbers.is_valid_number(match.number):
                    e164 = phonenumbers.format_number(
                        match.number, phonenumbers.PhoneNumberFormat.E164
                    )
                    # PhoneNumberMatcher bypasses normalize_phone, so keep the
                    # same filler gate on this fallback path too.
                    if e164 and not is_filler_phone(match.raw_string) and not is_filler_phone(e164):
                        out.raw_phone = match.raw_string
                        out.phone = e164
                        out.notes = ""
                        out.phone_source = "page_text"
                        return out

    return out
