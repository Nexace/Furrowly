//! Monitor check cost for `scripts/bench-phase7.sh`: one page monitor checked `<checks>` times
//! in a row against a 20 KB page served from a loopback thread (a release binary refuses
//! loopback, so the real `furrowly monitor check` cannot be timed on a local page; this runs
//! the same engine call in-process). Parsing runs in this process, so the process's CPU time
//! covers fetch, extraction, normalization and the store write; the script gets the CPU time
//! per check by running this twice (1 and 101 checks) under `/usr/bin/time` and subtracting.
//!
//! `monitor_bench <data_dir> <checks>` prints `checks=<n> wall_ms_mean=<ms>`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::governor::{FixedPower, PowerState};
use furrowly_core::monitor::store::MonitorSpec;
use furrowly_core::scrape::RenderMode;

/// A page of about 20 KB with a rotating ad and an "Updated" stamp, like a real noisy page.
fn page(n: usize) -> String {
    let paragraph = "Ownership is the central idea of Rust. Every value has a single owner, and the \
value is dropped when its owner goes out of scope. Borrowing lets other code read the value safely \
without taking it over, which is checked at compile time by the borrow checker, so a whole class of \
memory bugs cannot compile at all.";
    let body: String = (0..30)
        .map(|i| format!("<p>{i}. {paragraph}</p>"))
        .collect();
    format!(
        "<html><head><title>Notes</title></head><body><article><h1>Release notes</h1>{body}\
         <p>Updated 2026-12-{:02} 1{}:15</p><p>Sponsor {} says buy the widget now!</p></article></body></html>",
        1 + n % 28,
        n % 10,
        n % 3
    )
}

/// Answers every request on the returned loopback port with the next page, then closes.
fn serve() -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { continue };
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => head.extend_from_slice(&buf[..read]),
                }
            }
            let body = page(n);
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).ok();
        }
    });
    Ok(port)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(dir), Some(checks)) = (args.next(), args.next()) else {
        return Err("usage: monitor_bench <data_dir> <checks>".into());
    };
    let checks: usize = checks.parse()?;
    std::fs::create_dir_all(&dir)?;
    let mut config = Config {
        data_dir: dir.into(),
        ..Config::default()
    };
    config.crawl.per_host_delay_ms = 0;
    config.monitors.desktop_notifications = false;
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(10),
                ..FetchLimits::default()
            },
            power: Arc::new(FixedPower(PowerState::default())),
            ..EngineOptions::default()
        },
    )
    .await?;
    let port = serve()?;
    let monitor = engine
        .add_monitor(
            MonitorSpec {
                url: Some(format!("http://127.0.0.1:{port}/page")),
                selector: None,
                query: None,
                filters: Default::default(),
                render: RenderMode::Never,
                interval_secs: Some(900),
                min_change_chars: None,
                ignore: Vec::new(),
                notify_desktop: Some(false),
                webhook: None,
            },
            None,
        )
        .await?;
    let started = Instant::now();
    for _ in 0..checks {
        let report = engine.check_monitor(&monitor.id).await?;
        if report.verdict == "skipped" || report.verdict == "error" {
            return Err(format!("check did not run: {report:?}").into());
        }
    }
    let mean = started.elapsed().as_secs_f64() * 1000.0 / checks.max(1) as f64;
    println!("checks={checks} wall_ms_mean={mean:.2}");
    Ok(())
}
