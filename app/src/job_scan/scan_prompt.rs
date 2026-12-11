//! Interactive desktop prompt (`jobfinder prompt`) so scheduled and boot-time triggers ask before
//! running a job scan.
//!
//! State lives in the singleton `scan_preferences` row (`id = 1`):
//! - `last_scan`: Unix timestamp of the last completed scan (`0` when none has finished yet)
//! - `snooze_until`: Unix timestamp until which prompts (and scheduled scans) stay silent
//! - `manual_only`: flag set when the user chooses "I'll do it manually"

use std::time::Duration;

use sqlx::{Row, SqlitePool};

/// Default staleness threshold before prompting for a scan (24 hours).
pub const DEFAULT_STALE_HOURS: u64 = 24;
/// Default snooze duration when the user picks "Later" (4 hours).
pub const DEFAULT_SNOOZE_HOURS: u64 = 4;
/// Default cooldown when the prompt is dismissed or times out (30 minutes).
pub const DEFAULT_DISMISS_MINUTES: u64 = 30;

/// Seconds per minute and hour.
pub const SECONDS_PER_MINUTE: i64 = 60;
pub const SECONDS_PER_HOUR: i64 = 3600;

/// Notification title, body, and action identifiers.
pub const PROMPT_APP_NAME: &str = "Jobfinder";
pub const PROMPT_TITLE: &str = "Jobfinder";
pub const PROMPT_BODY: &str = "It's been a while since we scanned the job market.";
pub const ACTION_NOW: &str = "now";
pub const ACTION_LATER: &str = "later";
pub const ACTION_MANUAL: &str = "manual";

/// How long to wait at login for `org.freedesktop.Notifications` to appear on D-Bus.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DBUS_POLL_INTERVAL: Duration = Duration::from_millis(500);
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DBUS_POLL_TIMEOUT: Duration = Duration::from_secs(15);

/// Persisted prompt gating state from `scan_preferences`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PromptState {
    pub last_scan: i64,
    pub snooze_until: i64,
    pub manual_only: bool,
}

/// Why `jobfinder prompt` exited silently without showing a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    ManualOnly,
    Snoozed,
    RecentScan,
}

/// Whether `jobfinder prompt` should display the interactive notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptDecision {
    Ask,
    Skip(SkipReason),
}

/// User choice returned by the native notification backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAction {
    ScanNow,
    Later,
    ManualOnly,
    Dismissed,
}

/// Result of attempting to show the native desktop prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptOutcome {
    Action(PromptAction),
    Unavailable(String),
}

/// Evaluates whether a scan prompt should be shown at `now` (Unix timestamp in seconds).
pub fn decide(state: PromptState, now: i64, stale_seconds: i64) -> PromptDecision {
    if state.manual_only {
        return PromptDecision::Skip(SkipReason::ManualOnly);
    }
    if now < state.snooze_until {
        return PromptDecision::Skip(SkipReason::Snoozed);
    }
    if state.last_scan > 0 && now.saturating_sub(state.last_scan) < stale_seconds {
        return PromptDecision::Skip(SkipReason::RecentScan);
    }
    PromptDecision::Ask
}

/// Parses the action token printed by `notify-send --wait` or the Windows toast script.
pub fn parse_action_output(stdout: &str) -> PromptAction {
    let token = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    match token {
        ACTION_NOW => PromptAction::ScanNow,
        ACTION_LATER => PromptAction::Later,
        ACTION_MANUAL => PromptAction::ManualOnly,
        _ => PromptAction::Dismissed,
    }
}

/// Reads the persisted prompt state from `scan_preferences`.
pub async fn read_state(db: &SqlitePool) -> sqlx::Result<PromptState> {
    let row = sqlx::query("SELECT last_scan, snooze_until, manual_only FROM scan_preferences WHERE id = 1")
        .fetch_one(db)
        .await?;
    let last_scan: i64 = row.try_get("last_scan")?;
    let snooze_until: i64 = row.try_get("snooze_until")?;
    let manual_only: i64 = row.try_get("manual_only")?;
    Ok(PromptState {
        last_scan,
        snooze_until,
        manual_only: manual_only != 0,
    })
}

