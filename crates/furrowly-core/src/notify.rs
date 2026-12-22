//! Desktop notifications through the system notifier. Page-derived text only ever
//! travels as separate argv items after `--` or as environment values, never inside a
//! script, so it cannot become a flag or code.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::research::sanitize;

const TITLE_CHARS: usize = 64;
const BODY_CHARS: usize = 200;
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    #[error("notifier unavailable: {0}")]
    Unavailable(String),
    #[error("notification failed: {0}")]
    Failed(String),
    #[error("notification timed out")]
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    MacOs,
    Linux,
    Windows,
}

/// Windows toast script, shown under the Windows PowerShell app id (the toast source reads
/// "Windows PowerShell"): Windows drops toasts from an app id that has no Start Menu
/// registration, and Furrowly has none yet. Unverified on real Windows.
///
/// Windows toast script. It reads the text from the environment and escapes it; it
/// contains no page text and no double quotes (so command-line quoting cannot alter it).
const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null; \
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null; \
$t = [Security.SecurityElement]::Escape($env:FURROWLY_NOTE_TITLE); \
$b = [Security.SecurityElement]::Escape($env:FURROWLY_NOTE_BODY); \
$x = New-Object Windows.Data.Xml.Dom.XmlDocument; \
$x.LoadXml('<toast><visual><binding template=''ToastText02''><text id=''1''>' + $t + '</text><text id=''2''>' + $b + '</text></binding></visual></toast>'); \
$n = New-Object Windows.UI.Notifications.ToastNotification $x; \
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe').Show($n)";

/// Strips control, bidi and zero-width characters (`research::sanitize` keeps `\n` and
/// `\t`, so those become spaces here) and keeps at most `max` characters.
fn clean(text: &str, max: usize) -> String {
    sanitize(text)
        .chars()
        .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
        .take(max)
        .collect()
}

/// Full path of Windows PowerShell under `SystemRoot`, so a planted `powershell.exe` on
/// `PATH` is not run; plain `powershell` when `SystemRoot` is unset.
fn powershell_path(system_root: Option<&str>) -> String {
    match system_root {
        Some(root) if !root.is_empty() => {
            format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")
        }
        _ => "powershell".to_string(),
    }
}

/// Program, argv and extra environment for one notification. Only the Windows program
/// path depends on the environment (`SystemRoot`); see [`command_with`] for the pure form.
pub fn notification_command(
    os: Os,
    title: &str,
    body: &str,
) -> (String, Vec<String>, Vec<(String, String)>) {
    let root = std::env::var("SystemRoot").ok();
    command_with(os, title, body, &powershell_path(root.as_deref()))
}

/// Pure form of [`notification_command`] with the PowerShell program given.
fn command_with(
    os: Os,
    title: &str,
    body: &str,
    powershell: &str,
) -> (String, Vec<String>, Vec<(String, String)>) {
    let title = clean(title, TITLE_CHARS);
    let body = clean(body, BODY_CHARS);
    match os {
        Os::MacOs => (
            "osascript".to_string(),
            [
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                "--",
            ]
            .into_iter()
            .map(str::to_string)
            .chain([title, body])
            .collect(),
            Vec::new(),
        ),
        // Notification daemons parse the body as Pango markup, so escape it.
        Os::Linux => (
            "notify-send".to_string(),
            ["--app-name=Furrowly", "--"]
                .into_iter()
                .map(str::to_string)
                .chain([
                    title,
                    body.replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;"),
                ])
                .collect(),
            Vec::new(),
        ),
        Os::Windows => (
            powershell.to_string(),
            ["-NoProfile", "-NonInteractive", "-Command", SCRIPT]
                .into_iter()
                .map(str::to_string)
                .collect(),
            vec![
                ("FURROWLY_NOTE_TITLE".to_string(), title),
                ("FURROWLY_NOTE_BODY".to_string(), body),
            ],
        ),
    }
}

async fn run(
    program: &str,
    argv: &[String],
    env: &[(String, String)],
    limit: Duration,
) -> Result<(), NotifyError> {
    let mut child = Command::new(program)
        .args(argv)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                NotifyError::Unavailable(format!("{program} not found"))
            }
            _ => NotifyError::Failed(format!("could not start {program}: {e}")),
        })?;
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(NotifyError::Failed(format!(
            "{program} exited with {status}"
        ))),
        Ok(Err(e)) => Err(NotifyError::Failed(format!("{program}: {e}"))),
        Err(_) => {
            let _ = child.kill().await;
            Err(NotifyError::Timeout)
        }
    }
}

