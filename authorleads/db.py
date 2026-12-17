"""SQLite persistence.

Phase 1 owns the database from Python. Justification (carried into Phase 2):

* The sidecar is the only writer. A single writer removes WAL/locking races
  between Rust and Python and keeps the schema in exactly one place.
* The sidecar already holds every field in memory at write time, so a round
  trip through Rust would only duplicate mapping code.
* The Tauri shell reads through commands on the JSON-lines protocol
  (`stats`, `query`, `export`) rather than opening the file itself.
"""
from __future__ import annotations

import functools
import json
import sqlite3
import threading
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterator

from .schema import (
    format_web_profiles,
    has_website_from_url,
    select_contact,
    select_email_or_contact,
)


def locked(method: Any) -> Any:
    """Serialize access to the shared connection.

    The sidecar serves `stats`/`query`/`export` on its stdin-reader thread
    while the scrape worker writes on another thread. One connection, two
    threads => every public method takes the same re-entrant lock.
    """

    @functools.wraps(method)
    def wrapper(self: Any, *args: Any, **kwargs: Any) -> Any:
        with self._lock:
            return method(self, *args, **kwargs)

    return wrapper

SCHEMA = """
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS authors (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    source_url       TEXT    NOT NULL UNIQUE,
    handle           TEXT,
    name             TEXT,
    country_raw      TEXT,
    country          TEXT,                 -- USA | UK | OTHER | UNKNOWN
    state_region     TEXT NOT NULL DEFAULT '',
    field_evidence   TEXT NOT NULL DEFAULT '{}',
    phone            TEXT NOT NULL DEFAULT '',   -- E.164, '' if absent/invalid
    email            TEXT NOT NULL DEFAULT '',   -- validated syntax, '' if absent
    facebook         TEXT NOT NULL DEFAULT '',   -- URL exactly as shown on profile
    instagram        TEXT NOT NULL DEFAULT '',
    x                TEXT NOT NULL DEFAULT '',
    linkedin         TEXT NOT NULL DEFAULT '',
    listed_website   TEXT NOT NULL DEFAULT '',   -- real external site only
    website_source   TEXT NOT NULL DEFAULT '',   -- 'link' | 'bio' | ''
    has_website      INTEGER NOT NULL DEFAULT 0, -- 1 when website_url is non-empty
    website_url      TEXT NOT NULL DEFAULT '',   -- listed website URL as shown
    website_status   TEXT NOT NULL DEFAULT '',   -- reachable | unreachable | ''
    book_title       TEXT NOT NULL DEFAULT '',   -- first listed book title
    contact          TEXT NOT NULL DEFAULT '',   -- phone if present, else email
    web_profiles     TEXT NOT NULL DEFAULT '',   -- IG, FB, X, LinkedIn URLs
    email_or_contact TEXT NOT NULL DEFAULT '',   -- email or first social URL
    needs_book_lookup INTEGER NOT NULL DEFAULT 0, -- 1 when no book listed
    review_status    TEXT NOT NULL DEFAULT 'pending', -- pending | done
    edited_fields    TEXT NOT NULL DEFAULT '[]', -- JSON list of manually edited keys
    notes            TEXT NOT NULL DEFAULT '',   -- raw phone text when invalid
    scraped_at       TEXT,
    http_status      INTEGER,
    is_lead          INTEGER NOT NULL DEFAULT 0, -- 1 = passes all filters
    skip_reason      TEXT                       -- '' when is_lead = 1
);

CREATE TABLE IF NOT EXISTS fetch_log (
    source_url  TEXT NOT NULL UNIQUE,
    fetched_at  TEXT,
    http_status INTEGER,
    from_cache  INTEGER NOT NULL DEFAULT 0,
    attempts    INTEGER NOT NULL DEFAULT 0,
    error       TEXT
);

CREATE TABLE IF NOT EXISTS needs_review (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    source_url  TEXT NOT NULL UNIQUE,
    reason      TEXT NOT NULL,
    detail      TEXT,
    created_at  TEXT
);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);

CREATE INDEX IF NOT EXISTS idx_authors_lead    ON authors(is_lead);
CREATE INDEX IF NOT EXISTS idx_authors_country ON authors(country);
CREATE INDEX IF NOT EXISTS idx_authors_name    ON authors(name);
"""


