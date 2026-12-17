"""Command line interface (Phase 1).

    python -m authorleads scrape --limit 20
    python -m authorleads scrape --limit 20 --delay 0     # test only
    python -m authorleads export
    python -m authorleads stats
    python -m authorleads query --search stone --country USA
    python -m authorleads reset --yes

`--json` switches stdout to the JSON-lines protocol used by the Phase 2
sidecar; all human-readable chatter then goes to stderr.
"""
from __future__ import annotations

import argparse
import json
import logging
import sys
from pathlib import Path
from typing import Any

from . import __version__
from .config import ROBOTS_CRAWL_DELAY_SECONDS, Settings
from .db import Store
from .events import EventEmitter, NullEmitter, force_utf8_stdio
from .exporter import COLUMNS, export_csv, export_xlsx


# --------------------------------------------------------------- stdout hygiene
def _silence_third_party_loggers() -> None:
    """Keep stdout clean: quiet noisy HTTP libraries only."""
    for name in ("urllib3", "authorleads.rust_scraper"):
        lg = logging.getLogger(name)
        lg.setLevel(logging.WARNING)
        # Leave propagation OFF so each record is printed exactly once.
        lg.propagate = False


def _setup_logging(to_stderr: bool) -> None:
    handler = logging.StreamHandler(sys.stderr if to_stderr else sys.stderr)
    handler.setFormatter(
        logging.Formatter("[%(asctime)s] %(levelname)s %(name)s: %(message)s", "%H:%M:%S")
    )
    root = logging.getLogger()
    root.handlers.clear()
    root.addHandler(handler)
    root.setLevel(logging.INFO)
    _silence_third_party_loggers()


# ------------------------------------------------------------------- arguments
def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="authorleads",
        description="Scrape allauthor.com author profiles for web-design leads.",
    )
    p.add_argument("--version", action="version", version=f"authorleads {__version__}")
    p.add_argument(
        "--json",
        action="store_true",
        help="emit JSON lines on stdout (Phase 2 sidecar protocol)",
    )
    p.add_argument(
        "--data-dir",
        type=Path,
        default=None,
        help="directory for SQLite db + HTML cache (default: ./data)",
    )

    sub = p.add_subparsers(dest="command", required=True)

    # scrape --------------------------------------------------------------
    s = sub.add_parser("scrape", help="enumerate and scrape author profiles")
    s.add_argument("--limit", type=int, default=None, help="max profiles to process")
    s.add_argument(
        "--delay",
        type=float,
        default=ROBOTS_CRAWL_DELAY_SECONDS,
        help=f"seconds between network requests (default {ROBOTS_CRAWL_DELAY_SECONDS:g} "
        "per robots.txt Crawl-Delay; use 0 only for local testing)",
    )
    s.add_argument("--jitter", type=float, default=0.0, help="+/- fraction applied to delay")
    s.add_argument("--concurrency", type=int, default=1, choices=[1, 2])
    s.add_argument("--retries", type=int, default=3)
    s.add_argument("--timeout", type=float, default=30.0)
    s.add_argument("--user-agent", default=None, help="override the User-Agent")
    s.add_argument(
        "--countries",
        default="USA,UK",
        help="comma-separated target countries (default USA,UK)",
    )
    s.add_argument(
        "--rescrape-missing",
        action="store_true",
        help="re-process authors missing or skipped by the old website filter",
    )
    s.add_argument(
        "--lfm",
        action="store_true",
        help="extract with the dual LFM2 pipeline (RUSTScrapling + System 1/2) "
        "instead of the deterministic parser; requires the llama.cpp router",
    )
    s.add_argument(
        "--debug-compare",
        action="store_true",
        help="with --lfm: also run Qwen3.5-0.8B and log an evaluation diff",
    )

    # export --------------------------------------------------------------
    e = sub.add_parser("export", help="write leads to CSV or XLSX")
    e.add_argument("-o", "--output", type=Path, default=None, help="output path")
    e.add_argument(
        "--format",
        choices=["csv", "xlsx"],
        default=None,
        help="export format (default: inferred from output extension, or csv)",
    )
    e.add_argument(
        "--scope",
        choices=["all", "no_website", "has_website"],
        default="all",
        help="which authors to export (default: all)",
    )

    # stats ---------------------------------------------------------------
    sub.add_parser("stats", help="show counters")

    # query ---------------------------------------------------------------
    q = sub.add_parser("query", help="search/filter stored records")
    q.add_argument("--search", default="", help="match name / url / email")
    q.add_argument("--country", default="", help="USA or UK")
    q.add_argument("--all", action="store_true", help="include non-leads")
    q.add_argument("--limit", type=int, default=50)
    q.add_argument("--offset", type=int, default=0)

    # serve (Phase 2 sidecar) --------------------------------------------
    sub.add_parser(
        "serve",
        help="run the JSON-lines sidecar (stdin commands / stdout events)",
    )

    # reset ---------------------------------------------------------------
    r = sub.add_parser("reset", help="delete the database and cache")
    r.add_argument("--yes", action="store_true", help="confirm deletion")

    return p