/// Records that a scan finished at `now` and clears any active snooze.
pub async fn record_scan_finished(db: &SqlitePool, now: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE scan_preferences SET last_scan = ?1, snooze_until = 0 WHERE id = 1")
        .bind(now)
        .execute(db)
        .await?;
    Ok(())
}

/// Sets `snooze_until` to the given Unix timestamp.
pub async fn set_snooze_until(db: &SqlitePool, until: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE scan_preferences SET snooze_until = ?1 WHERE id = 1")
        .bind(until)
        .execute(db)
        .await?;
    Ok(())
}

/// Sets or clears the `manual_only` flag.
pub async fn set_manual_only(db: &SqlitePool, manual_only: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE scan_preferences SET manual_only = ?1 WHERE id = 1")
        .bind(i64::from(manual_only))
        .execute(db)
        .await?;
    Ok(())
}

/// Clears `manual_only` and `snooze_until` so scheduled prompts become active again.
pub async fn reset(db: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query("UPDATE scan_preferences SET manual_only = 0, snooze_until = 0 WHERE id = 1")
        .execute(db)
        .await?;
    Ok(())
}

/// Persists state changes for non-scanning prompt outcomes (`Later`, `ManualOnly`, `Dismissed`).
/// `PromptAction::ScanNow` records completion once the scan finishes.
pub async fn apply_action(
    db: &SqlitePool,
    action: PromptAction,
    now: i64,
    snooze_seconds: i64,
    dismiss_seconds: i64,
) -> sqlx::Result<()> {
    match action {
        PromptAction::ScanNow => Ok(()),
        PromptAction::Later => set_snooze_until(db, now.saturating_add(snooze_seconds)).await,
        PromptAction::ManualOnly => set_manual_only(db, true).await,
        PromptAction::Dismissed => set_snooze_until(db, now.saturating_add(dismiss_seconds)).await,
    }
}

/// Arguments passed to `notify-send` on Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn notify_send_args() -> Vec<&'static str> {
    vec![
        "--app-name=Jobfinder",
        "--urgency=normal",
        "--expire-time=0",
        "--wait",
        "--action=now=Scan now",
        "--action=later=Later",
        "--action=manual=I'll do it manually",
        PROMPT_TITLE,
        PROMPT_BODY,
    ]
}

/// Whether `notify-send`'s stderr indicates an older libnotify build without `--wait` or `--action`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_unsupported_notify_send_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown option")
        || lower.contains("unrecognized option")
        || lower.contains("invalid option")
        || (lower.contains("--wait") && lower.contains("option"))
        || (lower.contains("--action") && lower.contains("option"))
}

/// Toast XML for Windows 11 WinRT notifications with three interactive actions.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_toast_xml() -> String {
    let escape = |s: &str| html_escape::encode_double_quoted_attribute(s).into_owned();
    format!(
        r#"<toast scenario="reminder"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual><actions><action content="Scan now" arguments="{}" activationType="foreground" /><action content="Later" arguments="{}" activationType="foreground" /><action content="I&apos;ll do it manually" arguments="{}" activationType="foreground" /></actions></toast>"#,
        escape(PROMPT_TITLE),
        escape(PROMPT_BODY),
        ACTION_NOW,
        ACTION_LATER,
        ACTION_MANUAL,
    )
}