def utcnow() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat()


class Store:
    """Thin SQLite wrapper. One instance per process."""

    def __init__(self, db_path: Path):
        self.db_path = Path(db_path)
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.RLock()
        # check_same_thread=False is safe only because every public method
        # above takes self._lock (see `locked`).
        self.conn = sqlite3.connect(
            str(self.db_path), timeout=30, check_same_thread=False
        )
        self.conn.row_factory = sqlite3.Row
        self.conn.execute("PRAGMA journal_mode=WAL")
        self.conn.execute("PRAGMA synchronous=NORMAL")
        self.conn.execute("PRAGMA cache_size=-16000")
        self.conn.executescript(SCHEMA)
        self._migrate()
        self.conn.commit()

    def _migrate(self) -> None:
        """Add new columns to existing authors tables without dropping data."""
        existing = {
            r["name"]
            for r in self.conn.execute("PRAGMA table_info(authors)").fetchall()
        }
        migrations: list[tuple[str, str]] = [
            ("state_region", "TEXT NOT NULL DEFAULT ''"),
            ("field_evidence", "TEXT NOT NULL DEFAULT '{}'"),
            ("has_website", "INTEGER NOT NULL DEFAULT 0"),
            ("website_url", "TEXT NOT NULL DEFAULT ''"),
            ("website_status", "TEXT NOT NULL DEFAULT ''"),
            ("book_title", "TEXT NOT NULL DEFAULT ''"),
            ("contact", "TEXT NOT NULL DEFAULT ''"),
            ("web_profiles", "TEXT NOT NULL DEFAULT ''"),
            ("email_or_contact", "TEXT NOT NULL DEFAULT ''"),
            ("needs_book_lookup", "INTEGER NOT NULL DEFAULT 0"),
            ("review_status", "TEXT NOT NULL DEFAULT 'pending'"),
            ("edited_fields", "TEXT NOT NULL DEFAULT '[]'"),
            ("notes", "TEXT NOT NULL DEFAULT ''"),
        ]
        added_cols: set[str] = set()
        for col, ddl in migrations:
            if col not in existing:
                self.conn.execute(f"ALTER TABLE authors ADD COLUMN {col} {ddl}")
                added_cols.add(col)

        unchecked_evidence = json.dumps({
            field: {"status": "not_checked", "checks": []}
            for field in ("website_url", "email", "phone", "contact", "state_region")
        })
        self.conn.execute(
            "UPDATE authors SET field_evidence=? "
            "WHERE field_evidence IS NULL OR TRIM(field_evidence) IN ('', '{}')",
            (unchecked_evidence,),
        )

        if added_cols:
            rows = self.conn.execute(
                "SELECT source_url, phone, email, facebook, instagram, x, linkedin, "
                "listed_website, website_url, has_website, "
                "book_title, contact, web_profiles, email_or_contact, needs_book_lookup, "
                "country, is_lead, skip_reason FROM authors"
            ).fetchall()
            for r in rows:
                d = dict(r)
                w_url = d["website_url"] or d["listed_website"] or ""
                has_site = (
                    int(bool(d["has_website"]))
                    if "has_website" not in added_cols
                    else int(has_website_from_url(w_url))
                )
                contact_val = d["contact"] or select_contact(d)
                wp_val = d["web_profiles"] or format_web_profiles(d)
                eoc = d["email_or_contact"] or select_email_or_contact(d)
                needs_lookup = (
                    1
                    if not (d["book_title"] or "").strip()
                    else int(d["needs_book_lookup"] or 0)
                )
                self.conn.execute(
                    "UPDATE authors SET website_url=?, has_website=?, "
                    "contact=?, web_profiles=?, email_or_contact=?, needs_book_lookup=? "
                    "WHERE source_url=?",
                    (w_url, has_site, contact_val, wp_val, eoc, needs_lookup, d["source_url"]),
                )

    # ------------------------------------------------------------ primitives
    # NOTE: `tx` is intentionally NOT decorated with @locked -- the lock would
    # be released when the context manager object is created rather than when
    # the `with` block exits. Callers that use `tx` must hold self._lock.
    @contextmanager
    def tx(self) -> Iterator[sqlite3.Connection]:
        try:
            yield self.conn
            self.conn.commit()
        except Exception:
            self.conn.rollback()
            raise

    def close(self) -> None:
        try:
            self.conn.commit()
        finally:
            self.conn.close()

    def __enter__(self) -> "Store":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    # --------------------------------------------------------------- upserts
    @staticmethod
    def _parse_edited_fields(raw: str | None) -> list[str]:
        if not raw:
            return []
        try:
            data = json.loads(raw)
            if isinstance(data, list):
                return [str(x) for x in data]
        except (ValueError, TypeError):
            pass
        return []

    @locked
    def save_author(self, rec: dict[str, Any]) -> bool:
        """Insert or replace one parsed profile. Returns True if it was new.

        Manual edits recorded in `edited_fields` are never overwritten by a
        re-scrape.
        """
        payload = dict(rec)
        payload.setdefault("state_region", "")
        payload.setdefault("field_evidence", "{}")
        w_url = str(
            payload.get("website_url") or payload.get("listed_website") or ""
        ).strip()
        payload.setdefault("website_url", w_url)
        payload.setdefault("has_website", int(has_website_from_url(w_url)))
        payload["has_website"] = int(bool(payload["has_website"]))
        payload.setdefault("book_title", "")
        payload.setdefault("website_status", "")
        payload.setdefault("contact", select_contact(payload))
        payload.setdefault("web_profiles", format_web_profiles(payload))
        payload.setdefault("email_or_contact", select_email_or_contact(payload))
        payload.setdefault(
            "needs_book_lookup",
            0 if str(payload.get("book_title") or "").strip() else 1,
        )
        payload.setdefault("review_status", "pending")
        payload.setdefault("edited_fields", "[]")
        payload["needs_book_lookup"] = int(bool(payload["needs_book_lookup"]))

        existing = self.conn.execute(
            "SELECT * FROM authors WHERE source_url=?", (payload["source_url"],)
        ).fetchone()
        if existing is not None:
            ex = dict(existing)
            edited = self._parse_edited_fields(ex.get("edited_fields"))
            try:
                previous_evidence = json.loads(ex.get("field_evidence") or "{}")
                incoming_evidence = json.loads(payload.get("field_evidence") or "{}")
            except (ValueError, TypeError):
                previous_evidence, incoming_evidence = {}, {}
            if not isinstance(previous_evidence, dict):
                previous_evidence = {}
            if not isinstance(incoming_evidence, dict):
                incoming_evidence = {}
            merged_evidence: dict[str, Any] = {}
            for field_name in set(previous_evidence) | set(incoming_evidence):
                previous = previous_evidence.get(field_name, {})
                incoming = incoming_evidence.get(field_name, {})
                if field_name in edited:
                    merged_evidence[field_name] = previous
                    continue
                previous_checks = previous.get("checks", []) if isinstance(previous, dict) else []
                incoming_checks = incoming.get("checks", []) if isinstance(incoming, dict) else []
                if not isinstance(previous_checks, list):
                    previous_checks = []
                if not isinstance(incoming_checks, list):
                    incoming_checks = []
                checks = [
                    item for item in previous_checks + incoming_checks
                    if isinstance(item, dict)
                ][-12:]
                status = (
                    "found"
                    if any(item.get("status") == "found" for item in checks)
                    else previous.get("status", "not_checked")
                    if incoming.get("status") == "not_checked"
                    else incoming.get("status", previous.get("status", "not_checked"))
                )
                merged_evidence[field_name] = {"status": status, "checks": checks}
            payload["field_evidence"] = json.dumps(merged_evidence, ensure_ascii=False)
            if edited:
                for field_name in edited:
                    if field_name in ex:
                        payload[field_name] = ex[field_name]
                if "book_title" in edited:
                    payload["needs_book_lookup"] = ex.get("needs_book_lookup", 0)
                payload["edited_fields"] = json.dumps(edited)

        cur = self.conn.execute(
            """
            INSERT INTO authors (
                source_url, handle, name, country_raw, country,
                state_region, field_evidence,
                phone, email, facebook, instagram, x, linkedin,
                listed_website, website_source, has_website, website_url,
                book_title, website_status, contact, web_profiles, email_or_contact,
                needs_book_lookup, review_status, edited_fields, notes,
                scraped_at, http_status, is_lead, skip_reason
            ) VALUES (
                :source_url, :handle, :name, :country_raw, :country,
                :state_region, :field_evidence,
                :phone, :email, :facebook, :instagram, :x, :linkedin,
                :listed_website, :website_source, :has_website, :website_url,
                :book_title, :website_status, :contact, :web_profiles, :email_or_contact,
                :needs_book_lookup, :review_status, :edited_fields, :notes,
                :scraped_at, :http_status, :is_lead, :skip_reason
            )
            ON CONFLICT(source_url) DO UPDATE SET
                handle=excluded.handle, name=excluded.name,
                country_raw=excluded.country_raw, country=excluded.country,
                state_region=excluded.state_region,
                field_evidence=excluded.field_evidence,
                phone=excluded.phone, email=excluded.email,
                facebook=excluded.facebook, instagram=excluded.instagram,
                x=excluded.x, linkedin=excluded.linkedin,
                listed_website=excluded.listed_website,
                website_source=excluded.website_source,
                has_website=excluded.has_website,
                website_url=excluded.website_url,
                book_title=excluded.book_title,
                website_status=excluded.website_status,
                contact=excluded.contact,
                web_profiles=excluded.web_profiles,
                email_or_contact=excluded.email_or_contact,
                needs_book_lookup=excluded.needs_book_lookup,
                review_status=excluded.review_status,
                edited_fields=excluded.edited_fields,
                notes=excluded.notes, scraped_at=excluded.scraped_at,
                http_status=excluded.http_status, is_lead=excluded.is_lead,
                skip_reason=excluded.skip_reason
            """,
            payload,
        )
        self.conn.commit()
        return cur.rowcount > 0

    _EDITABLE_FIELDS = frozenset({
        "name",
        "book_title",
        "contact",
        "web_profiles",
        "email_or_contact",
        "phone",
        "country",
        "state_region",
        "has_website",
        "website_url",
        "notes",
        "review_status",
        "needs_book_lookup",
    })

    @locked
    def update_author(
        self, source_url: str, updates: dict[str, Any]
    ) -> dict[str, Any] | None:
        """Apply manual inline edits and mark edited fields as protected."""
        row = self.conn.execute(
            "SELECT * FROM authors WHERE source_url=?", (source_url,)
        ).fetchone()
        if row is None:
            return None

        ex = dict(row)
        edited = self._parse_edited_fields(ex.get("edited_fields"))
        cols_to_set: dict[str, Any] = {}

        for key, val in updates.items():
            if key not in self._EDITABLE_FIELDS:
                continue
            if key in ("needs_book_lookup", "has_website"):
                cols_to_set[key] = int(bool(val))
            elif key == "review_status":
                status = str(val or "pending").strip().lower()
                cols_to_set[key] = status if status in ("pending", "done") else "pending"
            else:
                cols_to_set[key] = "" if val is None else str(val).strip()

            if key != "needs_book_lookup" and key not in edited:
                edited.append(key)

        if "website_url" in cols_to_set:
            website_url = str(cols_to_set["website_url"] or "").strip()
            cols_to_set["listed_website"] = website_url
            cols_to_set["website_source"] = "manual" if website_url else ""
            cols_to_set["has_website"] = int(bool(website_url))
            if "has_website" not in edited:
                edited.append("has_website")

        evidence_raw = ex.get("field_evidence") or "{}"
        try:
            field_evidence = json.loads(evidence_raw)
        except (ValueError, TypeError):
            field_evidence = {}
        if not isinstance(field_evidence, dict):
            field_evidence = {}
        manual_values = {
            "website_url": cols_to_set.get("website_url"),
            "state_region": cols_to_set.get("state_region"),
            "contact": cols_to_set.get("contact"),
        }
        for field_name, raw_value in manual_values.items():
            if raw_value is None:
                continue
            value = str(raw_value).strip()
            status = "found" if value else "not_found"
            previous = field_evidence.get(field_name, {})
            checks = previous.get("checks", []) if isinstance(previous, dict) else []
            if not isinstance(checks, list):
                checks = []
            checks.append({
                "status": status,
                "source_url": source_url,
                "method": "manual",
                "value": value,
                "excerpt": value,
            })
            field_evidence[field_name] = {"status": status, "checks": checks}
        if any(value is not None for value in manual_values.values()):
            cols_to_set["field_evidence"] = json.dumps(field_evidence, ensure_ascii=False)

        # Pasting/entering a book title clears needs_book_lookup automatically.
        if "book_title" in cols_to_set and "needs_book_lookup" not in cols_to_set:
            if cols_to_set["book_title"]:
                cols_to_set["needs_book_lookup"] = 0

        if not cols_to_set:
            return ex

        cols_to_set["edited_fields"] = json.dumps(edited)
        assignments = ", ".join(f"{k}=?" for k in cols_to_set)
        params = list(cols_to_set.values()) + [source_url]
        self.conn.execute(
            f"UPDATE authors SET {assignments} WHERE source_url=?", params
        )
        self.conn.commit()
        updated = self.conn.execute(
            "SELECT * FROM authors WHERE source_url=?", (source_url,)
        ).fetchone()
        return dict(updated) if updated else None

    @locked
    def log_fetch(
        self,
        source_url: str,
        http_status: int | None,
        from_cache: bool,
        attempts: int,
        error: str | None = None,
    ) -> None:
        self.conn.execute(
            """
            INSERT INTO fetch_log (source_url, fetched_at, http_status,
                                   from_cache, attempts, error)
            VALUES (?,?,?,?,?,?)
            ON CONFLICT(source_url) DO UPDATE SET
                fetched_at=excluded.fetched_at,
                http_status=excluded.http_status,
                from_cache=excluded.from_cache,
                attempts=excluded.attempts,
                error=excluded.error
            """,
            (source_url, utcnow(), http_status, int(from_cache), attempts, error),
        )
        self.conn.commit()

    @locked
    def add_needs_review(self, source_url: str, reason: str, detail: str = "") -> None:
        self.conn.execute(
            """
            INSERT INTO needs_review (source_url, reason, detail, created_at)
            VALUES (?,?,?,?)
            ON CONFLICT(source_url) DO UPDATE SET
                reason=excluded.reason, detail=excluded.detail
            """,
            (source_url, reason, detail, utcnow()),
        )
        self.conn.commit()

    @locked
    def needs_review_items(self, limit: int = 500) -> list[dict[str, Any]]:
        """Rows waiting for a human check, newest first."""
        rows = self.conn.execute(
            "SELECT r.source_url, r.reason, r.detail, r.created_at, "
            "       a.name, a.handle, a.country, a.book_title "
            "FROM needs_review r "
            "LEFT JOIN authors a ON a.source_url = r.source_url "
            "ORDER BY r.created_at DESC LIMIT ?",
            (limit,),
        ).fetchall()
        return [dict(r) for r in rows]

    @locked
    def resolve_needs_review(self, source_url: str) -> bool:
        """Drop one review item after the user checked it."""
        cur = self.conn.execute(
            "DELETE FROM needs_review WHERE source_url=?", (source_url,)
        )
        self.conn.commit()
        return cur.rowcount > 0

    @locked
    def failed_urls(self, scope: str = "errors", limit: int = 5000) -> list[str]:
        """Profile URLs to try again.

        scope="errors": fetches that ended with an error.
        scope="no_contact": leads with no email, phone or contact value.
        """
        if scope == "no_contact":
            rows = self.conn.execute(
                "SELECT source_url FROM authors WHERE is_lead=1 "
                "AND TRIM(COALESCE(contact,''))='' "
                "AND TRIM(COALESCE(email,''))='' "
                "AND TRIM(COALESCE(phone,''))='' LIMIT ?",
                (limit,),
            ).fetchall()
        else:
            rows = self.conn.execute(
                "SELECT source_url FROM fetch_log WHERE error IS NOT NULL LIMIT ?",
                (limit,),
            ).fetchall()
        return [r["source_url"] for r in rows]

    @locked
    def merge_author(self, keep_url: str, drop_url: str) -> dict[str, Any] | None:
        """Fill empty fields of `keep_url` from `drop_url`, then delete the drop row."""
        if keep_url == drop_url:
            return self.get_author(keep_url)
        keep = self.get_author(keep_url)
        drop = self.get_author(drop_url)
        if keep is None or drop is None:
            return None
        merged = dict(keep)
        filled: list[str] = []
        for key in (
            "name", "book_title", "country", "country_raw", "state_region",
            "phone", "email", "facebook", "instagram", "x", "linkedin",
            "website_url", "listed_website", "website_status", "notes",
        ):
            if str(merged.get(key) or "").strip() == "" and str(drop.get(key) or "").strip():
                merged[key] = drop.get(key)
                filled.append(key)
        if filled:
            merged["contact"] = select_contact(merged)
            merged["web_profiles"] = format_web_profiles(merged)
            merged["email_or_contact"] = select_email_or_contact(merged)
            if str(merged.get("website_url") or "").strip():
                merged["has_website"] = 1
                if not str(merged.get("website_source") or "").strip():
                    merged["website_source"] = "merged"
            self.save_author(merged)
        self.conn.execute("DELETE FROM authors WHERE source_url=?", (drop_url,))
        self.conn.execute("DELETE FROM fetch_log WHERE source_url=?", (drop_url,))
        self.conn.execute("DELETE FROM needs_review WHERE source_url=?", (drop_url,))
        self.conn.commit()
        return self.get_author(keep_url)

    # --------------------------------------------------------------- queries
    @locked
    def has_author(self, source_url: str) -> bool:
        row = self.conn.execute(
            "SELECT 1 FROM authors WHERE source_url=?", (source_url,)
        ).fetchone()
        return row is not None

    @locked
    def get_author(self, source_url: str) -> dict[str, Any] | None:
        row = self.conn.execute(
            "SELECT * FROM authors WHERE source_url=?", (source_url,)
        ).fetchone()
        return dict(row) if row else None

    @locked
    def save_verified_website(
        self, source_url: str, website_url: str, evidence: str = ""
    ) -> dict[str, Any] | None:
        row = self.conn.execute(
            "SELECT edited_fields, field_evidence FROM authors WHERE source_url=?",
            (source_url,),
        ).fetchone()
        if row is None:
            return None
        edited = self._parse_edited_fields(row["edited_fields"])
        for field in ("website_url", "has_website"):
            if field not in edited:
                edited.append(field)
        try:
            field_evidence = json.loads(row["field_evidence"] or "{}")
        except (ValueError, TypeError):
            field_evidence = {}
        if not isinstance(field_evidence, dict):
            field_evidence = {}
        detail = field_evidence.get("website_url", {})
        checks = detail.get("checks", []) if isinstance(detail, dict) else []
        if not isinstance(checks, list):
            checks = []
        checks.append({
            "status": "found",
            "source_url": website_url,
            "method": "llm_verified",
            "value": website_url,
            "excerpt": str(evidence or "")[:300],
        })
        field_evidence["website_url"] = {"status": "found", "checks": checks[-12:]}
        self.conn.execute(
            "UPDATE authors SET listed_website=?, website_source='llm_verified', "
            "website_url=?, has_website=1, edited_fields=?, field_evidence=? "
            "WHERE source_url=?",
            (
                website_url,
                website_url,
                json.dumps(edited),
                json.dumps(field_evidence, ensure_ascii=False),
                source_url,
            ),
        )
        self.conn.commit()
        return self.get_author(source_url)

    @locked
    def author_urls(self) -> set[str]:
        rows = self.conn.execute("SELECT source_url FROM authors").fetchall()
        return {r["source_url"] for r in rows}

    @locked
    def needs_rescrape(self, source_url: str) -> bool:
        """True if `source_url` is missing or needs re-processing.

        Re-processing is needed when the author is absent, was skipped by the
        old website filter, or still has no book title (a record written by a
        build that never extracted the listed book title / site reachability).
        """
        row = self.conn.execute(
            "SELECT is_lead, skip_reason, needs_book_lookup FROM authors "
            "WHERE source_url=?",
            (source_url,),
        ).fetchone()
        if row is None:
            return True
        if "has_website" in (row["skip_reason"] or ""):
            return True
        return row["needs_book_lookup"] == 1

    @locked
    def stats(self) -> dict[str, Any]:
        c = self.conn
        total = c.execute("SELECT COUNT(*) n FROM authors").fetchone()["n"]
        leads = c.execute(
            "SELECT COUNT(*) n FROM authors WHERE is_lead=1"
        ).fetchone()["n"]
        no_website = c.execute(
            "SELECT COUNT(*) n FROM authors WHERE is_lead=1 AND has_website=0"
        ).fetchone()["n"]
        has_website = c.execute(
            "SELECT COUNT(*) n FROM authors WHERE is_lead=1 AND has_website=1"
        ).fetchone()["n"]
        legacy_skipped = c.execute(
            "SELECT COUNT(*) n FROM authors WHERE skip_reason LIKE '%has_website%'"
        ).fetchone()["n"]
        missing_from_authors = c.execute(
            "SELECT COUNT(*) n FROM fetch_log f "
            "WHERE f.error IS NULL AND NOT EXISTS ("
            "  SELECT 1 FROM authors a WHERE a.source_url = f.source_url"
            ")"
        ).fetchone()["n"]
        needs_book_lookup = c.execute(
            "SELECT COUNT(*) n FROM authors WHERE needs_book_lookup=1"
        ).fetchone()["n"]
        by_country = {
            r["country"]: r["n"]
            for r in c.execute(
                "SELECT country, COUNT(*) n FROM authors "
                "GROUP BY country ORDER BY n DESC"
            )
        }
        errors = c.execute(
            "SELECT COUNT(*) n FROM fetch_log WHERE error IS NOT NULL"
        ).fetchone()["n"]
        fetched = c.execute("SELECT COUNT(*) n FROM fetch_log").fetchone()["n"]
        review = c.execute("SELECT COUNT(*) n FROM needs_review").fetchone()["n"]
        with_site = c.execute(
            "SELECT COUNT(*) n FROM authors WHERE is_lead=1 AND has_website=1"
        ).fetchone()["n"]
        return {
            "profiles_scraped": total,
            "leads_found": leads,
            "no_website_count": no_website,
            "has_website_count": has_website,
            "legacy_skipped_website": legacy_skipped,
            "missing_authors": missing_from_authors,
            "needs_book_lookup_count": needs_book_lookup,
            "errors": errors,
            "fetch_attempts": fetched,
            "needs_review": review,
            "skipped_has_website": with_site,
            "by_country": by_country,
        }

    @locked
    def leads(
        self,
        search: str = "",
        country: str = "",
        website_filter: str = "",
        limit: int = 500,
        offset: int = 0,
    ) -> list[dict[str, Any]]:
        sql = "SELECT * FROM authors WHERE is_lead=1"
        args: list[Any] = []
        if country:
            sql += " AND country=?"
            args.append(country)
        if website_filter == "no_website":
            sql += " AND has_website=0"
        elif website_filter == "has_website":
            sql += " AND has_website=1"
        if search:
            sql += " AND (name LIKE ? OR source_url LIKE ? OR email LIKE ? OR book_title LIKE ?)"
            like = f"%{search}%"
            args += [like, like, like, like]
        sql += " ORDER BY has_website, country, name LIMIT ? OFFSET ?"
        args += [limit, offset]
        return [dict(r) for r in self.conn.execute(sql, args)]

    @locked
    def all_authors(
        self, search: str = "", country: str = "", limit: int = 500, offset: int = 0
    ) -> list[dict[str, Any]]:
        sql = "SELECT * FROM authors WHERE 1=1"
        args: list[Any] = []
        if country:
            sql += " AND country=?"
            args.append(country)
        if search:
            sql += " AND (name LIKE ? OR source_url LIKE ?)"
            like = f"%{search}%"
            args += [like, like]
        sql += " ORDER BY is_lead DESC, country, name LIMIT ? OFFSET ?"
        args += [limit, offset]
        return [dict(r) for r in self.conn.execute(sql, args)]

    @locked
    def reset_all(self) -> None:
        """Delete all rows from all tables without dropping the schema."""
        self.conn.execute("DELETE FROM authors")
        self.conn.execute("DELETE FROM fetch_log")
        self.conn.execute("DELETE FROM needs_review")
        self.conn.execute("DELETE FROM meta")
        self.conn.commit()

    # ------------------------------------------------------------------ meta
    @locked
    def set_meta(self, key: str, value: str) -> None:
        self.conn.execute(
            "INSERT INTO meta (key,value) VALUES (?,?) "
            "ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            (key, value),
        )
        self.conn.commit()

    @locked
    def get_meta(self, key: str, default: str | None = None) -> str | None:
        row = self.conn.execute("SELECT value FROM meta WHERE key=?", (key,)).fetchone()
        return row["value"] if row else default
