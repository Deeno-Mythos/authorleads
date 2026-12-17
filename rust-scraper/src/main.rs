//! rust-scraper CLI — a thin wrapper over the [`rust_scraper`] library.
//!
//! Usage:
//!   rust-scraper fetch <URL> [--json] [--browser auto|always|never] ...
//!   rust-scraper extract [--base-url URL] [--html-file PATH]   (HTML on stdin)
//!
//! The implementation lives in `src/lib.rs` so the Tauri binary can depend on
//! it directly instead of shelling out.

use std::io::Read as _;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use rust_scraper::{BrowserMode, HttpMethod, ScrapeOptions};

#[derive(Parser)]
#[command(
    name = "rust-scraper",
    version,
    about = "RUSTScrapling fetch + clean Markdown (HTTP, CDP-Chrome fallback)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Fetch one URL and print clean Markdown (or JSON with --json).
    Fetch(FetchArgs),
    /// Parse raw HTML into DOM primitives (no network). Reads stdin unless
    /// --html-file is given; prints one JSON object.
    Extract(ExtractArgs),
}

#[derive(Args)]
struct FetchArgs {
    /// Absolute URL to fetch.
    url: String,

    /// HTTP method for the plain-HTTP path (browser fallback always uses GET).
    #[arg(long, value_enum, default_value_t = HttpMethod::Get)]
    method: HttpMethod,

    /// Raw request body for POST (form-encoded, e.g. "a=1&b=2").
    #[arg(long)]
    data: Option<String>,

    /// Extra request header, "Name: value". Repeatable.
    #[arg(long = "header", value_name = "NAME: VALUE")]
    headers: Vec<String>,

    /// Per-request timeout in seconds.
    #[arg(long, default_value_t = 30)]
    timeout: u64,

    /// Transport-level retries for the HTTP path.
    #[arg(long, default_value_t = 2)]
    retries: u32,

    /// Fixed User-Agent (defaults to a desktop Chrome UA).
    #[arg(long)]
    user_agent: Option<String>,

    /// When to fall back to headless Chrome.
    #[arg(long, value_enum, default_value_t = BrowserMode::Auto)]
    browser: BrowserMode,

    /// Path to the Chrome/Chromium executable for the CDP fallback.
    #[arg(long, default_value = rust_scraper::DEFAULT_CHROME)]
    chrome: String,

    /// Restrict Markdown extraction to elements matching this CSS selector.
    #[arg(long)]
    selector: Option<String>,

    /// Convert only the document `<body>` (drops nav/footer noise).
    #[arg(long, default_value_t = false)]
    main_content_only: bool,

    /// Emit a single JSON object instead of raw Markdown.
    #[arg(long, default_value_t = false)]
    json: bool,

    /// Include the raw HTML body in the JSON output (for the legacy parser
    /// path). Ignored unless --json is set.
    #[arg(long, default_value_t = false)]
    html: bool,

    /// Also write the Markdown to this file.
    #[arg(long)]
    out: Option<PathBuf>,
}

impl From<FetchArgs> for ScrapeOptions {
    fn from(args: FetchArgs) -> Self {
        ScrapeOptions {
            url: args.url,
            method: args.method,
            data: args.data,
            headers: args.headers,
            timeout: args.timeout,
            retries: args.retries,
            user_agent: args.user_agent,
            browser: args.browser,
            chrome: args.chrome,
            selector: args.selector,
            main_content_only: args.main_content_only,
            want_html: args.html,
        }
    }
}

#[derive(Args)]
struct ExtractArgs {
    /// Read the HTML from this file instead of stdin.
    #[arg(long)]
    html_file: Option<PathBuf>,

    /// URL the HTML came from; used to resolve relative hrefs.
    #[arg(long)]
    base_url: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Fetch(args) => fetch_command(args).await,
        Cmd::Extract(args) => extract_command(args),
    }
}

/// Parse raw HTML (stdin or `--html-file`) into DOM primitives for the
/// Python parser. No network access.
fn extract_command(args: ExtractArgs) -> Result<()> {
    let html = match &args.html_file {
        Some(path) => std::fs::read_to_string(path)?,
        None => {
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf)?;
            buf
        }
    };
    let base = args.base_url.unwrap_or_default();
    let out = rust_scraper::extract_dom(&html, &base);
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}

async fn fetch_command(args: FetchArgs) -> Result<()> {
    let out_path = args.out.clone();
    let want_json = args.json;

    let output = rust_scraper::fetch(&ScrapeOptions::from(args)).await;

    if let Some(path) = &out_path {
        if let Err(err) = std::fs::write(path, &output.markdown) {
            eprintln!("warning: could not write --out {}: {err}", path.display());
        }
    }

    if want_json {
        println!("{}", serde_json::to_string(&output)?);
    } else {
        print!("{}", output.markdown);
        if let Some(err) = &output.error {
            eprintln!("\n[rust-scraper] error: {err}");
        }
    }

    Ok(())
}
