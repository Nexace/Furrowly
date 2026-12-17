//! Isolated parse worker: the real `furrowly __worker` child process.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use furrowly_core::worker::{Isolation, Job, JobOutput, WorkerError, WorkerPool};
use url::Url;

fn base() -> Url {
    Url::parse("https://example.com/docs/page").unwrap()
}

fn process(memory_mb: u32, hooks: bool) -> Isolation {
    let env = if hooks {
        vec![("FURROWLY_WORKER_TEST_HOOKS".into(), "1".into())]
    } else {
        Vec::new()
    };
    Isolation::Process {
        program: PathBuf::from(env!("CARGO_BIN_EXE_furrowly")),
        args: vec!["__worker".into()],
        memory_mb,
        env,
    }
}

fn pool(hooks: bool) -> WorkerPool {
    WorkerPool::new(process(512, hooks))
}

fn html_job() -> Job {
    Job::ExtractHtml {
        html: "<html><head><title>Hello</title></head><body><article><h1>Hello</h1>\
               <p>Worker isolation keeps parsing out of the main process.</p>\
               <a href=\"/next\">next</a></article></body></html>"
            .into(),
        base: base(),
    }
}

/// Minimal PDF from object bodies (object 1 is the catalog), with a correct xref.
fn pdf(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
    }
    let xref = out.len();
    let size = objects.len() + 1;
    out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes(),
    );
    out
}

