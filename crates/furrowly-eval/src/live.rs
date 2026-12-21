//! Live track: seeded queries, blind pooled judging and feedback export.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions, IndexOutcome, Mode, SearchRequest};
use furrowly_core::research::sanitize;
use rand::SeedableRng;
use rand::seq::SliceRandom;
use rand_chacha::ChaCha8Rng;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::metrics::{EvalError, Qrels, Runs, write_trec_run};

/// Documents pooled per query for judging.
pub const JUDGE_K: usize = 10;
/// Fixed shuffle seed, so every judge restart asks the same order.
pub const JUDGE_SEED: u64 = 42;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum LiveSystem {
    MetasearchBaseline,
    FurrowlyHybrid,
    FurrowlyHybridRerank,
}

impl LiveSystem {
    pub fn name(self) -> &'static str {
        match self {
            LiveSystem::MetasearchBaseline => "metasearch-baseline",
            LiveSystem::FurrowlyHybrid => "furrowly-hybrid",
            LiveSystem::FurrowlyHybridRerank => "furrowly-hybrid-rerank",
        }
    }

    fn mode(self) -> Mode {
        match self {
            LiveSystem::MetasearchBaseline => Mode::Live,
            LiveSystem::FurrowlyHybrid | LiveSystem::FurrowlyHybridRerank => Mode::Hybrid,
        }
    }
}

fn engine_error(error: furrowly_core::engine::EngineError) -> EvalError {
    EvalError::Engine(error.public_message())
}

/// Overrides the Tavily key file's default path, `~/.config/furrowly-eval/tavily.key`.
const TAVILY_KEY_FILE_ENV: &str = "FURROWLY_EVAL_TAVILY_KEY_FILE";

fn tavily_key_file() -> Option<PathBuf> {
    std::env::var_os(TAVILY_KEY_FILE_ENV)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".config/furrowly-eval/tavily.key"))
        })
}

/// Furrowly configures no provider by default, so the live track brings its own: Tavily, keyed
/// from `key_file`. A missing or empty file means no provider; a file that exists but cannot be
/// read is its own error. The key is never printed.
fn tavily_provider(key_file: Option<&Path>) -> Result<ProviderConfig, EvalError> {
    let Some(path) = key_file else {
        return Err(EvalError::NoProvider);
    };
    let key = match fs::read_to_string(path) {
        Ok(key) => key.trim().to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(EvalError::NoProvider);
        }
        Err(error) => {
            return Err(EvalError::KeyFileUnreadable {
                path: path.display().to_string(),
                reason: error.kind().to_string(),
            });
        }
    };
    if key.is_empty() {
        return Err(EvalError::NoProvider);
    }
    Ok(ProviderConfig::Tavily { api_key: key })
}

/// Fails fast without a provider, rather than seeding or scoring zero live results.
fn config(data_dir: &Path, system: LiveSystem) -> Result<Config, EvalError> {
    let mut config = Config {
        data_dir: data_dir.to_path_buf(),
        providers: vec![tavily_provider(tavily_key_file().as_deref())?],
        ..Config::default()
    };
    config.rerank.enabled = system == LiveSystem::FurrowlyHybridRerank;
    Ok(config)
}

/// Opens the engine with pages parsed in this process: `Engine::open` would spawn this binary
/// with `__worker`, a subcommand only the `furrowly` CLI has. Dev-only tool, trusted queries.
async fn open_engine(config: Config) -> Result<Engine, furrowly_core::engine::EngineError> {
    Engine::open_with_options(config, EngineOptions::default()).await
}

/// Read one query per line; ids are `L01`, `L02`, … in file order.
pub fn read_queries(path: &Path) -> Result<Vec<(String, String)>, EvalError> {
    let text = fs::read_to_string(path)?;
    let mut queries = Vec::new();
    for line in text.lines() {
        let query = line.trim();
        if query.is_empty() {
            continue;
        }
        queries.push((format!("L{:02}", queries.len() + 1), query.to_owned()));
    }
    Ok(queries)
}