# ------------------------------------------------------------------- commands
def _settings_from(args: argparse.Namespace) -> Settings:
    s = Settings()
    if args.data_dir is not None:
        s.data_dir = Path(args.data_dir)
    if getattr(args, "delay", None) is not None:
        s.delay = args.delay
    if getattr(args, "jitter", None) is not None:
        s.jitter = args.jitter
    if getattr(args, "concurrency", None) is not None:
        s.concurrency = args.concurrency
    if getattr(args, "retries", None) is not None:
        s.retries = args.retries
    if getattr(args, "timeout", None) is not None:
        s.timeout = args.timeout
    if getattr(args, "user_agent", None):
        s.user_agent = args.user_agent
    if getattr(args, "lfm", False):
        s.lfm_pipeline_enabled = True
        s.lfm_debug_compare = bool(getattr(args, "debug_compare", False))
    return s


def cmd_scrape(args: argparse.Namespace) -> int:
    settings = _settings_from(args)
    problems = settings.validate()
    if problems:
        for p in problems:
            print(f"error: {p}", file=sys.stderr)
        if settings.delay < ROBOTS_CRAWL_DELAY_SECONDS and settings.delay > 0:
            print(
                f"note: robots.txt requests Crawl-Delay:{ROBOTS_CRAWL_DELAY_SECONDS:g}s; "
                f"running with --delay {settings.delay:g}s by explicit override.",
                file=sys.stderr,
            )
        if problems and settings.delay < 0:
            return 2

    settings.ensure_dirs()

    if args.json:
        # The JSON-lines protocol must be UTF-8 regardless of the Windows
        # codepage, or a non-ASCII field breaks the parent's decoder.
        force_utf8_stdio()
    emitter = EventEmitter() if args.json else NullEmitter()
    human = sys.stderr if args.json else sys.stdout

    countries = tuple(
        c.strip().upper() for c in (args.countries or "").split(",") if c.strip()
    )
    if not countries:
        countries = ("USA", "UK")

    if settings.delay == 0:
        print(
            "WARNING: --delay 0 disables the robots.txt Crawl-Delay. "
            "Use only for local testing.",
            file=sys.stderr,
        )

    print(
        f"AuthorLeads {__version__} | delay={settings.delay:g}s "
        f"concurrency={settings.concurrency} countries={','.join(countries)} "
        f"db={settings.db_path}",
        file=human,
        flush=True,  # stdout is block-buffered when piped; flush so the banner
        #             appears before the run's log lines, not after.
    )

    # Import here so --help stays fast.
    from .runner import run

    with Store(settings.db_path) as store:
        stats = run(
            settings,
            store,
            emitter=emitter,
            limit=args.limit,
            countries=countries,
            rescrape_missing=args.rescrape_missing,
        )

    print(
        f"done: {stats.get('profiles_scraped', 0)} scraped, "
        f"{stats.get('leads_found', 0)} leads, {stats.get('errors', 0)} errors",
        file=human,
    )
    return 0 if stats.get("errors", 0) == 0 else 1


def cmd_export(args: argparse.Namespace) -> int:
    settings = _settings_from(args)
    fmt = args.format
    if args.output:
        out = Path(args.output)
        if not fmt:
            fmt = "xlsx" if out.suffix.lower() == ".xlsx" else "csv"
    else:
        fmt = fmt or "csv"
        out = settings.csv_path.with_suffix(".xlsx") if fmt == "xlsx" else settings.csv_path

    with Store(settings.db_path) as store:
        leads = store.leads(limit=1_000_000)

    count = (
        export_xlsx(leads, out, scope=args.scope)
        if fmt == "xlsx"
        else export_csv(leads, out, scope=args.scope)
    )
    print(f"wrote {count} leads to {out} ({', '.join(COLUMNS)})")
    return 0


def cmd_stats(args: argparse.Namespace) -> int:
    settings = _settings_from(args)
    with Store(settings.db_path) as store:
        stats = store.stats()
    print(json.dumps(stats, indent=2, ensure_ascii=False))
    return 0


def cmd_query(args: argparse.Namespace) -> int:
    settings = _settings_from(args)
    with Store(settings.db_path) as store:
        rows = (
            store.all_authors(
                search=args.search, country=args.country,
                limit=args.limit, offset=args.offset,
            )
            if args.all
            else store.leads(
                search=args.search, country=args.country,
                limit=args.limit, offset=args.offset,
            )
        )
    print(json.dumps(rows, indent=2, ensure_ascii=False))
    return 0


def cmd_serve(args: argparse.Namespace) -> int:
    """Phase 2 entry point: block serving the JSON-lines protocol."""
    settings = _settings_from(args)
    settings.ensure_dirs()

    from .sidecar import serve

    return serve(settings)


def cmd_reset(args: argparse.Namespace) -> int:
    settings = _settings_from(args)
    if not args.yes:
        print("refusing to delete without --yes", file=sys.stderr)
        return 2
    removed = []
    if settings.db_path.exists():
        settings.db_path.unlink()
        removed.append(str(settings.db_path))
    if settings.cache_dir.exists():
        for f in settings.cache_dir.glob("*"):
            f.unlink(missing_ok=True)
        removed.append(str(settings.cache_dir))
    print("removed: " + (", ".join(removed) if removed else "nothing"))
    return 0


# ---------------------------------------------------------------------- entry
def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    _setup_logging(to_stderr=True)

    handlers = {
        "scrape": cmd_scrape,
        "serve": cmd_serve,
        "export": cmd_export,
        "stats": cmd_stats,
        "query": cmd_query,
        "reset": cmd_reset,
    }
    try:
        return handlers[args.command](args)
    except KeyboardInterrupt:
        print("\ninterrupted - progress is saved; re-run to resume", file=sys.stderr)
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