fn stream(dict: &str, data: &str) -> String {
    format!(
        "<< {dict} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}

fn pdf_with_page(resources: &str, content: &str, extra: &[String]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources {resources} >>"
        ),
        stream("", content),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    objects.extend_from_slice(extra);
    pdf(&objects)
}

fn pdf_job() -> Job {
    Job::ExtractPdf {
        bytes: pdf_with_page(
            "<< /Font << /F1 5 0 R >> >>",
            "BT /F1 12 Tf 72 700 Td (Isolated PDF text) Tj ET",
            &[],
        ),
        base: Url::parse("https://example.com/docs/report.pdf").unwrap(),
    }
}

fn debug(command: &str) -> Job {
    Job::Debug(command.into())
}

/// True while a process with this pid exists (zombies excluded where `ps` shows them gone).
fn running(pid: u32) -> bool {
    if cfg!(windows) {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
    } else {
        // A zombie (exited, not yet reaped) is gone for this purpose.
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        out.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
    }
}

#[tokio::test]
async fn extracts_html_in_child() {
    let pool = pool(false);
    match pool.run(html_job()).await.unwrap() {
        JobOutput::Html { extracted, signals } => {
            assert_eq!(extracted.title, "Hello");
            assert!(extracted.text.contains("Worker isolation"), "{extracted:?}");
            assert!(
                signals
                    .links
                    .iter()
                    .any(|l| l.as_str() == "https://example.com/next"),
                "{signals:?}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(pool.child_pid().is_some());
}

#[tokio::test]
async fn extracts_pdf_in_child() {
    let pool = pool(false);
    match pool.run(pdf_job()).await.unwrap() {
        JobOutput::Pdf { extracted } => {
            assert!(
                extracted.text.contains("Isolated PDF text"),
                "{extracted:?}"
            )
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn pdf_errors_are_failed_not_crashed() {
    let pool = pool(false);
    let job = Job::ExtractPdf {
        bytes: b"not a pdf".to_vec(),
        base: base(),
    };
    assert!(matches!(pool.run(job).await, Err(WorkerError::Failed(_))));
    let pid = pool.child_pid();
    pool.run(html_job()).await.unwrap();
    assert_eq!(pool.child_pid(), pid, "a failed job keeps the worker");
}

#[tokio::test]
async fn panic_in_worker_returns_crashed_and_next_job_succeeds() {
    let pool = pool(true);
    pool.run(html_job()).await.unwrap();
    let first = pool.child_pid().unwrap();
    let result = pool.run(debug("panic")).await;
    assert!(matches!(result, Err(WorkerError::Crashed(_))), "{result:?}");
    pool.run(html_job()).await.unwrap();
    assert_ne!(pool.child_pid().unwrap(), first);
}

#[tokio::test]
async fn stack_overflow_returns_crashed_and_next_job_succeeds() {
    let pool = pool(true);
    let result = pool.run(debug("overflow")).await;
    assert!(matches!(result, Err(WorkerError::Crashed(_))), "{result:?}");
    pool.run(html_job()).await.unwrap();
}

#[tokio::test]
async fn self_recursive_pdf_form_is_contained() {
    // A Form XObject that draws itself: pdf-extract recurses without a depth limit.
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /XObject << /X1 6 0 R >> >>",
        "/X1 Do",
    );
    let job = Job::ExtractPdf {
        bytes: pdf_with_page("<< /XObject << /X1 6 0 R >> >>", "/X1 Do", &[form]),
        base: base(),
    };
    let pool = pool(false);
    let result = pool.run(job).await;
    assert!(matches!(result, Err(WorkerError::Crashed(_))), "{result:?}");
    pool.run(pdf_job()).await.unwrap();
}

#[tokio::test]
async fn hang_times_out_and_is_killed() {
    // Warm the binary first: a fresh build's first exec can take over 500 ms on macOS.
    pool(false).run(html_job()).await.unwrap();
    let pool = pool(true).with_timeouts(Duration::from_millis(500), Duration::from_secs(30));
    pool.run(html_job()).await.unwrap();
    let pid = pool.child_pid().unwrap();
    let start = Instant::now();
    let result = pool.run(debug("sleep:60")).await;
    assert!(matches!(result, Err(WorkerError::Timeout)), "{result:?}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert!(!running(pid), "timed-out worker {pid} still running");
    assert_eq!(pool.child_pid(), None);
    pool.run(html_job()).await.unwrap();
}

#[tokio::test]
async fn memory_limit_kills_worker() {
    let pool = WorkerPool::new(process(256, true))
        .with_timeouts(Duration::from_secs(20), Duration::from_secs(20));
    let start = Instant::now();
    let result = pool.run(debug("alloc:2048")).await;
    assert!(matches!(result, Err(WorkerError::Crashed(_))), "{result:?}");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    pool.run(html_job()).await.unwrap();
}

#[tokio::test]
async fn recycles_after_n_jobs() {
    let pool = pool(false).with_recycle(3);
    pool.run(html_job()).await.unwrap();
    let first = pool.child_pid().unwrap();
    for _ in 0..2 {
        pool.run(html_job()).await.unwrap();
        assert_eq!(pool.child_pid().unwrap(), first);
    }
    pool.run(html_job()).await.unwrap();
    assert_ne!(pool.child_pid().unwrap(), first);
}

#[tokio::test]
async fn debug_jobs_refused_without_env() {
    let pool = pool(false);
    match pool.run(debug("panic")).await {
        Err(WorkerError::Failed(message)) => assert_eq!(message, "debug jobs disabled"),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn spawn_failure_is_spawn_error() {
    let pool = WorkerPool::new(Isolation::Process {
        program: PathBuf::from("/definitely/not/a/furrowly/binary"),
        args: Vec::new(),
        memory_mb: 512,
        env: Vec::new(),
    });
    assert!(matches!(
        pool.run(html_job()).await,
        Err(WorkerError::Spawn(_))
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn oversized_frame_from_child_is_crashed() {
    // A fake worker that answers with a 4 GiB length prefix.
    let pool = WorkerPool::new(Isolation::Process {
        program: PathBuf::from("/bin/sh"),
        args: vec![
            "-c".into(),
            "printf '\\377\\377\\377\\377'; exec /bin/cat >/dev/null".into(),
        ],
        memory_mb: 512,
        env: Vec::new(),
    });
    let result = pool.run(html_job()).await;
    assert!(matches!(result, Err(WorkerError::Crashed(_))), "{result:?}");
}

#[tokio::test]
async fn in_process_matches_process_output() {
    let child = pool(false);
    let local = WorkerPool::new(Isolation::InProcess);
    assert_eq!(local.child_pid(), None);
    for job in [html_job(), pdf_job()] {
        let a = child.run(job.clone()).await.unwrap();
        let b = local.run(job).await.unwrap();
        assert_eq!(a, b);
    }
}
#[tokio::test]
async fn cancelled_job_does_not_leak_its_answer() {
    let pool = pool(true);
    let cancelled =
        tokio::time::timeout(Duration::from_millis(200), pool.run(debug("sleep:1"))).await;
    assert!(cancelled.is_err(), "the caller gave up");
    // The next job must get its own answer, not the abandoned job's "slept".
    assert!(matches!(
        pool.run(html_job()).await,
        Ok(JobOutput::Html { .. })
    ));
}

/// The child parses untrusted files: it gets none of the parent's variables (no `PATH`, `HOME`,
/// provider keys), only what the pool passes on purpose.
#[tokio::test]
async fn worker_environment_holds_only_what_the_pool_passes() {
    let pool = pool(true);
    let Err(WorkerError::Failed(listing)) = pool.run(debug("env")).await else {
        panic!("the env hook reports through an error");
    };
    let names: Vec<&str> = listing.strip_prefix("env ").unwrap().split(',').collect();
    let allowed = [
        "FURROWLY_WORKER_PARENT",
        "FURROWLY_WORKER_TEST_HOOKS",
        "MALLOC_ARENA_MAX",
        "SystemRoot",
    ];
    for name in &names {
        // macOS adds `__CF_USER_TEXT_ENCODING` to every process at exec.
        assert!(
            name.starts_with("__CF") || allowed.contains(name),
            "unexpected variable {name} in {names:?}"
        );
    }
}

/// Dropping the pool (the parent going away) must not leave the child running.
#[tokio::test]
async fn dropping_the_pool_ends_the_worker() {
    let pid = {
        let pool = pool(false);
        pool.run(html_job()).await.unwrap();
        pool.child_pid().unwrap()
    };
    for _ in 0..50 {
        if !running(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("worker {pid} outlived its pool");
}

/// Re-run by the test below as the "parent": starts a long job in a worker, reports the
/// worker's pid, then waits to be killed. Does nothing in a normal run.
#[tokio::test]
async fn parent_helper_for_crash_test() {
    if std::env::var_os("FURROWLY_TEST_PARENT_HELPER").is_none() {
        return;
    }
    let pool = std::sync::Arc::new(pool(true));
    let job = {
        let pool = pool.clone();
        tokio::spawn(async move { pool.run(debug("sleep:30")).await })
    };
    let pid = loop {
        if let Some(pid) = pool.child_pid() {
            break pid;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    // Let the child pick the job up.
    tokio::time::sleep(Duration::from_millis(500)).await;
    println!("WORKER_PID {pid}");
    let _ = job.await;
}

/// SIGKILL of the parent (OOM kill, crash) while the worker is busy: the worker must not keep
/// running on its own.
#[cfg(unix)]
#[test]
fn a_busy_worker_exits_when_its_parent_is_killed() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let mut parent = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "parent_helper_for_crash_test",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FURROWLY_TEST_PARENT_HELPER", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(parent.stdout.take().unwrap()).lines();
    let pid: u32 = loop {
        let line = lines.next().expect("helper ended early").unwrap();
        // libtest prints "test name ... " on the same line before the output.
        if let Some((_, pid)) = line.split_once("WORKER_PID ") {
            break pid.trim().parse().unwrap();
        }
    };
    assert!(running(pid), "the worker should be busy before the kill");
    parent.kill().unwrap(); // SIGKILL
    parent.wait().unwrap();
    let start = Instant::now();
    while running(pid) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "worker {pid} outlived its killed parent"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