/// PowerShell script that displays a native Windows 11 WinRT Toast and prints the clicked action.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_powershell_script() -> String {
    let xml = windows_toast_xml();
    format!(
        r#"$ErrorActionPreference = 'Stop'
[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
[void][Windows.UI.Notifications.ToastNotification, Windows.UI.Notifications, ContentType = WindowsRuntime]
[void][Windows.UI.Notifications.ToastActivatedEventArgs, Windows.UI.Notifications, ContentType = WindowsRuntime]
[void][Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]

$appId = 'JobFinder'
$regPath = "HKCU:\Software\Classes\AppUserModelId\$appId"
if (-not (Test-Path $regPath)) {{ New-Item -Path $regPath -Force | Out-Null }}
Set-ItemProperty -Path $regPath -Name 'DisplayName' -Value '{app_name}'

$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml(@'
{xml}
'@)

$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
$activatedId = 'JobfinderPromptActivated'
$dismissedId = 'JobfinderPromptDismissed'
$failedId = 'JobfinderPromptFailed'

Register-ObjectEvent -InputObject $toast -EventName Activated -SourceIdentifier $activatedId | Out-Null
Register-ObjectEvent -InputObject $toast -EventName Dismissed -SourceIdentifier $dismissedId | Out-Null
Register-ObjectEvent -InputObject $toast -EventName Failed -SourceIdentifier $failedId | Out-Null

$notifier = [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId)
$notifier.Show($toast)

$deadline = (Get-Date).AddMinutes(10)
$result = 'dismissed'
try {{
    while ((Get-Date) -lt $deadline) {{
        $ev = Wait-Event -Timeout 1
        if ($null -eq $ev) {{ continue }}
        $src = $ev.SourceIdentifier
        Remove-Event -EventIdentifier $ev.EventIdentifier -ErrorAction SilentlyContinue
        if ($src -eq $activatedId) {{
            $typed = $ev.SourceEventArgs -as [Windows.UI.Notifications.ToastActivatedEventArgs]
            if ($null -ne $typed -and $typed.Arguments) {{
                $result = [string]$typed.Arguments
            }} elseif ($ev.SourceEventArgs -and $ev.SourceEventArgs.Arguments) {{
                $result = [string]$ev.SourceEventArgs.Arguments
            }} else {{
                $result = 'dismissed'
            }}
            break
        }}
        if ($src -eq $dismissedId -or $src -eq $failedId) {{
            $result = 'dismissed'
            break
        }}
    }}
}} finally {{
    Unregister-Event -SourceIdentifier $activatedId -ErrorAction SilentlyContinue
    Unregister-Event -SourceIdentifier $dismissedId -ErrorAction SilentlyContinue
    Unregister-Event -SourceIdentifier $failedId -ErrorAction SilentlyContinue
}}
Write-Output $result
"#,
        app_name = PROMPT_APP_NAME,
    )
}

/// Shows the native interactive prompt for the current platform.
pub async fn show_prompt() -> PromptOutcome {
    platform::show_prompt().await
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::io::ErrorKind;
    use std::time::Instant;
    use zbus::blocking::{Connection, Proxy};

    const DBUS_NAME: &str = "org.freedesktop.DBus";
    const DBUS_PATH: &str = "/org/freedesktop/DBus";
    const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
    const NOTIFICATIONS_NAME: &str = "org.freedesktop.Notifications";

    fn wait_for_notifications_owner(timeout: Duration, poll_interval: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            let error = match Connection::session() {
                Ok(bus) => match Proxy::new(&bus, DBUS_NAME, DBUS_PATH, DBUS_INTERFACE) {
                    Ok(dbus) => match dbus.call::<_, _, bool>("NameHasOwner", &(NOTIFICATIONS_NAME,)) {
                        Ok(true) => return Ok(()),
                        Ok(false) => {
                            format!("{NOTIFICATIONS_NAME} has no owner on the session D-Bus (is mako/dunst running?).")
                        }
                        Err(e) => format!("D-Bus NameHasOwner check failed: {e}"),
                    },
                    Err(e) => format!("D-Bus proxy setup failed: {e}"),
                },
                Err(e) => format!("Could not connect to the session D-Bus: {e}"),
            };
            let now = Instant::now();
            if now >= deadline {
                return Err(error);
            }
            std::thread::sleep(poll_interval.min(deadline - now));
        }
    }

    pub async fn show_prompt() -> PromptOutcome {
        let ready =
            tokio::task::spawn_blocking(|| wait_for_notifications_owner(DBUS_POLL_TIMEOUT, DBUS_POLL_INTERVAL)).await;
        match ready {
            Ok(Ok(())) => {}
            Ok(Err(why)) => return PromptOutcome::Unavailable(why),
            Err(e) => return PromptOutcome::Unavailable(format!("D-Bus readiness check stopped: {e}")),
        }

        let output = match tokio::process::Command::new("notify-send")
            .args(notify_send_args())
            .output()
            .await
        {
            Ok(output) => output,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return PromptOutcome::Unavailable(
                    "notify-send is not installed; install libnotify to enable interactive scan prompts.".into(),
                );
            }
            Err(e) => {
                return PromptOutcome::Unavailable(format!("Could not run notify-send: {e}"));
            }
        };

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            return PromptOutcome::Action(parse_action_output(&stdout));
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if is_unsupported_notify_send_error(&stderr) {
            return PromptOutcome::Unavailable(format!(
                "notify-send does not support --wait/--action (requires libnotify >= 0.8): {stderr}"
            ));
        }
        PromptOutcome::Unavailable(format!(
            "notify-send failed ({}): {}",
            output.status,
            if stderr.is_empty() { "no error output" } else { &stderr }
        ))
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::io::Write;

    pub async fn show_prompt() -> PromptOutcome {
        let mut script_file = match tempfile::Builder::new()
            .prefix("jobfinder-prompt-")
            .suffix(".ps1")
            .tempfile()
        {
            Ok(file) => file,
            Err(e) => {
                return PromptOutcome::Unavailable(format!(
                    "Could not create temporary PowerShell script for toast prompt: {e}"
                ));
            }
        };
        if let Err(e) = script_file.write_all(windows_powershell_script().as_bytes()) {
            return PromptOutcome::Unavailable(format!(
                "Could not write temporary PowerShell script for toast prompt: {e}"
            ));
        }
        let script_path = script_file.path().to_path_buf();

        let output = match crate::no_window::hide(&mut tokio::process::Command::new("powershell.exe"))
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script_path)
            .output()
            .await
        {
            Ok(output) => output,
            Err(e) => {
                return PromptOutcome::Unavailable(format!("Could not run powershell.exe for toast prompt: {e}"));
            }
        };
        drop(script_file);

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            return PromptOutcome::Action(parse_action_output(&stdout));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        PromptOutcome::Unavailable(format!(
            "Windows toast prompt failed ({}): {}",
            output.status,
            if stderr.is_empty() { "no error output" } else { &stderr }
        ))
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use super::*;

    pub async fn show_prompt() -> PromptOutcome {
        PromptOutcome::Unavailable("Interactive scan prompts are not supported on this platform yet.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * SECONDS_PER_HOUR;

    #[test]
    fn decide_skips_when_manual_only_snoozed_or_recent_and_asks_when_stale() {
        let now = 1_700_100_000;

        // Fresh state (never scanned): should ask.
        assert_eq!(decide(PromptState::default(), now, DAY), PromptDecision::Ask);

        // manual_only takes precedence over everything.
        assert_eq!(
            decide(
                PromptState {
                    last_scan: 0,
                    snooze_until: 0,
                    manual_only: true,
                },
                now,
                DAY,
            ),
            PromptDecision::Skip(SkipReason::ManualOnly)
        );

        // Active snooze skips until now >= snooze_until.
        assert_eq!(
            decide(
                PromptState {
                    last_scan: 0,
                    snooze_until: now + 1,
                    manual_only: false,
                },
                now,
                DAY,
            ),
            PromptDecision::Skip(SkipReason::Snoozed)
        );
        assert_eq!(
            decide(
                PromptState {
                    last_scan: 0,
                    snooze_until: now,
                    manual_only: false,
                },
                now,
                DAY,
            ),
            PromptDecision::Ask
        );

        // Recent scan (< 24h) skips; exactly 24h or older asks.
        assert_eq!(
            decide(
                PromptState {
                    last_scan: now - DAY + 1,
                    snooze_until: 0,
                    manual_only: false,
                },
                now,
                DAY,
            ),
            PromptDecision::Skip(SkipReason::RecentScan)
        );
        assert_eq!(
            decide(
                PromptState {
                    last_scan: now - DAY,
                    snooze_until: 0,
                    manual_only: false,
                },
                now,
                DAY,
            ),
            PromptDecision::Ask
        );
        assert_eq!(
            decide(
                PromptState {
                    last_scan: now - DAY - 3600,
                    snooze_until: 0,
                    manual_only: false,
                },
                now,
                DAY,
            ),
            PromptDecision::Ask
        );
    }

    #[test]
    fn parse_action_output_handles_known_actions_and_dismissals() {
        assert_eq!(parse_action_output("now\n"), PromptAction::ScanNow);
        assert_eq!(parse_action_output("  later \r\n"), PromptAction::Later);
        assert_eq!(parse_action_output("manual"), PromptAction::ManualOnly);
        assert_eq!(parse_action_output(""), PromptAction::Dismissed);
        assert_eq!(parse_action_output("   \n"), PromptAction::Dismissed);
        assert_eq!(parse_action_output("dismissed\n"), PromptAction::Dismissed);
        assert_eq!(parse_action_output("unexpected"), PromptAction::Dismissed);
    }

    #[test]
    fn notify_send_args_match_expected_flags_and_labels() {
        let args = notify_send_args();
        assert_eq!(
            args,
            vec![
                "--app-name=Jobfinder",
                "--urgency=normal",
                "--expire-time=0",
                "--wait",
                "--action=now=Scan now",
                "--action=later=Later",
                "--action=manual=I'll do it manually",
                "Jobfinder",
                "It's been a while since we scanned the job market.",
            ]
        );
    }

    #[test]
    fn detects_older_notify_send_option_errors() {
        assert!(is_unsupported_notify_send_error("Unknown option --wait"));
        assert!(is_unsupported_notify_send_error(
            "notify-send: unrecognized option '--action=now=Scan now'"
        ));
        assert!(!is_unsupported_notify_send_error(
            "GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown"
        ));
    }

    #[test]
    fn windows_toast_xml_and_script_include_all_three_actions() {
        let xml = windows_toast_xml();
        assert!(xml.contains("<text>Jobfinder</text>"), "{xml}");
        assert!(
            xml.contains("It&#x27;s been a while since we scanned the job market.")
                || xml.contains("It's been a while since we scanned the job market."),
            "{xml}"
        );
        assert!(xml.contains(r#"arguments="now""#), "{xml}");
        assert!(xml.contains(r#"arguments="later""#), "{xml}");
        assert!(xml.contains(r#"arguments="manual""#), "{xml}");

        let script = windows_powershell_script();
        assert!(script.contains("Windows.UI.Notifications.ToastNotificationManager"));
        assert!(script.contains("Register-ObjectEvent"));
        assert!(script.contains("Write-Output $result"));
    }

    #[tokio::test]
    async fn database_prompt_state_transitions_work() {
        let db = crate::db::open_in_memory().await.unwrap();
        assert_eq!(
            read_state(&db).await.unwrap(),
            PromptState {
                last_scan: 0,
                snooze_until: 0,
                manual_only: false,
            }
        );

        let now = 1_700_000_000;
        let snooze = 4 * SECONDS_PER_HOUR;
        let dismiss = 30 * SECONDS_PER_MINUTE;

        // "Later" snoozes for +4h.
        apply_action(&db, PromptAction::Later, now, snooze, dismiss)
            .await
            .unwrap();
        assert_eq!(read_state(&db).await.unwrap().snooze_until, now + snooze);

        // Dismissed sets +30m cooldown.
        apply_action(&db, PromptAction::Dismissed, now, snooze, dismiss)
            .await
            .unwrap();
        assert_eq!(read_state(&db).await.unwrap().snooze_until, now + dismiss);

        // "I'll do it manually" sets manual_only.
        apply_action(&db, PromptAction::ManualOnly, now, snooze, dismiss)
            .await
            .unwrap();
        assert!(read_state(&db).await.unwrap().manual_only);

        // Completing a scan records last_scan and clears snooze_until (leaving manual_only untouched).
        record_scan_finished(&db, now + 500).await.unwrap();
        assert_eq!(
            read_state(&db).await.unwrap(),
            PromptState {
                last_scan: now + 500,
                snooze_until: 0,
                manual_only: true,
            }
        );

        // Reset clears manual_only and snooze_until while preserving last_scan.
        set_snooze_until(&db, now + 9999).await.unwrap();
        reset(&db).await.unwrap();
        assert_eq!(
            read_state(&db).await.unwrap(),
            PromptState {
                last_scan: now + 500,
                snooze_until: 0,
                manual_only: false,
            }
        );
    }
}