/// Shows a desktop notification: title cut to 64 and body to 200 characters, 5 s limit.
pub async fn desktop_notify(title: &str, body: &str) -> Result<(), NotifyError> {
    let os = if cfg!(target_os = "macos") {
        Os::MacOs
    } else if cfg!(windows) {
        Os::Windows
    } else {
        Os::Linux
    };
    let (program, argv, env) = notification_command(os, title, body);
    run(&program, &argv, &env, TIMEOUT).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVIL_TITLE: &str = "\" & do shell script \"rm -rf ~\"";
    const EVIL_BODY: &str = "-–help $(x) `y`";

    #[test]
    fn text_never_enters_script_or_flags() {
        let (prog, argv, env) = notification_command(Os::MacOs, EVIL_TITLE, EVIL_BODY);
        assert_eq!(prog, "osascript");
        assert!(env.is_empty());
        let n = argv.len();
        assert_eq!(argv[n - 2], EVIL_TITLE);
        assert_eq!(argv[n - 1], EVIL_BODY);
        assert_eq!(
            argv[..n - 2],
            [
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                "--"
            ]
        );

        let (prog, argv, env) = notification_command(Os::Linux, EVIL_TITLE, EVIL_BODY);
        assert_eq!(prog, "notify-send");
        assert!(env.is_empty());
        assert_eq!(argv[..2], ["--app-name=Furrowly", "--"]);
        assert_eq!(argv[2..], [EVIL_TITLE, EVIL_BODY]);

        let (prog, argv, env) = command_with(Os::Windows, EVIL_TITLE, EVIL_BODY, "ps.exe");
        assert_eq!(prog, "ps.exe");
        assert_eq!(argv, ["-NoProfile", "-NonInteractive", "-Command", SCRIPT]);
        assert!(!SCRIPT.contains('"'));
        assert!(!SCRIPT.contains("rm -rf") && !SCRIPT.contains("$(x)") && !SCRIPT.contains("`y`"));
        assert_eq!(
            env,
            vec![
                ("FURROWLY_NOTE_TITLE".to_string(), EVIL_TITLE.to_string()),
                ("FURROWLY_NOTE_BODY".to_string(), EVIL_BODY.to_string()),
            ]
        );
    }

    #[test]
    fn windows_program_is_the_system_powershell() {
        assert_eq!(
            powershell_path(Some(r"C:\Windows")),
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
        );
        assert_eq!(powershell_path(None), "powershell");
        assert_eq!(powershell_path(Some("")), "powershell");
    }

    #[test]
    fn linux_body_markup_is_escaped_title_is_not() {
        let (_, argv, _) = notification_command(Os::Linux, "<b>t</b>", "<b>x</b>&");
        assert_eq!(argv[2], "<b>t</b>");
        assert_eq!(argv[3], "&lt;b&gt;x&lt;/b&gt;&amp;");
        let (_, argv, _) = notification_command(Os::MacOs, "t", "<b>x</b>&");
        assert_eq!(argv.last().map(String::as_str), Some("<b>x</b>&"));
    }

    #[test]
    fn leading_dash_cannot_become_a_flag() {
        let (prog, argv, _) = notification_command(Os::Linux, "--urgency=critical", "-h");
        assert_eq!(prog, "notify-send");
        assert_eq!(
            argv,
            ["--app-name=Furrowly", "--", "--urgency=critical", "-h"]
        );
    }

    #[test]
    fn bidi_and_controls_stripped_and_lengths_capped() {
        let title = format!("a\u{202E}b\u{0007}c\nd\te{}", "é".repeat(100));
        let body = format!("x\u{200B}y\r\nz{}", "é".repeat(500));
        for os in [Os::MacOs, Os::Linux] {
            let (_, argv, _) = notification_command(os, &title, &body);
            let (t, b) = (&argv[argv.len() - 2], &argv[argv.len() - 1]);
            assert!(t.starts_with("abc d e"), "{t:?}");
            assert_eq!(t.chars().count(), 64);
            assert!(b.starts_with("xy z"), "{b:?}");
            assert_eq!(b.chars().count(), 200);
            assert!(!t.contains(['\n', '\t', '\u{202E}']) && !b.contains(['\n', '\r', '\u{200B}']));
        }
        let (_, _, env) = command_with(Os::Windows, &title, &body, "ps.exe");
        assert_eq!(env[0].1.chars().count(), 64);
        assert_eq!(env[1].1.chars().count(), 200);
    }

    #[tokio::test]
    async fn missing_program_is_unavailable() {
        let r = run(
            "furrowly-no-such-program-xyz",
            &[],
            &[],
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(r, Err(NotifyError::Unavailable(_))), "{r:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slow_program_times_out_and_failure_is_reported() {
        let slow = run("sleep", &["5".into()], &[], Duration::from_millis(100)).await;
        assert!(matches!(slow, Err(NotifyError::Timeout)), "{slow:?}");
        let bad = run("false", &[], &[], Duration::from_secs(5)).await;
        assert!(matches!(bad, Err(NotifyError::Failed(_))), "{bad:?}");
        assert!(run("true", &[], &[], Duration::from_secs(5)).await.is_ok());
    }

    #[test]
    fn windows_env_preserves_quotes_and_xml_for_script_escape() {
        let title = "O'Brien <alert> & \"test\"";
        let body = "Line1\nLine2\t<a href='x'>click</a> & more";
        let (prog, argv, env) =
            command_with(Os::Windows, title, body, &powershell_path(Some(r"D:\Win")));
        assert_eq!(
            prog,
            r"D:\Win\System32\WindowsPowerShell\v1.0\powershell.exe"
        );
        assert_eq!(argv[..3], ["-NoProfile", "-NonInteractive", "-Command"]);
        assert!(argv[3].contains("[Security.SecurityElement]::Escape($env:FURROWLY_NOTE_TITLE)"));
        assert!(argv[3].contains("[Security.SecurityElement]::Escape($env:FURROWLY_NOTE_BODY)"));
        assert_eq!(env[0].0, "FURROWLY_NOTE_TITLE");
        assert_eq!(env[0].1, title);
        assert_eq!(env[1].0, "FURROWLY_NOTE_BODY");
        assert_eq!(env[1].1, "Line1 Line2 <a href='x'>click</a> & more");
    }

    #[test]
    fn linux_truncates_before_pango_escaping_and_handles_empty() {
        let body = format!("{}{}", "a".repeat(199), "<>");
        let (_, argv, env) = command_with(Os::Linux, "", &body, "ps.exe");
        assert!(env.is_empty());
        assert_eq!(argv[2], "");
        // 200th char is '<', escaped to '&lt;'; '>' is truncated before escaping.
        assert_eq!(argv[3].len(), 199 + "&lt;".len());
        assert!(argv[3].ends_with("&lt;"));
        assert!(!argv[3].contains('>'));
    }

    #[test]
    fn windows_and_linux_empty_and_multibyte_inputs() {
        let emoji_title = "🔔".repeat(80);
        let emoji_body = "界".repeat(250);
        let (_, linux_argv, linux_env) = command_with(Os::Linux, &emoji_title, &emoji_body, "ps");
        assert!(linux_env.is_empty());
        assert_eq!(linux_argv[2].chars().count(), TITLE_CHARS);
        assert_eq!(linux_argv[3].chars().count(), BODY_CHARS);

        let (_, _, win_env) = command_with(Os::Windows, "", "", "ps");
        assert_eq!(
            win_env,
            vec![
                ("FURROWLY_NOTE_TITLE".to_string(), String::new()),
                ("FURROWLY_NOTE_BODY".to_string(), String::new()),
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_returns_promptly_and_is_non_blocking() {
        let start = std::time::Instant::now();
        let res = run("sleep", &["10".into()], &[], Duration::from_millis(80)).await;
        assert!(matches!(res, Err(NotifyError::Timeout)), "{res:?}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    /// Shows a real notification. Run by hand on a desktop: `cargo test -p furrowly-core
    /// notify::tests::real_notification -- --ignored`.
    #[tokio::test]
    #[ignore = "pops a real desktop notification"]
    async fn real_notification() {
        desktop_notify("Furrowly", "Notification test: \"quotes\", $(x), -dash")
            .await
            .unwrap();
    }
}