/// Search every query live and index each result, simulating an agent that read them.
///
/// A per-URL index failure is reported and counted, not fatal, so one dead page cannot stop
/// the seed. Counts go to stderr; the return value is the number of indexed pages.
pub async fn seed(queries: &[(String, String)], data_dir: &Path) -> Result<u32, EvalError> {
    let engine = open_engine(config(data_dir, LiveSystem::MetasearchBaseline)?)
        .await
        .map_err(engine_error)?;
    let mut indexed = 0;
    let mut skipped = 0;
    let mut failed = 0;
    for (_, query) in queries {
        let response = engine
            .search(SearchRequest::new(query, Mode::Live, JUDGE_K))
            .await
            .map_err(engine_error)?;
        for result in response.results {
            match engine.index_url(result.url.as_str()).await {
                Ok(IndexOutcome::Indexed) => indexed += 1,
                Ok(_) => skipped += 1,
                Err(error) => {
                    eprintln!("seed: {} failed: {}", result.url, error.public_message());
                    failed += 1;
                }
            }
        }
    }
    eprintln!("seed: {indexed} indexed, {skipped} skipped, {failed} failed");
    Ok(indexed)
}

/// Run one system over every query and return the top-10 canonical URLs per query.
pub async fn run(
    system: LiveSystem,
    queries: &[(String, String)],
    data_dir: &Path,
) -> Result<Runs, EvalError> {
    let engine = open_engine(config(data_dir, system)?)
        .await
        .map_err(engine_error)?;
    let mut runs = Runs::new();
    for (qid, query) in queries {
        let response = engine
            .search(SearchRequest::new(query, system.mode(), JUDGE_K))
            .await
            .map_err(engine_error)?;
        if system == LiveSystem::FurrowlyHybridRerank {
            // A reranker notice means this query fell back to BM25 order, which would make
            // this system silently equal to plain hybrid. Refuse to write such a run.
            if let Some(notice) = response.notices.iter().find(|n| n.starts_with("Reranker")) {
                return Err(EvalError::Rerank(format!("{qid}: {notice}")));
            }
        }
        let docs = response
            .results
            .iter()
            .map(|result| result.url.to_string())
            .collect();
        runs.insert(qid.clone(), docs);
    }
    Ok(runs)
}

pub fn write_run(path: &Path, runs: &Runs, system: LiveSystem) -> Result<(), EvalError> {
    write_trec_run(path, runs, system.name())
}

/// Union of each run's top `k` docs per query, deduped and shuffled with `seed`.
pub fn pool(runs: &[Runs], k: usize, seed: u64) -> BTreeMap<String, Vec<String>> {
    let mut union: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for run in runs {
        for (qid, docs) in run {
            let entry = union.entry(qid.clone()).or_default();
            entry.extend(docs.iter().take(k).cloned());
        }
    }
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut pooled = BTreeMap::new();
    for (qid, docs) in union {
        let mut docs: Vec<String> = docs.into_iter().collect();
        docs.shuffle(&mut rng);
        pooled.insert(qid, docs);
    }
    pooled
}

fn read_judged(path: &Path) -> Result<BTreeSet<(String, String)>, EvalError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeSet::new());
        }
        Err(error) => return Err(error.into()),
    };
    let mut judged = BTreeSet::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        match (fields.next(), fields.next(), fields.next()) {
            (Some(qid), Some(url), Some(_)) => {
                judged.insert((qid.to_owned(), url.to_owned()));
            }
            _ => return Err(EvalError::Parse(format!("bad judgment line: {line}"))),
        }
    }
    Ok(judged)
}

fn db_error(error: rusqlite::Error) -> EvalError {
    EvalError::Parse(format!("feedback db: {error}"))
}

