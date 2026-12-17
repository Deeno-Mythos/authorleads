"""Runtime configuration for AuthorLeads.

All scraping limits live here so the CLI, the Tauri shell (Phase 2) and the
tests read from a single source of truth.
"""
from __future__ import annotations

from dataclasses import dataclass, field, asdict
from pathlib import Path
from typing import Any

# robots.txt for allauthor.com sets `Crawl-Delay:500` for every bot.
# This is NOT milliseconds: it is 500 seconds between requests.
ROBOTS_CRAWL_DELAY_SECONDS = 500.0

DEFAULT_USER_AGENT = (
    "AuthorLeads/0.1.0 (research crawler; respects robots.txt Crawl-Delay)"
)

# Hosts that are never a personal website (social, commerce, CDNs, etc.)
NON_PERSONAL_HOSTS = frozenset(
    {
        # allauthor itself (incl. the auto-generated {handle}.allauthor.com)
        "allauthor.com",
        "media.allauthor.com",
        # social / professional networks
        "facebook.com",
        "fb.com",
        "twitter.com",
        "x.com",
        "t.co",
        "instagram.com",
        "linkedin.com",
        "pinterest.com",
        "tiktok.com",
        "youtube.com",
        "reddit.com",
        "goodreads.com",
        "bookbub.com",
        "amazon.com",
        "amazon.co.uk",
        "smashwords.com",
        "barnesandnoble.com",
        "bn.com",
        "kobo.com",
        "apple.com",
        "books2read.com",
        # infrastructure / non-author
        "google.com",
        "googletagmanager.com",
        "w3.org",
        "schema.org",
        "jsdelivr.net",
        "cdnjs.cloudflare.com",
        "cloudflare.com",
        "allianceindependentauthors.org",
    }
)


@dataclass
class Settings:
    """Scraper settings. Defaults honour robots.txt."""

    # --- crawling politeness -------------------------------------------------
    # Default 2-5s random delay (3.5s +/- 43% jitter). 0 disables sleeping (test only).
    delay: float = 3.5
    # +/- fraction applied to `delay` (0.43 => ~2.0-5.0s).
    jitter: float = 0.43
    # 1 or 2 only. Concurrency >1 is rarely useful at a 500s delay.
    concurrency: int = 1
    user_agent: str = DEFAULT_USER_AGENT
    retries: int = 3
    backoff_base: float = 2.0  # seconds; doubles each retry
    timeout: float = 30.0

    # --- storage -------------------------------------------------------------
    data_dir: Path = field(default_factory=lambda: Path("data"))
    db_filename: str = "authorleads.sqlite3"
    cache_subdir: str = "cache"

    # --- filtering -----------------------------------------------------------
    target_countries: tuple[str, ...] = ("USA", "UK")
    scrape_personal_websites: bool = False
    browser_fallback: bool = False
    website_search_enabled: bool = False
    # Query a public search engine (no login, no API key) for the author's
    # published contact details and personal-site links.
    web_search_enabled: bool = False

    # --- optional LLM (Phase 3, disabled by default) -------------------------
    llm_enabled: bool = False
    llm_url: str = "http://127.0.0.1:8080"
    llm_model: str = "ggml-org/Qwen3.5-0.8B-GGUF"

    # --- Rust fetch layer (RUSTScrapling) ------------------------------------
    # Empty -> auto-resolve (env RUST_SCRAPER_BIN, packaged copy, dev target/).
    rust_scraper_bin: str = ""
    # auto -> escalate to headless Chrome only for JS-heavy/blocked pages.
    rust_scraper_browser: str = "auto"

    # --- dual LFM2 model layer (llama.cpp router mode) -----------------------
    # System 1 = fast triage + extraction; System 2 = escalation + synthesis.
    # Both are addressed by name through the single router endpoint at llm_url.
    lfm_pipeline_enabled: bool = False
    lfm_model_system1: str = "LFM2.5-350M-Q8_0"
    lfm_model_system2: str = "LFM2.5-1.2B-Instruct-Q4_K_M"
    lfm_max_tokens: int = 192
    # Directory holding both LFM2 GGUFs for the router. Empty -> auto-resolve
    # (AUTHORLEADS_MODELS_DIR env, <data_dir>/models, <exe dir>/models, ./models).
    lfm_models_dir: str = ""
    # Evaluation only: run the same input through this model and log a diff.
    lfm_debug_compare: bool = False
    lfm_debug_model: str = "ggml-org/Qwen3.5-0.8B-GGUF:Q8_0"

    # --- output --------------------------------------------------------------
    csv_filename: str = "authorleads.csv"

    # ------------------------------------------------------------------ paths
    @property
    def db_path(self) -> Path:
        return self.data_dir / self.db_filename

    @property
    def cache_dir(self) -> Path:
        return self.data_dir / self.cache_subdir

    @property
    def csv_path(self) -> Path:
        return self.data_dir / self.csv_filename

    @property
    def chat_model(self) -> str:
        """Model id the running llama-server actually serves for chat work.

        In LFM2 router mode the server only advertises the two LFM2 ids, so the
        ad-hoc LLM helpers (country classification, contact/website extraction,
        website verification) must address System 2 — the capable model —
        instead of the legacy standalone `llm_model`.
        """
        return self.lfm_model_system2 if self.lfm_pipeline_enabled else self.llm_model

    def ensure_dirs(self) -> None:
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.cache_dir.mkdir(parents=True, exist_ok=True)

    # --------------------------------------------------------------- serialize
    def to_dict(self) -> dict[str, Any]:
        d = asdict(self)
        d["data_dir"] = str(self.data_dir)
        return d

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "Settings":
        known = {f for f in cls.__dataclass_fields__}  # type: ignore[attr-defined]
        kwargs = {k: v for k, v in d.items() if k in known}
        if "data_dir" in kwargs:
            kwargs["data_dir"] = Path(kwargs["data_dir"])
        if "target_countries" in kwargs:
            kwargs["target_countries"] = tuple(kwargs["target_countries"])
        return cls(**kwargs)

    def validate(self) -> list[str]:
        """Return a list of human-readable problems (empty == ok)."""
        problems: list[str] = []
        if self.delay < 0:
            problems.append("delay must be >= 0")
        if self.delay > 0 and self.delay < 1.0:
            problems.append(
                f"delay={self.delay}s is below robots.txt Crawl-Delay:500 "
                "(set --delay 0 only for local testing)"
            )
        if self.concurrency < 1 or self.concurrency > 2:
            problems.append("concurrency must be 1 or 2 (spec allows max 1-2)")
        if self.retries < 0:
            problems.append("retries must be >= 0")
        return problems
