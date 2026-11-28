//! `furrowly import ...`: bookmarks, history, files, feeds and API sources.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use furrowly_core::config::{Config, config_dir};
use furrowly_core::engine::{Engine, ImportReport};
use furrowly_core::feeds::parse_opml;
use furrowly_core::imports::profiles::{Browser, Profile, current_os, discover_profiles};
use furrowly_core::imports::{
    FileFormat, ImportItem, ImportKind, chromium, detect_format, firefox, netscape, pocket,
    raindrop, safari,
};

use crate::{UsageError, manage, unix_now};

/// Largest import file read into memory.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Name of the config file inside the config directory (mirrors `Config::load`).
const CONFIG_FILE: &str = "furrowly.toml";

#[derive(Subcommand)]
pub enum ImportSource {
    /// Bookmarks (and, with --history, recent history) from installed browsers.
    Browser {
        /// chrome, chromium, edge, brave, vivaldi, opera, arc, firefox, safari or all.
        #[arg(long, default_value = "all", value_name = "NAME")]
        browser: String,
        /// Only the profile with this name.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Also import browsing history (needs imports.allow_history = true in the config).
        #[arg(long)]
        history: bool,
        /// Queue the links without fetching them now.
        #[arg(long)]
        no_crawl: bool,
    },
    /// A bookmarks export: Netscape HTML, Chrome JSON, Pocket or Raindrop CSV, or OPML feeds.
    File {
        path: PathBuf,
        /// Queue the links without fetching them now.
        #[arg(long)]
        no_crawl: bool,
    },
    /// Raindrop.io bookmarks (token from `furrowly secret set raindrop`).
    Raindrop {
        /// Queue the links without fetching them now.
        #[arg(long)]
        no_crawl: bool,
    },
    /// Starred GitHub repositories.
    Github {
        /// A public account; default is the token's own.
        #[arg(long)]
        user: Option<String>,
        /// Queue the links without fetching them now.
        #[arg(long)]
        no_crawl: bool,
    },
    /// Follow a feed (RSS, Atom or JSON Feed); `crawl` polls it.
    Feed { url: String },
}

/// Exit 2 unless `imports.allow_history` is on. Runs before any browser database is found.
pub fn check_history_allowed(config: &Config, config_path: Option<&Path>) -> Result<()> {
    if config.imports.allow_history {
        return Ok(());
    }
    let path = config_path.map_or_else(|| config_dir().join(CONFIG_FILE), Path::to_path_buf);
    Err(UsageError(format!(
        "browser history import is off. History is private, so it needs your consent: set \
         `allow_history = true` under `[imports]` (imports.allow_history) in {} and run again",
        path.display()
    ))
    .into())
}

pub async fn run(engine: &Engine, config: &Config, source: ImportSource) -> Result<()> {
    match source {
        ImportSource::Browser {
            browser,
            profile,
            history,
            no_crawl,
        } => {
            let since = unix_now() - i64::from(config.imports.history_days) * 86_400;
            let items = read_browsers(&browser, profile.as_deref(), history, since)?;
            finish(engine, engine.import(items).await?, no_crawl).await
        }
        ImportSource::File { path, no_crawl } => {
            finish(engine, engine.import(read_file(&path)?).await?, no_crawl).await
        }
        ImportSource::Raindrop { no_crawl } => {
            finish(engine, engine.import_raindrop().await?, no_crawl).await
        }
        ImportSource::Github { user, no_crawl } => {
            finish(
                engine,
                engine.import_github(user.as_deref()).await?,
                no_crawl,
            )
            .await
        }
        ImportSource::Feed { url } => {
            let items = vec![feed_item(url)];
            finish(engine, engine.import(items).await?, true).await
        }
    }
}

/// Prints the import report, then fetches the new links unless told not to.
async fn finish(engine: &Engine, report: ImportReport, no_crawl: bool) -> Result<()> {
    println!("{}", report_line(&report));
    if no_crawl {
        return Ok(());
    }
    manage::crawl_foreground(engine, None, false).await
}

fn report_line(report: &ImportReport) -> String {
    format!(
        "import: seen {}, queued {}, duplicates {}, skipped {} (credentials), {} (blocked), \
         {} (other), feeds added {}",
        report.seen,
        report.enqueued,
        report.duplicates,
        report.skipped_credentials,
        report.skipped_blocked,
        report.skipped_other,
        report.feeds_added
    )
}

fn feed_item(url: String) -> ImportItem {
    ImportItem {
        url,
        title: None,
        tags: Vec::new(),
        added_at: None,
        kind: ImportKind::Feed,
    }
}