fn title_of(conn: Option<&Connection>, url: &str) -> Option<String> {
    conn?
        .query_row("SELECT title FROM documents WHERE url = ?1", [url], |row| {
            row.get(0)
        })
        .ok()
}

/// One pooled pair for an external judge. No system label or rank, so judging stays blind.
#[derive(serde::Serialize)]
struct PoolEntry<'a> {
    qid: &'a str,
    query: &'a str,
    url: &'a str,
    title: Option<String>,
    excerpt: Option<String>,
}

/// Write the blind pool as `out` (JSON lines) and `out` with the `.tsv` extension (`qid<TAB>url`),
/// both in the shuffled pooled order. Title and excerpt come from the read-only index at `db`;
/// the excerpt is the first `excerpt_chars` characters of the sanitized page markdown.
pub fn write_pool(
    queries: &[(String, String)],
    runs: &[Runs],
    db: &Path,
    depth: usize,
    excerpt_chars: usize,
    out: &Path,
) -> Result<usize, EvalError> {
    let conn =
        Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_error)?;
    let mut stmt = conn
        .prepare("SELECT title, markdown FROM documents WHERE url = ?1")
        .map_err(db_error)?;
    let pooled = pool(runs, depth, JUDGE_SEED);
    let (mut jsonl, mut tsv, mut count) = (String::new(), String::new(), 0);
    for (qid, query) in queries {
        for url in pooled.get(qid).into_iter().flatten() {
            let doc = stmt
                .query_row([url], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .optional()
                .map_err(db_error)?;
            let (title, excerpt) = match doc {
                Some((title, markdown)) => (
                    Some(sanitize(&title)),
                    Some(sanitize(&markdown).chars().take(excerpt_chars).collect()),
                ),
                None => (None, None),
            };
            let entry = PoolEntry {
                qid,
                query,
                url,
                title,
                excerpt,
            };
            jsonl.push_str(&serde_json::to_string(&entry).expect("pool entry serializes"));
            jsonl.push('\n');
            tsv.push_str(&format!("{qid}\t{url}\n"));
            count += 1;
        }
    }
    fs::write(out, jsonl)?;
    fs::write(out.with_extension("tsv"), tsv)?;
    Ok(count)
}

/// Blind judging: show each unjudged pair, append its grade at once, resume where left off.
pub fn judge<R: BufRead, W: Write>(
    queries: &[(String, String)],
    runs: &[Runs],
    db: &Path,
    out_path: &Path,
    mut input: R,
    mut display: W,
) -> Result<usize, EvalError> {
    let mut judged = read_judged(out_path)?;
    let pooled = pool(runs, JUDGE_K, JUDGE_SEED);
    let titles = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(out_path)?;
    let mut written = 0;
    for (qid, text) in queries {
        let docs = pooled.get(qid).cloned().unwrap_or_default();
        for url in docs {
            if judged.contains(&(qid.clone(), url.clone())) {
                continue;
            }
            writeln!(display, "\n{qid}: {text}")?;
            let title = title_of(titles.as_ref(), &url).map(|t| sanitize(&t));
            writeln!(display, "  title: {}", title.as_deref().unwrap_or("-"))?;
            writeln!(display, "  url: {url}")?;
            loop {
                write!(display, "grade [0/1/2/s/q]: ")?;
                display.flush()?;
                let mut line = String::new();
                if input.read_line(&mut line)? == 0 {
                    return Ok(written);
                }
                match line.trim() {
                    grade @ ("0" | "1" | "2") => {
                        writeln!(file, "{qid}\t{url}\t{grade}")?;
                        file.flush()?;
                        judged.insert((qid.clone(), url));
                        written += 1;
                        break;
                    }
                    "s" => break,
                    "q" => return Ok(written),
                    _ => writeln!(display, "enter 0, 1, 2, s or q")?,
                }
            }
        }
    }
    Ok(written)
}

