//! `furrowly dataset`: build a table of entities from search results and pages. The job runs
//! in the core (`furrowly serve`); these commands queue it, read the table and cancel it.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use furrowly_core::config::Config;
use furrowly_core::engine::Engine;
use furrowly_core::types::Caller;
use furrowly_core::types::RenderMode;
use furrowly_core::types::{DEFAULT_MAX_SECONDS, DatasetSpec, DatasetView};
use furrowly_core::types::{JobKind, JobStatus, JobsError};
use furrowly_core::types::{
    dataset_json_value as json_value, sanitize_csv_cell as sanitize, write_dataset_csv as write_csv,
};
use serde_json::{Map, Value, json};

use crate::manage::{clean, parse_since};
use crate::{UsageError, serve};

/// Time between progress checks of `--wait`.
const WAIT_POLL: Duration = Duration::from_secs(1);
/// How long past `max_seconds` `--wait` keeps waiting for a core to run the job.
const WAIT_SLACK: Duration = Duration::from_secs(120);

#[derive(Subcommand)]
pub enum DatasetAction {
    /// Queue a table of entities built from searches and pages.
    Start(StartArgs),
    /// Show a dataset's state.
    Status { id: String },
    /// Write a dataset as CSV or JSON.
    Export(ExportArgs),
    /// Cancel a running dataset (the rows found so far stay readable).
    Cancel { id: String },
}