fn read_file(path: &Path) -> Result<Vec<ImportItem>> {
    let mut file = std::fs::File::open(path).context("cannot read the import file")?;
    let meta = file.metadata().context("cannot read the import file")?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        bail!("the import file is not a regular file under {MAX_FILE_BYTES} bytes");
    }
    let mut bytes = Vec::new();
    // Bounded again at read time: the file may grow after the metadata check.
    file.by_ref()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("cannot read the import file")?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("the import file is larger than {MAX_FILE_BYTES} bytes");
    }
    let Some(format) = detect_format(path, &bytes) else {
        return Err(UsageError(
            "unrecognized import file (expected Netscape HTML, Chrome Bookmarks JSON, Pocket or \
             Raindrop CSV, or OPML)"
                .to_owned(),
        )
        .into());
    };
    Ok(match format {
        FileFormat::NetscapeHtml => netscape::parse_netscape_html(&String::from_utf8_lossy(&bytes)),
        FileFormat::PocketCsv => pocket::parse_pocket_csv(&bytes)?,
        FileFormat::RaindropCsv => raindrop::parse_raindrop_csv(&bytes)?,
        FileFormat::ChromiumJson => chromium::read_chromium_bookmarks(path)?,
        FileFormat::Opml => parse_opml(&bytes)
            .map_err(|error| anyhow::anyhow!("invalid OPML file: {error}"))?
            .into_iter()
            .map(|url| feed_item(url.to_string()))
            .collect(),
    })
}

/// Bookmarks (and history when `history`) from every matching discovered profile. A profile
/// that cannot be read is reported on stderr and skipped, so one locked browser does not stop
/// the rest.
fn read_browsers(
    browser: &str,
    profile: Option<&str>,
    history: bool,
    since: i64,
) -> Result<Vec<ImportItem>> {
    let wanted = if browser.eq_ignore_ascii_case("all") {
        None
    } else {
        Some(browser.parse::<Browser>().map_err(UsageError)?)
    };
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("cannot locate the home directory")?;
    let profiles: Vec<Profile> =
        discover_profiles(current_os(), &home, &|key| std::env::var(key).ok())
            .into_iter()
            .filter(|p| wanted.is_none_or(|b| b == p.browser))
            .filter(|p| profile.is_none_or(|name| p.name.eq_ignore_ascii_case(name)))
            .collect();
    if profiles.is_empty() {
        bail!("no matching browser profiles found");
    }
    let (mut items, mut failed) = (Vec::new(), false);
    for profile in &profiles {
        for (what, result) in read_profile(profile, history, since) {
            match result {
                Ok(mut found) => items.append(&mut found),
                Err(error) => {
                    failed = true;
                    eprintln!(
                        "warning: {:?} profile {}: {what}: {error}",
                        profile.browser,
                        manage::clean(&profile.name)
                    );
                }
            }
        }
    }
    if items.is_empty() && failed {
        bail!("nothing could be read from the selected browsers");
    }
    Ok(items)
}

type Pending = (
    &'static str,
    Result<Vec<ImportItem>, furrowly_core::imports::ImportError>,
);

/// Reads the files that exist in one profile. History is only touched when `history` is set
/// (the caller has already checked consent).
fn read_profile(profile: &Profile, history: bool, since: i64) -> Vec<Pending> {
    let mut reads: Vec<Pending> = Vec::new();
    let dir = &profile.dir;
    match profile.browser {
        Browser::Firefox => {
            if dir.join("places.sqlite").is_file() {
                reads.push(("bookmarks", firefox::read_firefox_bookmarks(dir)));
                if history {
                    reads.push(("history", firefox::read_firefox_history(dir, since)));
                }
            }
        }
        Browser::Safari => {
            let bookmarks = dir.join("Bookmarks.plist");
            if bookmarks.is_file() {
                reads.push(("bookmarks", safari::read_safari_bookmarks(&bookmarks)));
            }
            let visits = dir.join("History.db");
            if history && visits.is_file() {
                reads.push(("history", safari::read_safari_history(&visits, since)));
            }
        }
        _ => {
            let bookmarks = dir.join("Bookmarks");
            if bookmarks.is_file() {
                reads.push(("bookmarks", chromium::read_chromium_bookmarks(&bookmarks)));
            }
            let visits = dir.join("History");
            if history && visits.is_file() {
                reads.push(("history", chromium::read_chromium_history(&visits, since)));
            }
        }
    }
    reads
}