/// One row per `query_norm` and `url`, the latest vote. Query ids `F001`… in `query_norm` order.
pub fn feedback_to_qrels(conn: &Connection) -> Result<(Vec<(String, String)>, Qrels), EvalError> {
    let mut stmt = conn
        .prepare("SELECT query_norm, url, vote FROM feedback ORDER BY query_norm, url")
        .map_err(db_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(db_error)?;
    let mut order: Vec<String> = Vec::new();
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    let mut qrels = Qrels::new();
    for row in rows {
        let (query_norm, url, vote) = row.map_err(db_error)?;
        let qid = match ids.get(&query_norm) {
            Some(qid) => qid.clone(),
            None => {
                let qid = format!("F{:03}", order.len() + 1);
                ids.insert(query_norm.clone(), qid.clone());
                order.push(query_norm);
                qid
            }
        };
        let grade = u8::from(vote > 0);
        qrels.entry(qid).or_default().insert(url, grade);
    }
    let queries = order
        .into_iter()
        .enumerate()
        .map(|(i, text)| (format!("F{:03}", i + 1), text))
        .collect();
    Ok((queries, qrels))
}

/// Write `queries.jsonl` and `qrels.tsv` in the same shapes as the NQ dataset.
pub fn export_feedback(db: &Path, out_dir: &Path) -> Result<(usize, usize), EvalError> {
    let conn =
        Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_error)?;
    let (queries, qrels) = feedback_to_qrels(&conn)?;
    fs::create_dir_all(out_dir)?;
    let mut jsonl = String::new();
    for (id, text) in &queries {
        jsonl.push_str(&serde_json::json!({"id": id, "text": text}).to_string());
        jsonl.push('\n');
    }
    fs::write(out_dir.join("queries.jsonl"), jsonl)?;
    let mut tsv = String::new();
    for (qid, docs) in &qrels {
        for (docid, grade) in docs {
            tsv.push_str(&format!("{qid}\t{docid}\t{grade}\n"));
        }
    }
    fs::write(out_dir.join("qrels.tsv"), tsv)?;
    let pairs = qrels.values().map(BTreeMap::len).sum();
    Ok((queries.len(), pairs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use furrowly_core::feedback::Vote;
    use furrowly_core::store::Store;
    use furrowly_core::urlnorm::Url;
    use std::io::Cursor;

    fn queries_file() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/live-queries.txt")
    }

    #[test]
    fn queries_file_has_20_unique_nonempty_lines() {
        let text = fs::read_to_string(queries_file()).unwrap();
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(lines.len(), 20);
        let unique: BTreeSet<&str> = lines.iter().copied().collect();
        assert_eq!(unique.len(), 20);
        let queries = read_queries(&queries_file()).unwrap();
        assert_eq!(queries.first().unwrap().0, "L01");
        assert_eq!(queries.last().unwrap().0, "L20");
    }

    const POOL_DOCS: [&str; 9] = [
        "https://e.com/0",
        "https://e.com/1",
        "https://e.com/2",
        "https://e.com/3",
        "https://e.com/4",
        "https://e.com/5",
        "https://e.com/6",
        "https://e.com/7",
        "https://e.com/8",
    ];

    fn run_of(docs: &[&str]) -> Runs {
        let mut run = Runs::new();
        run.insert(
            "L01".to_owned(),
            docs.iter().map(|s| (*s).to_owned()).collect(),
        );
        run
    }

    #[test]
    fn pool_is_union_deduped_and_seeded() {
        let runs = [run_of(&POOL_DOCS[..6]), run_of(&POOL_DOCS[3..])];
        let pooled = pool(&runs, 10, 7);
        let union = &pooled["L01"];
        assert_eq!(union.len(), 9);
        assert_eq!(union.iter().collect::<BTreeSet<_>>().len(), 9);
        assert_eq!(pool(&runs, 10, 7), pooled);
        assert_ne!(pool(&runs, 10, 8), pooled);
    }

    fn one_run() -> Runs {
        let mut run = Runs::new();
        run.insert(
            "L01".to_owned(),
            (1..=5).map(|i| format!("https://e.com/{i}")).collect(),
        );
        run
    }

    #[test]
    fn judge_resumes_skipping_judged_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("judgments.tsv");
        let queries = vec![("L01".to_owned(), "rust docs".to_owned())];
        let run = one_run();
        let pooled = pool(std::slice::from_ref(&run), JUDGE_K, JUDGE_SEED)["L01"].clone();
        fs::write(
            &out_path,
            format!("L01\t{}\t2\nL01\t{}\t1\n", pooled[0], pooled[1]),
        )
        .unwrap();
        let mut display = Vec::new();
        let written = judge(
            &queries,
            &[run],
            &dir.path().join("furrowly.db"),
            &out_path,
            Cursor::new(b"1\nq\n".to_vec()),
            &mut display,
        )
        .unwrap();
        assert_eq!(written, 1);
        let lines: Vec<String> = fs::read_to_string(&out_path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2], format!("L01\t{}\t1", pooled[2]));
        let display = String::from_utf8(display).unwrap();
        assert!(!display.contains(&pooled[0]));
        assert!(!display.contains(&pooled[1]));
        assert!(display.contains(&pooled[2]));
    }

    #[test]
    fn judge_rejects_invalid_grade_and_reprompts() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("judgments.tsv");
        let queries = vec![("L01".to_owned(), "rust docs".to_owned())];
        let mut display = Vec::new();
        let written = judge(
            &queries,
            &[one_run()],
            &dir.path().join("furrowly.db"),
            &out_path,
            Cursor::new(b"9\n1\nq\n".to_vec()),
            &mut display,
        )
        .unwrap();
        assert_eq!(written, 1);
        assert_eq!(fs::read_to_string(&out_path).unwrap().lines().count(), 1);
        assert!(
            String::from_utf8(display)
                .unwrap()
                .contains("enter 0, 1, 2, s or q")
        );
    }

    #[test]
    fn feedback_latest_vote_wins() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("furrowly.db");
        {
            let mut store = Store::open(&db).unwrap();
            let url = Url::parse("https://example.com/a").unwrap();
            store
                .set_vote("Rust HashMap", &url, Some(Vote::Up))
                .unwrap();
            store
                .set_vote("Rust HashMap", &url, Some(Vote::Down))
                .unwrap();
            let other = Url::parse("https://example.com/b").unwrap();
            store
                .set_vote("Other Query", &other, Some(Vote::Up))
                .unwrap();
        }
        let conn = Connection::open(&db).unwrap();
        let (queries, qrels) = feedback_to_qrels(&conn).unwrap();
        assert_eq!(
            queries,
            vec![
                ("F001".to_owned(), "other query".to_owned()),
                ("F002".to_owned(), "rust hashmap".to_owned()),
            ]
        );
        assert_eq!(qrels["F001"]["https://example.com/b"], 1);
        assert_eq!(qrels["F002"]["https://example.com/a"], 0);
    }

    #[test]
    fn live_track_needs_a_tavily_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("tavily.key");
        assert!(matches!(tavily_provider(None), Err(EvalError::NoProvider)));
        assert!(matches!(
            tavily_provider(Some(&key)),
            Err(EvalError::NoProvider)
        ));
        fs::write(&key, " \n").unwrap();
        assert!(matches!(
            tavily_provider(Some(&key)),
            Err(EvalError::NoProvider)
        ));
        fs::write(&key, "tvly-test\n").unwrap();
        assert_eq!(
            tavily_provider(Some(&key)).unwrap(),
            ProviderConfig::Tavily {
                api_key: "tvly-test".into()
            }
        );
        assert!(
            EvalError::NoProvider
                .to_string()
                .contains("FURROWLY_EVAL_TAVILY_KEY_FILE")
        );
        // A directory exists but cannot be read as a key file.
        assert!(matches!(
            tavily_provider(Some(dir.path())),
            Err(EvalError::KeyFileUnreadable { .. })
        ));
    }

    fn pool_db(dir: &Path, docs: &[(&str, &str, &str)]) -> PathBuf {
        let db = dir.join("furrowly.db");
        drop(Store::open(&db).unwrap());
        let conn = Connection::open(&db).unwrap();
        for (url, title, markdown) in docs {
            conn.execute(
                "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at, last_accessed)
                 VALUES (?1, ?2, ?3, 'h', 'test', 0, 0)",
                [url, title, markdown],
            )
            .unwrap();
        }
        db
    }

    #[test]
    fn pool_file_is_blind_cut_on_char_boundary_and_sanitized() {
        let dir = tempfile::tempdir().unwrap();
        let db = pool_db(
            dir.path(),
            &[
                ("https://e.com/1", "T\u{202E}itle\u{7}", "日本語テキスト"),
                (
                    "https://e.com/2",
                    "Two",
                    "a\u{7}b\u{200B}c\u{FEFF}d\ne\tf\u{85}",
                ),
            ],
        );
        let queries = vec![("L01".to_owned(), "rust docs".to_owned())];
        let mut hybrid = Runs::new();
        hybrid.insert(
            "L01".to_owned(),
            vec!["https://e.com/1".to_owned(), "https://e.com/2".to_owned()],
        );
        let mut baseline = Runs::new();
        baseline.insert(
            "L01".to_owned(),
            vec!["https://e.com/3".to_owned(), "https://e.com/1".to_owned()],
        );
        let out = dir.path().join("pool.jsonl");
        let n = write_pool(
            &queries,
            &[hybrid.clone(), baseline.clone()],
            &db,
            10,
            2,
            &out,
        )
        .unwrap();
        assert_eq!(n, 3);
        let text = fs::read_to_string(&out).unwrap();
        for forbidden in ["metasearch", "hybrid", "rank", "system"] {
            assert!(!text.contains(forbidden), "{forbidden} leaked");
        }
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let by_url = |url: &str| rows.iter().find(|r| r["url"] == url).unwrap();
        assert_eq!(by_url("https://e.com/1")["excerpt"], "日本");
        assert_eq!(by_url("https://e.com/1")["title"], "Title");
        assert_eq!(by_url("https://e.com/1")["query"], "rust docs");
        assert!(by_url("https://e.com/3")["title"].is_null());
        assert!(by_url("https://e.com/3")["excerpt"].is_null());
        let out2 = dir.path().join("pool-long.jsonl");
        write_pool(
            &queries,
            &[hybrid.clone(), baseline.clone()],
            &db,
            10,
            1000,
            &out2,
        )
        .unwrap();
        let long = fs::read_to_string(&out2).unwrap();
        assert!(long.contains(r#""excerpt":"abcd\ne\tf""#));
        // the tsv lists the same pairs in the same order
        let tsv = fs::read_to_string(out.with_extension("tsv")).unwrap();
        let expected: String = rows
            .iter()
            .map(|r| {
                format!(
                    "{}\t{}\n",
                    r["qid"].as_str().unwrap(),
                    r["url"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(tsv, expected);
        // depth limits each run's contribution
        let shallow = dir.path().join("shallow.jsonl");
        assert_eq!(
            write_pool(&queries, &[hybrid, baseline], &db, 1, 5, &shallow).unwrap(),
            2
        );
    }

    #[tokio::test]
    #[ignore]
    async fn live_smoke() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(config(dir.path(), LiveSystem::MetasearchBaseline).unwrap())
            .await
            .unwrap();
        let response = engine
            .search(SearchRequest::new(
                "rust hashmap documentation",
                Mode::Live,
                JUDGE_K,
            ))
            .await
            .unwrap();
        assert!(!response.results.is_empty());
    }
}