#[derive(Args)]
pub struct StartArgs {
    /// What the table is about.
    description: String,
    /// The field that identifies a row (one of the --field names, type string).
    #[arg(long, value_name = "NAME")]
    key: String,
    /// A column as name:type (string, number, integer, boolean or url); repeatable.
    #[arg(long = "field", value_name = "NAME:TYPE", required = true)]
    fields: Vec<String>,
    /// A search that finds pages (repeatable; default: the description).
    #[arg(long = "query", value_name = "Q")]
    queries: Vec<String>,
    /// A page to start from (repeatable).
    #[arg(long = "seed", value_name = "URL")]
    seeds: Vec<String>,
    /// Stop after this many rows (1 to 1000, default 100).
    #[arg(long, value_name = "N")]
    max_rows: Option<u32>,
    /// Stop after this many page fetches (1 to 2000, default 200).
    #[arg(long, value_name = "N")]
    max_fetches: Option<u32>,
    /// Stop after this long: 15m, 1h (1 minute to 1 hour, default 15m).
    #[arg(long, value_name = "DURATION")]
    max_time: Option<String>,
    /// Let a configured LLM fill fields the page markup does not give.
    #[arg(long)]
    llm: bool,
    /// Wait for the job to finish, with progress on stderr.
    #[arg(long)]
    wait: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Format {
    Csv,
    Json,
}

#[derive(Args)]
pub struct ExportArgs {
    id: String,
    #[arg(long, value_enum, default_value = "csv")]
    format: Format,
    /// Leave out where each cell came from.
    #[arg(long)]
    no_sources: bool,
    /// Write to this file instead of the terminal (refused if it exists).
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,
    /// With --out: overwrite an existing regular file.
    #[arg(long, requires = "out")]
    force: bool,
}

/// `name:type` fields as a JSON Schema object.
fn schema(fields: &[String]) -> Result<Value, UsageError> {
    let mut props = Map::new();
    for field in fields {
        let bad = || UsageError(format!("invalid --field {field:?}: use NAME:TYPE"));
        let (name, ty) = field.rsplit_once(':').ok_or_else(bad)?;
        if name.is_empty() {
            return Err(bad());
        }
        let prop = match ty {
            "string" | "number" | "integer" | "boolean" => json!({"type": ty}),
            "url" => json!({"type": "string", "format": "uri"}),
            _ => {
                return Err(UsageError(format!(
                    "invalid --field {field:?}: type must be string, number, integer, boolean or url"
                )));
            }
        };
        if props.insert(name.to_owned(), prop).is_some() {
            return Err(UsageError(format!("--field {name:?} given twice")));
        }
    }
    Ok(json!({"type": "object", "properties": props}))
}

fn spec(args: StartArgs) -> Result<DatasetSpec, UsageError> {
    let max_seconds = args
        .max_time
        .map(|text| {
            parse_since(&text).map(i64::unsigned_abs).map_err(|_| {
                UsageError(format!(
                    "invalid --max-time {text:?}: use a number then m or h (15m, 1h)"
                ))
            })
        })
        .transpose()?;
    Ok(DatasetSpec {
        description: args.description,
        queries: args.queries,
        seed_urls: args.seeds,
        schema: schema(&args.fields)?,
        key: args.key,
        filters: Default::default(),
        max_rows: args.max_rows,
        max_fetches: args.max_fetches,
        max_seconds,
        follow_links: true,
        use_llm: args.llm,
        selectors: Default::default(),
        render: RenderMode::Never,
    })
}

/// Invalid input and refusals (over a cap, bad schema, unknown id) exit 2.
fn jobs_error(error: JobsError) -> anyhow::Error {
    match error {
        JobsError::Invalid(message) => UsageError(message).into(),
        JobsError::NotFound => UsageError("not found: no such dataset".to_owned()).into(),
        other => other.into(),
    }
}

pub async fn run(
    engine: &Engine,
    config: &Config,
    config_arg: Option<&Path>,
    action: DatasetAction,
) -> Result<()> {
    match action {
        DatasetAction::Start(args) => start(engine, config, config_arg, args).await,
        DatasetAction::Status { id } => {
            let view = view(engine, &id).await?;
            println!("id: {}", view.id);
            println!("status: {}", view.status.as_str());
            println!("{}", progress(&view));
            if let Some(stopped) = &view.stopped {
                println!("{}", clean(stopped));
            }
            for notice in &view.notices {
                println!("notice: {}", clean(notice));
            }
            Ok(())
        }
        DatasetAction::Export(args) => export(engine, args).await,
        DatasetAction::Cancel { id } => {
            view(engine, &id).await?;
            if !engine
                .cancel_job(&id, &Caller::local())
                .await
                .map_err(jobs_error)?
            {
                bail!("the dataset already finished");
            }
            println!("Cancelled dataset {id}");
            Ok(())
        }
    }
}

/// The dataset `id`; any other job is not found.
async fn view(engine: &Engine, id: &str) -> Result<DatasetView> {
    let job = engine.job(id, &Caller::local()).await.map_err(jobs_error)?;
    if job.is_none_or(|j| j.kind != JobKind::Dataset) {
        return Err(jobs_error(JobsError::NotFound));
    }
    engine
        .dataset(id, &Caller::local())
        .await
        .map_err(jobs_error)?
        .ok_or_else(|| jobs_error(JobsError::NotFound))
}

fn progress(view: &DatasetView) -> String {
    format!(
        "{} rows, {} pages fetched, {} failed, {} pending",
        view.dataset.rows.len(),
        view.fetched,
        view.failed,
        view.pending
    )
}

async fn start(
    engine: &Engine,
    config: &Config,
    config_arg: Option<&Path>,
    args: StartArgs,
) -> Result<()> {
    let wait = args.wait;
    let spec = spec(args)?;
    let max_seconds = spec.max_seconds.unwrap_or(DEFAULT_MAX_SECONDS);
    let id = engine
        .start_dataset(spec, &Caller::local())
        .await
        .map_err(jobs_error)?;
    println!("Started dataset {id}");
    #[cfg(debug_assertions)]
    {
        // Tests must not leave a core behind.
        if std::env::var_os("FURROWLY_TEST_NO_DETACH").is_some() {
            return finish(engine, &id, wait, max_seconds).await;
        }
    }
    if let Err(error) = serve::detach(config, config_arg).await {
        eprintln!(
            "warning: no core is running, so this dataset is not built until you run \"furrowly serve\""
        );
        return Err(error);
    }
    finish(engine, &id, wait, max_seconds).await
}

async fn finish(engine: &Engine, id: &str, wait: bool, max_seconds: u64) -> Result<()> {
    if !wait {
        println!("Read it with: furrowly dataset export {id} --format csv");
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(max_seconds) + WAIT_SLACK;
    let mut last = String::new();
    loop {
        let view = view(engine, id).await?;
        let line = progress(&view);
        if line != last {
            eprintln!("{line}");
            last = line;
        }
        match view.status {
            JobStatus::Queued | JobStatus::Running | JobStatus::Interrupted => {}
            JobStatus::Failed => {
                let notices: Vec<String> = view.notices.iter().map(|n| clean(n)).collect();
                bail!("the dataset job failed: {}", notices.join("; "));
            }
            JobStatus::Cancelled => bail!(
                "the dataset was cancelled after {} rows",
                view.dataset.rows.len()
            ),
            JobStatus::Completed => {
                println!(
                    "Dataset {id} {}: {} rows",
                    view.status.as_str(),
                    view.dataset.rows.len()
                );
                if let Some(stopped) = &view.stopped {
                    println!("{}", clean(stopped));
                }
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "gave up waiting; is a core running (furrowly serve)? Check with \"furrowly dataset status {id}\""
            );
        }
        tokio::time::sleep(WAIT_POLL).await;
    }
}

async fn export(engine: &Engine, args: ExportArgs) -> Result<()> {
    let mut dataset = view(engine, &args.id).await?.dataset;
    sanitize(&mut dataset);
    let with_sources = !args.no_sources;
    let mut out: Box<dyn Write> = match &args.out {
        Some(path) => Box::new(BufWriter::new(open_out(path, args.force)?)),
        None => Box::new(BufWriter::new(std::io::stdout().lock())),
    };
    match args.format {
        Format::Csv => write_csv(&dataset, with_sources, &mut out)?,
        Format::Json => {
            serde_json::to_writer_pretty(&mut out, &json_value(&dataset, with_sources))?;
            writeln!(out)?;
        }
    }
    out.flush()?;
    Ok(())
}

/// Creates the file (mode 0600 on unix); an existing path is refused unless `force` and it is
/// a regular file. On unix the open itself refuses a symlink, so a swap after the check loses.
fn open_out(path: &Path, force: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if force && meta.file_type().is_file() => options.truncate(true),
        Ok(_) => {
            return Err(UsageError(format!(
                "{} exists; pass --force to overwrite a regular file",
                path.display()
            ))
            .into());
        }
        Err(_) => options.create_new(true),
    };
    options.open(path).map_err(|error| {
        UsageError(format!("cannot write {}: {}", path.display(), error.kind())).into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn field_types_map_to_schema() {
        let s = schema(&fields(&[
            "name:string",
            "n:number",
            "i:integer",
            "b:boolean",
            "site:url",
        ]))
        .unwrap();
        assert_eq!(s["properties"]["name"], json!({"type": "string"}));
        assert_eq!(s["properties"]["n"], json!({"type": "number"}));
        assert_eq!(s["properties"]["i"], json!({"type": "integer"}));
        assert_eq!(s["properties"]["b"], json!({"type": "boolean"}));
        assert_eq!(
            s["properties"]["site"],
            json!({"type": "string", "format": "uri"})
        );
    }

    #[test]
    fn bad_fields_are_usage_errors() {
        for bad in [
            &["name"][..],
            &[":string"],
            &["a:text"],
            &["a:string", "a:integer"],
        ] {
            assert!(schema(&fields(bad)).is_err(), "{bad:?}");
        }
    }
}
