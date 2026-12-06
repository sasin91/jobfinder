# JobFinder scan widget

The optional Omarchy 4.6 widget in `scan-status/` reads `jobfinder scan-status` every
ten seconds. Click the label for the origin, start time, last provider used and
snooze deadline. The snooze button runs `jobfinder scan-snooze`. The label reports
manual or scheduled work. No graphics hardware inference is made.

Use a JobFinder build that includes these commands and open the desktop once to
upgrade the database. The widget uses the executable on PATH and the saved
database location. Optional inline widget settings `executable` and `database`
accept absolute paths. To try the plugin from a checkout, validate the
`scan-status/` directory, link it under `~/.config/omarchy/plugins/jobfinder.scan`,
then enable `jobfinder.scan` using Omarchy's plugin menu.

Snooze lasts one hour across processes. It prevents scheduled admission and asks
an active scheduled scan to stop through the existing cooperative stop path.
Completed matches remain saved. A post interrupted mid-match can be retried.
A manual scan can start or continue during the snooze. For command-line testing,
use `jobfinder scan --manual` or `jobfinder scan --scheduled` with
`--database <file>`. The GUI's Scan now button starts a manual run.

In Language models → Under gaming, Wait quietly is the default. Selecting a
saved cloud provider authorizes its use during gaming. If that key becomes
unavailable, work waits or reports the unavailable key. New scan model-call
records contain the provider and outcome. Earlier history stays in the database.
