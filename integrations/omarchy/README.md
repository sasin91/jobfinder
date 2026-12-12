# JobFinder scan widget

The optional Omarchy widget shows scan origin, activity and progress in the bar
and its details card. Counts describe searches handled and posts handled in the
current batch. The card identifies the selected model and whether it came from
the task settings or gaming standby. When a game blocks the scan, it shows why
the scan is waiting. The widget polls locally every two seconds during a scan
or while the card is open, and every ten seconds while idle.

Use the card to start a manual scan, pause, resume or stop the active scan,
snooze scheduled scans, view and mark notifications read, or open the desktop
Task Manager. Unread notifications also appear as a count beside the bar icon;
clicking a notification opens its page in the desktop app and marks it read. The
card also shows the live desktop task
tree for this database, including subtasks, elapsed time and pause or stop
state. The list refreshes every two seconds while the card is open. An
in-flight step can finish before the scan pauses. The Task Manager shortcut uses
the desktop port saved at installation
or the default port. Set the widget's `port` option for a custom desktop port.

The card shows the same top three shortlisted matches as the desktop dashboard,
with company and score. Click **Open shortlist** to jump straight to the
shortlist in the desktop app, click a job to open that match in JobFinder, use
its web-link button to open the posting in the browser, or reject a match
directly (with inline Undo). The shortlist is read locally and is available while
the desktop is closed.

On a running Omarchy session, JobFinder offers to install the widget on startup.
In the terminal dashboard, press `i` and confirm with `y`. On the desktop, accept
the install prompt. JobFinder adds the widget to the right side of the bar and
configures it for the executable and database you started with. Desktop and
terminal launches refresh app-installed widget files from the running build
while preserving the widget's saved configuration.

By default, the widget appears in its saved bar position while a JobFinder
desktop window, terminal dashboard, scheduled prompt, or scheduled scan is
active. It unloads when the last one ends. The bar can take up to two seconds to
detect the change.

To keep the widget available all the time, turn off unloading in the widget's
Omarchy bar settings.

```sh
omarchy bar set jobfinder.scan unloadOnExit false --json
```

Set `unloadOnExit` to `true` to restore the default.

For manual installation, the widget defaults to the executable on PATH and the
saved database location. Inline widget settings `executable` and `database`
accept absolute paths. To try the plugin from a checkout, validate the
`scan-status/` directory, link it under `~/.config/omarchy/plugins/jobfinder.scan`,
then enable `jobfinder.scan` using Omarchy's plugin menu.

Snooze delays scan prompts for one hour across processes. It also asks an active
scan with scheduled origin to stop through the existing cooperative stop path.
Completed matches remain saved. A post interrupted mid-match can be retried.
A manual scan can start or continue during the snooze. For command-line testing,
use `jobfinder scan --manual`, `jobfinder scan --scheduled`, or `jobfinder prompt` with
`--database <file>`. The GUI's Scan now button starts a manual run.

Scheduled systemd triggers run `jobfinder prompt` so boot/login timers ask before scanning.
If you choose **I'll do it manually**, re-enable scheduled prompts with
`jobfinder schedule --enable` (or `jobfinder schedule --reset-prompt`).

To keep the interactive prompt visible in `mako` until you choose an action, add this optional
section to `~/.config/mako/config`:

```ini
[app-name=Jobfinder]
default-timeout=0
ignore-timeout=1
```

In Language models → Under gaming, Wait quietly is the default. Selecting a
saved cloud provider authorizes its use during gaming. If that key becomes
unavailable, work waits or reports the unavailable key. New scan model-call
records contain the provider and outcome. Earlier history stays in the database.
