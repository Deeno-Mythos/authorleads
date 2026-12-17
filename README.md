# AuthorLeads

Scrapes author profiles from [allauthor.com](https://allauthor.com/) and exports
sales leads (authors in the USA/UK with **no** listed website) to CSV.

> **Compliance notes — read before running**
>
> * `robots.txt` does **not** disallow `/author/*`, but it sets
>   `Crawl-Delay:500` (500 **seconds** between requests) for all bots. The
>   default delay honours this. Override only for local testing.
> * allauthor's Terms prohibit using information obtained from the service to
>   "contact, advertise to, solicit, or sell to any member without their prior
>   explicit consent." You have acknowledged this risk; use the data
>   responsibly and obtain consent before outreach.
> * Never logs into any site. Never contacts Facebook, Instagram, X or
>   LinkedIn — social links are stored as the `allauthor.com/fb/…` redirect
>   URLs shown on the profile.

## Phases

| Phase | Status |
|---|---|
| 1. Python CLI + SQLite + CSV | ✅ done (20-profile sample approved) |
| 2. Tauri UI + in-process Rust scraper/store | ✅ built, verified |
| 3. Fetch + model layer (RUSTScrapling + dual LFM2) | ✅ done (CLI `--lfm`; UI toggle pending) |
| 4. Windows packaging | pending |

## Setup

```powershell
pip install -r requirements.txt
npm install
```

## Local stack: RUSTScrapling + dual LFM2 (System 1 / System 2)

Pages are fetched by the native Rust `rust-scraper` binary (RUSTScrapling, with
a headless-Chrome CDP fallback for JS-heavy pages) and extracted by two small
Liquid AI models served from **one** llama.cpp server in router mode. Python
Scrapling and the deterministic parser are no longer on this path.

### 1. Models

Put both GGUFs in one directory (`./models` by default):

```
models/LFM2.5-350M-Q8_0.gguf             # System 1 — triage + extraction
models/LFM2.5-1.2B-Instruct-Q4_K_M.gguf  # System 2 — escalation + synthesis
```

Qwen3.5-0.8B does **not** need to be on disk: the router pulls it from its HF
cache only when `--debug-compare` is used.

### 2. Start the router (one server, both models)

```powershell
llama-server --models-dir "<repo>\models" --host 127.0.0.1 --port 8080 `
  -c 2048 --jinja -cram 4096 --no-webui
```

* `--jinja` applies each GGUF's embedded chat template (required by the 1.2B
  model so messages render in its training format).
* `-c 2048` sets the per-model context. The System 1 prompt plus 1300 chars of
  URL-dense page text is ~1240 tokens, so a 1024-token window overflows; longer
  input is trimmed automatically.
* The desktop app launches this exact command itself (with `--no-webui`) when no
  router is already answering on port 8080.
* The router starts one worker per model behind the single OpenAI-compatible
  endpoint `http://127.0.0.1:8080`. Models are addressed by the `model` field:
  `LFM2.5-350M-Q8_0` (System 1) and `LFM2.5-1.2B-Instruct-Q4_K_M` (System 2).

Verify both are listed:

```powershell
curl http://127.0.0.1:8080/v1/models
```

### 3. Run a single test URL

```powershell
python -m authorleads.pipeline "https://allauthor.com/author/garyroe/"
```

It logs, per page: model used at each step, latency, whether escalation
happened, the final JSON, and any field that stayed `null` on both System 1 and
System 2. Add `--debug-compare` to also run Qwen3.5-0.8B on the same input and
print a per-field diff (evaluation only).

### 4. Run the scraper with the LFM2 pipeline

```powershell
python -m authorleads scrape --limit 20 --lfm
python -m authorleads scrape --limit 20 --lfm --debug-compare
```

Without `--lfm` the deterministic parser path runs as before. Both paths write
the same schema and database — only the fetch and extraction layers differ.

## Usage

### Desktop app (Phase 2)

```powershell
npm run tauri dev      # run from source (shares ./data with the CLI)
npm run build          # typecheck + production frontend bundle
```

The desktop app runs scraping, persistence, and enrichment inside the Rust
Tauri process. It keeps the established event names for the React UI:

```
┌─────────────┐ invoke command ┌─────────────────────────────┐
│  React UI   │ ─────────────► │ Rust Tauri + scraper + SQLite│
│             │ ◄───────────── │ event("sidecar")             │
└─────────────┘                 └─────────────────────────────┘
```

UI: **Start / Pause / Resume / Stop**, live progress + meters, results table
with search & country filter, field evidence, **Export CSV**, and a Settings panel
(delay, jitter, concurrency, retries, timeout, cap, countries, website search).
For a profile without a website, **Search web** opens a normal browser search
for the author. Paste a candidate into the Website URL column; the app fetches
the public page and saves it only if the local llama.cpp model verifies that
the page identifies that author. Private/local URLs, redirects, and pages the
model cannot verify are rejected. Verify saved links before using them.

### Lead review and evidence

Each extracted website, email, phone, and State / Region field records its
check status and source URL. Evidence distinguishes `found`, `not_found`,
`failed` (a check could not complete or a candidate did not validate), and
`not_checked`; the details view shows the extraction method and a short source
excerpt or error. Evidence is also included in CSV/XLSX exports. Existing
cached AllAuthor profiles are backfilled on startup without replacing
manually-edited fields.

**Enrich All Authors** rechecks cached AllAuthor profile HTML and checks each
stored author's own linked website for missing email, phone, and State / Region
data. It always checks the homepage plus same-site `/about` and `/contact`
pages first, then prioritizes relevant linked pages while respecting
`robots.txt`. When enabled, the local contact-extraction model receives labeled,
clean text from the checked pages in one pass; State / Region remains
deterministically extracted from explicit evidence. Enrichment does not reset
or replace stored rows and preserves manually edited fields. Profile records
without a local HTML cache are reported; their linked personal websites are
still checked when available. Email and phone extraction supports JSON-LD and common
`[at]` / `[dot]` obfuscation. State and UK-region results use explicit
addresses, structured data, or clear current-residence wording (for example,
"based in Georgia"). A curated city-to-state match is used only when a source
explicitly says the author calls that city home; locations are never inferred
from phone numbers or historical biography mentions.

Website discovery opens public search results for the user to review; it does
not automatically read Google AI Overviews or gather search-result links.
When a candidate URL is entered, verification compares its fetched page against
the author's existing book, country, profile links, and other known record
details. The local model must cite an exact quote from that candidate page, and
the app checks that quote against the fetched text before saving the URL.

The results toolbar includes a **Needs attention** queue for authors missing
email or phone, plus saved filter presets stored on this device. Exact matching
email addresses or normalized phone numbers show a duplicate warning; records
are never automatically merged. Live progress identifies the author, current
phase, checked page, and fields found.

### CLI (Phase 1)

```powershell
# Scrape 20 profiles at the robots.txt-compliant 500s delay
python -m authorleads scrape --limit 20

# Fast local test (DEVIATES from robots.txt — testing only)
python -m authorleads scrape --limit 20 --delay 0

# Export leads to CSV (UTF-8 with BOM, Excel-safe)
python -m authorleads export

# Inspect
python -m authorleads stats
python -m authorleads query --search stone --country USA
python -m authorleads query --all --limit 20

# Wipe db + HTML cache
python -m authorleads reset --yes

# Run the legacy Python JSON-lines server for CLI compatibility testing
python -m authorleads serve
```

### JSON-lines protocol

The optional Python JSON-lines server reads commands on **stdin** and writes
events on **stdout**. The desktop app no longer launches it.

```powershell
python -m authorleads serve
```

stdin:

```
{"id":1,"cmd":"start","delay":500,"concurrency":1,"limit":null,"countries":["USA","UK"]}
{"id":2,"cmd":"pause"}   {"id":3,"cmd":"resume"}   {"id":4,"cmd":"stop"}
{"id":5,"cmd":"stats"}   {"id":6,"cmd":"query","all":true}
{"id":7,"cmd":"export"}  {"id":8,"cmd":"shutdown"}
```

stdout:

```
{"event":"ready","version":"0.1.0","db":"..."}
{"event":"state","state":"running"}
{"event":"start","delay":500,...}
{"event":"record","record":{...}}
{"event":"progress","pages":3,"leads":1,...}
{"event":"error","message":"...","source_url":"..."}
{"event":"done","stats":{...}}
{"event":"response","id":5,"ok":true,"data":{...}}
```

## Tests

```powershell
python -m tests.test_filters        # country normalisation + lead decision
python -m tests.test_exporter       # CSV columns, BOM, no fabrication
python -m tests.test_parser         # selectors, domain regex, socials
python -m tests.test_bio_website    # ownership cue vs publication list
python test_sidecar.py              # full sidecar protocol (37 assertions)
```

## Architecture decisions

**The Tauri app owns its SQLite connection in Rust.** The Rust store preserves
the existing schema and merge rules, and serializes access through one
connection. The Python CLI remains available as a standalone tool and shares
the same database format.

**Pause is cooperative and delay-safe.** `Controller.wait()` sleeps in 200 ms
slices, so a Pause lands within a beat and no new request fires while paused.
The crawl-delay deadline is absolute, so pausing can never cause a *faster*
request than robots.txt allows.

## Data model

SQLite at `data/authorleads.sqlite3` (WAL). The Tauri app uses the native
Rust store; standalone Python CLI commands use the same compatible schema.

| Table | Purpose |
|---|---|
| `authors` | every parsed profile, `is_lead=1` marks a qualifying lead |
| `fetch_log` | per-URL fetch outcome (cache hit, status, error) |
| `needs_review` | ambiguous records for manual/LLM review (Phase 3) |
| `meta` | key/value run state |

Raw profile and linked-microsite HTML is cached in `data/cache/<sha1>.html`,
so each URL is reused on later runs. Progress is committed after **every**
profile — pause/crash/resume never restarts from zero.

## Field extraction (verified against live pages)

| Field | Source |
|---|---|
| `name` | `<h1 class="product_title" itemprop="name">` |
| `country` | `<li>Country: <span itemprop='nationality'>…</span></li>` → normalised to USA/UK/OTHER/UNKNOWN |
| `state_region` | explicitly labelled State/Region/Location/Address, or a state/UK constituent country in a current residence phrase in the biography; blank when not stated |
| `facebook` / `instagram` / `x` / `linkedin` | `allauthor.com/fb|insta|tw|ln/{id}/` redirect links in the Contact tab, stored verbatim |
| `listed_website` | external `<a href>` or owned domain in the bio; otherwise, the author's `{handle}.allauthor.com` microsite |
| `website_url` | external website found on the profile or its linked AllAuthor microsite; also accepts a user-selected search result verified by the local LLM; otherwise falls back to `listed_website` |
| `phone` | labelled phone text only, via `phonenumbers` → E.164; raw text kept in `notes` on failure |
| `email` | labelled email only, via `email-validator` (syntax, no DNS) |
| `source_url` | profile URL (UNIQUE → dedupe) |
| `scraped_at` | UTC ISO-8601 |

### Known data reality

* **No profile exposes a phone number or email address.** The Contact tab is a
  login-gated form plus social redirect links. `phone`/`email` are therefore
  expected to be empty; extraction is implemented defensively so a markup
  change is caught rather than silently missed. Nothing is ever fabricated.

## CSV

Exports include author name, book title, contact, social profiles, country,
website URL, source URL, and scrape time. CSV is UTF-8 **with
BOM** (`utf-8-sig`) so Excel opens it correctly. Missing values are empty strings.

## Tests

```powershell
python -m tests.test_filters
python -m tests.test_website_search
python -m tests.test_exporter
```
