//! Parse time and peak worker memory of Office files in the real isolated worker, for
//! `scripts/bench-phase7.sh`.
//!
//! `office_bench <furrowly_exe> <file>...` runs each file through a fresh `WorkerPool` (the
//! `furrowly __worker` child, 512 MiB limit, as in production): one cold parse (child start
//! included), then three warm ones. The child's RSS is sampled with `ps` every few
//! milliseconds while it works, so the peak is a lower bound; it is `n/a` where `ps` cannot
//! report it. Prints one `key=value` line per file.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use furrowly_core::worker::{Isolation, Job, JobOutput, WorkerPool};
use url::Url;

const WARM_RUNS: usize = 3;
const SAMPLE_EVERY: Duration = Duration::from_millis(5);

/// KiB of resident memory of `pid` according to `ps`.
fn rss_kib(pid: u32) -> Option<u64> {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

async fn bench(exe: &Path, file: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(file)?;
    let name = file
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let base = Url::parse(&format!("https://bench.test/{name}"))?;
    let pool = Arc::new(WorkerPool::new(Isolation::Process {
        program: exe.to_path_buf(),
        args: vec!["__worker".into()],
        memory_mb: 512,
        env: Vec::new(),
    }));
    let (peak, stop) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let sampler = {
        let (pool, peak, stop) = (pool.clone(), peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                if let Some(kib) = pool.child_pid().and_then(rss_kib) {
                    peak.fetch_max(kib, Ordering::SeqCst);
                }
                std::thread::sleep(SAMPLE_EVERY);
            }
        })
    };
    let mut times = Vec::new();
    let mut shape = (0, 0);
    for _ in 0..=WARM_RUNS {
        let started = Instant::now();
        let out = pool
            .run(Job::ExtractOffice {
                bytes: bytes.clone(),
                base: base.clone(),
            })
            .await?;
        times.push(started.elapsed().as_secs_f64() * 1000.0);
        if let JobOutput::Office {
            extracted, notices, ..
        } = out
        {
            shape = (extracted.text.chars().count(), notices.len());
        }
    }
    stop.store(true, Ordering::SeqCst);
    sampler.join().ok();
    let peak_mib = match peak.load(Ordering::SeqCst) {
        0 => "n/a".to_owned(),
        kib => format!("{:.1}", kib as f64 / 1024.0),
    };
    Ok(format!(
        "file={name} bytes={} cold_parse_ms={:.0} warm_parse_ms={:.0} worker_peak_rss_mib={peak_mib} \
         output_chars={} notices={}",
        bytes.len(),
        times[0],
        median(times[1..].to_vec()),
        shape.0,
        shape.1
    ))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let exe = PathBuf::from(
        args.next()
            .ok_or("usage: office_bench <furrowly_exe> <file>...")?,
    );
    for file in args {
        println!("{}", bench(&exe, Path::new(&file)).await?);
    }
    Ok(())
}
