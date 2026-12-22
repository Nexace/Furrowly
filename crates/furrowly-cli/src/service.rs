//! Background crawl service: launchd plist, systemd user units and Task
//! Scheduler command-line arguments.
//!
//! The generators are pure text builders compiled on every OS so snapshots are
//! portable; only `install`, `uninstall` and `status` run OS commands.

// The systemd and Task Scheduler generators compile on every OS (portable snapshots) but only
// the running OS's install path calls them.
#![allow(dead_code)]

use std::borrow::Cow;
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};

/// launchd label and the systemd/Task Scheduler names shared by all platforms.
const LABEL: &str = "dev.furrowly.crawl";
const UNIT_SERVICE: &str = "furrowly-crawl.service";
const UNIT_TIMER: &str = "furrowly-crawl.timer";
/// The on-demand core: a socket unit on the loopback HTTP port that starts `furrowly serve`.
const CORE_SERVICE: &str = "furrowly-core.service";
const CORE_SOCKET: &str = "furrowly-core.socket";
/// launchd label of the core agent the macOS app registers.
pub(crate) const CORE_LABEL: &str = "dev.furrowly.core";
const TASK_NAME: &str = r"Furrowly\Crawl";

pub fn launchd_plist(exe: &Path, interval_secs: u32, log_path: &Path) -> String {
    let exe = xml_escape(&path_text(exe));
    let log = xml_escape(&path_text(log_path));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>crawl</string>
        <string>--background</string>
    </array>
    <key>StartInterval</key>
    <integer>{interval_secs}</integer>
    <key>RunAtLoad</key>
    <false/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>LowPriorityIO</key>
    <true/>
    <key>Nice</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

pub fn systemd_units(exe: &Path, interval_mins: u32) -> (String, String) {
    let exec = systemd_exec(exe);
    let service = format!(
        "[Service]\n\
         Type=oneshot\n\
         ExecStart={exec} crawl --background\n\
         Nice=10\n\
         IOSchedulingClass=idle\n\
         CPUWeight=20\n\
         MemoryHigh=200M\n\
         MemoryMax=300M\n"
    );
    let timer = format!(
        "[Timer]\n\
         OnBootSec=5min\n\
         OnUnitActiveSec={interval_mins}min\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    );
    (service, timer)
}

/// The core's socket unit (listening on loopback only) and the service it starts on the first
/// connection, handing it the listener (`LISTEN_FDS`, descriptor name `http`).
pub fn systemd_core_units(exe: &Path, http_port: u16) -> (String, String) {
    let exec = systemd_exec(exe);
    let socket = format!(
        "[Unit]\n\
         Description=Furrowly core endpoint\n\
         \n\
         [Socket]\n\
         ListenStream=127.0.0.1:{http_port}\n\
         FileDescriptorName=http\n\
         \n\
         [Install]\n\
         WantedBy=sockets.target\n"
    );
    let service = format!(
        "[Unit]\n\
         Description=Furrowly core\n\
         \n\
         [Service]\n\
         ExecStart={exec} serve\n"
    );
    (socket, service)
}

/// The part of the install message about the core socket. A socket that could not be enabled
/// is a one-line warning, not an error: the crawl timer is already installed and enabled.
fn core_socket_summary(enabled: Result<()>, http_port: u16) -> String {
    match enabled {
        Ok(()) => format!(" and core socket {CORE_SOCKET} on 127.0.0.1:{http_port}"),
        Err(error) => {
            let reason = error.to_string();
            let reason = reason.lines().next().unwrap_or_default();
            eprintln!("warning: the core socket {CORE_SOCKET} was not enabled: {reason}");
            String::new()
        }
    }
}

/// Writes the core's socket and service units into `unit_dir`.
fn write_core_units(unit_dir: &Path, exe: &Path, http_port: u16) -> Result<()> {
    let (socket, service) = systemd_core_units(exe, http_port);
    for (name, contents) in [(CORE_SOCKET, socket), (CORE_SERVICE, service)] {
        let path = unit_dir.join(name);
        std::fs::write(&path, contents)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

pub fn schtasks_create_args(exe: &Path, interval_mins: u32) -> Vec<String> {
    let exe = path_text(exe);
    assert!(
        !exe.contains('"'),
        "refusing a scheduled task for an executable path containing a double quote: {exe:?}"
    );
    vec![
        "/Create".to_owned(),
        "/F".to_owned(),
        "/SC".to_owned(),
        "MINUTE".to_owned(),
        "/MO".to_owned(),
        interval_mins.to_string(),
        "/TN".to_owned(),
        TASK_NAME.to_owned(),
        "/TR".to_owned(),
        format!("conhost.exe --headless \"{exe}\" crawl --background"),
    ]
}

/// `http_port` is the configured `api.port`, which the Linux core socket listens on.
pub fn install(interval_mins: u32, data_dir: &Path, http_port: u16) -> Result<String> {
    if !(1..=1439).contains(&interval_mins) {
        bail!("background interval must be between 1 and 1439 minutes, got {interval_mins}");
    }
    let exe = std::env::current_exe().context("cannot locate the furrowly executable")?;
    validate_exe(&exe)?;
    platform_install(&exe, interval_mins, data_dir, http_port)
}

pub fn uninstall() -> Result<String> {
    platform_uninstall()
}

pub fn status() -> Result<String> {
    platform_status()
}

/// Refuses paths a service must not run from, with the reason the user sees.
fn validate_exe(exe: &Path) -> Result<()> {
    let text = exe.to_string_lossy();
    if text.contains(['\n', '\r', '\0']) {
        bail!("refusing an executable path containing a newline or NUL byte: {text:?}");
    }
    if text.contains('"') {
        bail!("refusing an executable path containing a double quote: {text:?}");
    }
    // A shared `CARGO_TARGET_DIR` (for example `~/.cargo-target`) has no `target` component.
    let in_target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .is_some_and(|dir| !dir.is_empty() && exe.starts_with(dir));
    if in_target_dir
        || exe
            .components()
            .any(|component| component.as_os_str() == "target")
    {
        bail!(
            "refusing to install a service for {text}: it is a cargo build under target/, \
             which is replaced on every build; instead run `cargo install --path crates/furrowly-cli` \
             and install the service from that binary"
        );
    }
    if exe.starts_with(std::env::temp_dir()) {
        bail!(
            "refusing to install a service for {text}: it is under the temporary directory {}, \
             which the system clears; run furrowly from a permanent location instead",
            std::env::temp_dir().display()
        );
    }
    Ok(())
}

/// Path as text safe to interpolate into a unit file. `install` rejects these
/// paths with an error first, so the assert only guards direct generator calls.
fn path_text(path: &Path) -> Cow<'_, str> {
    let text = path.to_string_lossy();
    assert!(
        !text.contains(['\n', '\r', '\0']),
        "refusing a service path containing a newline or NUL byte: {text:?}"
    );
    text
}

fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// systemd ExecStart argument: double-quoted, with `\`, `"`, `%` and `$` escaped.
fn systemd_exec(exe: &Path) -> String {
    let text = path_text(exe);
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for character in text.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn run(command: &mut Command) -> Result<()> {
    let shown = format!("{command:?}");
    let output = command
        .output()
        .with_context(|| format!("cannot run {shown}"))?;
    if !output.status.success() {
        bail!(
            "{shown} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn create_parent(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create directory {}", parent.display()))
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot remove {}", path.display())),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
}

#[cfg(target_os = "macos")]
fn launchd_plist_path() -> Result<PathBuf> {
    Ok(home_dir()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

#[cfg(target_os = "macos")]
pub(crate) fn uid() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .context("cannot run `id -u`")?;
    if !output.status.success() {
        bail!(
            "`id -u` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let uid = String::from_utf8(output.stdout)
        .context("`id -u` printed non-UTF-8 output")?
        .trim()
        .to_owned();
    if uid.is_empty() {
        bail!("`id -u` printed no uid");
    }
    Ok(uid)
}

#[cfg(target_os = "macos")]
fn platform_install(
    exe: &Path,
    interval_mins: u32,
    data_dir: &Path,
    _http_port: u16,
) -> Result<String> {
    let plist_path = launchd_plist_path()?;
    let log_path = data_dir.join("logs").join("crawl.log");
    create_parent(&plist_path)?;
    create_parent(&log_path)?;
    std::fs::write(
        &plist_path,
        launchd_plist(exe, interval_mins * 60, &log_path),
    )
    .with_context(|| format!("cannot write {}", plist_path.display()))?;
    let domain = format!("gui/{}", uid()?);
    // A second install (new interval) finds the label loaded and bootstrap would fail:
    // unload it first. Not loaded yet is the normal case, so the error is ignored.
    let _ = Command::new("launchctl")
        .arg("bootout")
        .arg(format!("{domain}/{LABEL}"))
        .output();
    run(Command::new("launchctl")
        .arg("bootstrap")
        .arg(&domain)
        .arg(&plist_path))?;
    Ok(format!(
        "installed launchd job {LABEL} every {interval_mins} min: {}",
        plist_path.display()
    ))
}

#[cfg(target_os = "macos")]
fn platform_uninstall() -> Result<String> {
    let service = format!("gui/{}/{}", uid()?, LABEL);
    // Not loaded (never started, or already booted out) must not leave the plist behind.
    let _ = Command::new("launchctl")
        .arg("bootout")
        .arg(&service)
        .output();
    remove_if_exists(&launchd_plist_path()?)?;
    Ok(format!("uninstalled launchd job {LABEL}"))
}

#[cfg(target_os = "macos")]
fn platform_status() -> Result<String> {
    let service = format!("gui/{}/{}", uid()?, LABEL);
    let output = Command::new("launchctl")
        .arg("print")
        .arg(&service)
        .output()
        .context("cannot run launchctl")?;
    Ok(if output.status.success() {
        format!("launchd job {LABEL} is loaded ({service})")
    } else {
        format!("launchd job {LABEL} is not loaded ({service})")
    })
}

#[cfg(target_os = "linux")]
fn linux_unit_dir() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(xdg.join("systemd").join("user"));
    }
    Ok(home_dir()?.join(".config").join("systemd").join("user"))
}

#[cfg(target_os = "linux")]
fn platform_install(
    exe: &Path,
    interval_mins: u32,
    _data_dir: &Path,
    http_port: u16,
) -> Result<String> {
    let unit_dir = linux_unit_dir()?;
    std::fs::create_dir_all(&unit_dir)
        .with_context(|| format!("cannot create directory {}", unit_dir.display()))?;
    let (service, timer) = systemd_units(exe, interval_mins);
    for (name, contents) in [(UNIT_SERVICE, service), (UNIT_TIMER, timer)] {
        let path = unit_dir.join(name);
        std::fs::write(&path, contents)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
    run(Command::new("systemctl").args(["--user", "enable", "--now", UNIT_TIMER]))?;
    // The core socket comes after the timer and is optional. It listens on `api.port` as
    // configured now; after a later port change `serve` binds the new port and accepts and
    // closes connections on this one until the units are installed again.
    let socket = write_core_units(&unit_dir, exe, http_port)
        .and_then(|()| run(Command::new("systemctl").args(["--user", "daemon-reload"])))
        .and_then(|()| {
            run(Command::new("systemctl").args(["--user", "enable", "--now", CORE_SOCKET]))
        });
    let core = core_socket_summary(socket, http_port);
    Ok(format!(
        "installed systemd timer {UNIT_TIMER} every {interval_mins} min{core}: {}",
        unit_dir.display()
    ))
}

#[cfg(target_os = "linux")]
fn platform_uninstall() -> Result<String> {
    // Expected to fail when the timer was never enabled; removal below still runs.
    for unit in [UNIT_TIMER, CORE_SOCKET] {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", unit])
            .output();
    }
    // A running core would otherwise outlive its unit.
    let _ = Command::new("systemctl")
        .args(["--user", "stop", CORE_SERVICE])
        .output();
    let unit_dir = linux_unit_dir()?;
    for unit in [UNIT_SERVICE, UNIT_TIMER, CORE_SOCKET, CORE_SERVICE] {
        remove_if_exists(&unit_dir.join(unit))?;
    }
    run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
    Ok(format!(
        "uninstalled systemd timer {UNIT_TIMER} and core socket {CORE_SOCKET}"
    ))
}

#[cfg(target_os = "linux")]
fn platform_status() -> Result<String> {
    let output = Command::new("systemctl")
        .args(["--user", "is-active", UNIT_TIMER])
        .output()
        .context("cannot run systemctl")?;
    let printed = String::from_utf8_lossy(&output.stdout);
    let state = printed.trim();
    if state.is_empty() && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!("systemctl --user failed with {}", output.status);
        }
        bail!("systemctl --user failed: {detail}");
    }
    let state = if state.is_empty() { "unknown" } else { state };
    Ok(format!("systemd timer {UNIT_TIMER} is {state}"))
}

#[cfg(target_os = "windows")]
fn platform_install(
    exe: &Path,
    interval_mins: u32,
    _data_dir: &Path,
    _http_port: u16,
) -> Result<String> {
    run(Command::new("schtasks").args(schtasks_create_args(exe, interval_mins)))?;
    Ok(format!(
        "installed scheduled task {TASK_NAME} every {interval_mins} min"
    ))
}

#[cfg(target_os = "windows")]
fn platform_uninstall() -> Result<String> {
    run(Command::new("schtasks").args(["/Delete", "/F", "/TN", TASK_NAME]))?;
    Ok(format!("deleted scheduled task {TASK_NAME}"))
}

#[cfg(target_os = "windows")]
fn platform_status() -> Result<String> {
    let output = Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .output()
        .context("cannot run schtasks")?;
    Ok(if output.status.success() {
        format!("scheduled task {TASK_NAME} exists")
    } else {
        format!("scheduled task {TASK_NAME} is not installed")
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_install(
    _exe: &Path,
    _interval_mins: u32,
    _data_dir: &Path,
    _http_port: u16,
) -> Result<String> {
    bail!(
        "service install is unsupported on this OS ({})",
        std::env::consts::OS
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_uninstall() -> Result<String> {
    bail!(
        "service uninstall is unsupported on this OS ({})",
        std::env::consts::OS
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_status() -> Result<String> {
    bail!(
        "service status is unsupported on this OS ({})",
        std::env::consts::OS
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn launchd_plist_snapshot() {
        insta::assert_snapshot!(launchd_plist(
            Path::new("/opt/furrowly/bin/furrowly"),
            900,
            Path::new("/opt/furrowly/logs/crawl.log"),
        ));
    }

    #[test]
    fn systemd_units_snapshot() {
        let (service, timer) = systemd_units(Path::new("/opt/furrowly/bin/furrowly"), 15);
        insta::assert_snapshot!("systemd_service", service);
        insta::assert_snapshot!("systemd_timer", timer);
    }

    #[test]
    fn systemd_core_units_snapshot() {
        let (socket, service) = systemd_core_units(Path::new("/opt/furrowly/bin/furrowly"), 47615);
        insta::assert_snapshot!("systemd_core_socket", socket);
        insta::assert_snapshot!("systemd_core_service", service);
    }

    #[test]
    fn systemd_core_units_follow_the_port_and_escape_the_exe() {
        let (socket, service) = systemd_core_units(Path::new("/opt/a b/fur%rowly"), 9000);
        assert!(socket.contains("ListenStream=127.0.0.1:9000\n"));
        assert!(service.contains(r#"ExecStart="/opt/a b/fur%%rowly" serve"#));
    }

    #[test]
    fn core_units_are_written_next_to_each_other() {
        let dir = tempfile::tempdir().unwrap();
        write_core_units(dir.path(), Path::new("/opt/furrowly/bin/furrowly"), 47615).unwrap();
        let socket = std::fs::read_to_string(dir.path().join(CORE_SOCKET)).unwrap();
        let service = std::fs::read_to_string(dir.path().join(CORE_SERVICE)).unwrap();
        assert!(socket.contains("ListenStream=127.0.0.1:47615"));
        assert!(service.contains("furrowly\" serve"));
    }

    #[test]
    #[should_panic(expected = "newline")]
    fn systemd_core_units_reject_newline_path() {
        let _ = systemd_core_units(Path::new("/opt/furrowly\nserve"), 47615);
    }

    #[test]
    fn schtasks_create_args_snapshot() {
        insta::assert_snapshot!(
            schtasks_create_args(Path::new(r"C:\Program Files\Furrowly\furrowly.exe"), 15)
                .join("\n")
        );
    }

    #[test]
    fn launchd_plist_escapes_xml_paths() {
        let plist = launchd_plist(
            Path::new("/opt/my apps/fur&row%ly/furrowly"),
            60,
            Path::new("/opt/a\"b'c<d>e&f/crawl.log"),
        );
        assert!(plist.contains("/opt/my apps/fur&amp;row%ly/furrowly"));
        assert!(plist.contains("/opt/a&quot;b&apos;c&lt;d&gt;e&amp;f/crawl.log"));
        assert!(!plist.contains("fur&row"));
        assert!(!plist.contains("a\"b"));
        assert!(!plist.contains("c<d>"));
    }

    #[test]
    fn systemd_units_escape_exec_path() {
        let (service, _timer) = systemd_units(Path::new("/opt/my apps/fur&row%ly/fur\"rowly"), 15);
        assert!(
            service
                .contains(r#"ExecStart="/opt/my apps/fur&row%%ly/fur\"rowly" crawl --background"#)
        );

        let (service, _timer) = systemd_units(Path::new("/opt/a\\b/furrowly"), 15);
        assert!(service.contains(r#"ExecStart="/opt/a\\b/furrowly" crawl --background"#));
    }

    #[test]
    fn systemd_exec_escapes_dollar() {
        let (service, _timer) = systemd_units(Path::new("/opt/a$b/furrowly"), 15);
        assert!(service.contains(r#"ExecStart="/opt/a$$b/furrowly" crawl --background"#));
        let (_socket, core) = systemd_core_units(Path::new("/opt/$HOME/furrowly"), 47615);
        assert!(core.contains(r#"ExecStart="/opt/$$HOME/furrowly" serve"#));
    }

    #[test]
    fn a_core_socket_that_fails_to_enable_is_a_warning() {
        let ok = core_socket_summary(Ok(()), 47615);
        assert_eq!(
            ok,
            " and core socket furrowly-core.socket on 127.0.0.1:47615"
        );
        let failed = core_socket_summary(Err(anyhow::anyhow!("boom\nsecond line")), 47615);
        assert_eq!(failed, "");
    }

    #[test]
    #[should_panic(expected = "newline")]
    fn systemd_rejects_newline_path() {
        let _ = systemd_units(Path::new("/opt/furrowly\ncrawl"), 15);
    }

    #[test]
    fn schtasks_quotes_exe_path() {
        let args = schtasks_create_args(Path::new(r"C:\Program Files\Fur&row%ly\furrowly.exe"), 15);
        assert!(args.iter().any(|arg| arg
            == r#"conhost.exe --headless "C:\Program Files\Fur&row%ly\furrowly.exe" crawl --background"#));
        let task = args.iter().position(|arg| arg == "/TN").expect("/TN");
        assert_eq!(args[task + 1], r"Furrowly\Crawl");
    }

    #[test]
    #[should_panic(expected = "double quote")]
    fn schtasks_rejects_double_quote_path() {
        let _ = schtasks_create_args(Path::new("C:\\Program Files\\Fur\"rowly\\furrowly.exe"), 15);
    }

    #[test]
    fn rejects_target_dir_exe() {
        let error = validate_exe(Path::new("/work/furrowly/target/debug/furrowly")).unwrap_err();
        assert!(error.to_string().contains("target/"));
        let error = validate_exe(Path::new("/work/furrowly/target/release/furrowly")).unwrap_err();
        assert!(error.to_string().contains("target/"));
        let error = validate_exe(&std::env::temp_dir().join("furrowly")).unwrap_err();
        assert!(error.to_string().to_lowercase().contains("temporary"));
        assert!(validate_exe(Path::new("/usr/local/bin/furrowly")).is_ok());
    }

    #[test]
    fn validate_exe_rejects_newline_and_quote() {
        assert!(validate_exe(Path::new("/opt/furrowly\ncrawl")).is_err());
        assert!(validate_exe(Path::new("C:\\Program Files\\Fur\"rowly\\furrowly.exe")).is_err());
        assert!(validate_exe(Path::new("/opt/my apps/fur&row%ly/furrowly")).is_ok());
    }

    #[test]
    fn install_rejects_interval_out_of_range() {
        let data_dir = std::env::temp_dir();
        assert!(install(0, &data_dir, 47615).is_err());
        assert!(install(1440, &data_dir, 47615).is_err());
    }

    #[test]
    #[ignore = "installs a real login service; run by hand on macOS, Linux and Windows"]
    fn manual_install_roundtrip() {
        let exe = std::env::current_exe().expect("test executable");
        let data_dir = std::env::temp_dir().join("furrowly-service-roundtrip");
        // The public install refuses cargo target paths, so a hand run drives the
        // platform layer directly; uninstall restores the machine.
        let installed = platform_install(&exe, 15, &data_dir, 47615).expect("install");
        eprintln!("{installed}");
        let reported = platform_status().expect("status");
        eprintln!("{reported}");
        assert!(!reported.is_empty());
        let removed = platform_uninstall().expect("uninstall");
        eprintln!("{removed}");
    }
}
