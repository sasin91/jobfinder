# JobFinder (desktop)

JobFinder: Recruiter's CV match as a standalone desktop app in Rust: one program with SQLite, Laya
built in and one local user, in its own window (iced). Its matching core is checked against a
fixed snapshot of expected answers (tests/parity.rs).

## What is where

| Rust | What |
| --- | --- |
| `src/desktop/` | the window: its screens, which print what the services give them |
| `src/matches/match_service.rs`, `src/job_scan/search_service.rs`, `scan_service.rs`, `src/account/account_service.rs`, `llama_setup_service.rs`, `src/setup/setup_steps.rs`, `src/dashboard.rs` | the work the screens call |
| `src/taxonomy.rs` | the lexical taxonomy lookup (match ranks without an embedding model) |
| `src/matches/free_reader.rs` | the free reading of a post and a CV, with the words it ignores and the soft skills |
| `src/matches/matcher.rs` | matching a post against a CV, and the legacy ranking |
| `src/matches/match_score.rs` | a match score as the screens show it |
| `src/db.rs`, `migrations/`, `queries/` | the SQLite tables and the longer queries |
| `src/server.rs`, `src/extension_api.rs` | the server on 127.0.0.1 and what the Jobnet extension asks it |
| `src/matches/match_model.rs` | saved matches in the database |
| `src/matches/match_result.rs`, `saved_match_row.rs`, `batch_row.rs`, `verdict_row.rs`, `disqualifier_notice.rs`, `apply_notice.rs`, `reject_button.rs`, `reject_reason.rs`, `match_documents.rs`, `document_box.rs`, `score_cursor.rs` | the view models the screens print |
| `src/matches/apply_instructions.rs` | how a post asks to be applied to |
| `src/profile.rs` | the profile as text |
| `src/matches/joblog.rs`, `joblog_panel.rs` | the Jobnet joblog entry (with `assets/danish_postcodes.json`) and its panel |
| `src/extension.rs` | ships `extension/jobnet-joblog` and writes it out for the browser |
| `src/matches/pdf_writer.rs`, `tailored_resume.rs` | documents as PDFs, and the tailored résumé's fields |
| `src/matches/match_prompts.rs` | extract_job, extract_cv and the judging |
| `src/matches/ai_match.rs`, `document_writer.rs`, `llm_key.rs` | the AI match, the writing, and which key and model a task runs on |
| `src/matches/page_reader.rs` | fetch_job: a post read from a pasted link |
| `src/matches/application_delivery.rs`, `cv_links.rs`, `resume_comparison.rs` | Apply and the résumé's comparison |
| `src/laya/laya_client.rs` | Laya, on `laya-server`'s model in this process |
| `src/pdf/` | lays the page out on A4 as dompdf 3.1 did and writes the PDF |

What the app builds in is in `../assets` (the taxonomy index, the Danish postcodes and the
fonts); the Jobnet extension lives in `../extension/jobnet-joblog`.

## Running it

    cargo run --release

opens the terminal dashboard from an interactive terminal. Use it to view scan
status, start a manual scan, snooze scheduled scans, or open the desktop app.
Press `z` to snooze scheduled scans for one hour.
First launch opens Setup. Press `s` to return to Setup and `j` to see saved
matches in Best match order. Setup progress and ranking priorities are shared
with the desktop app.
Press `t` for the live Task Manager and `g` there to open its full desktop view.
The terminal also shows an active scan when the desktop is closed. For a desktop
on a custom port, start the terminal with `jobfinder tui --port <port>`.
On Omarchy, the dashboard offers to install the scan widget.

    cargo run --release -- --desktop

opens the app's window (`src/desktop/`): Match, with the dashboard's status rows and your
best matches, the Task manager (what JobFinder runs now and for how long: scans, matches, model
calls, browsers, PDF readers, downloads, llama-server and Laya; right-click a row to pause, resume or stop it;
a row's link opens in the browser),
and Settings, with a status line for Laya and the local model under both. The
app is also served on http://127.0.0.1:8765/match, for the Jobnet extension and for what the
window can't do yet, which its buttons open in your default browser. Starting it again on the
same database brings the window to the front.
(`--port`, `--database file`, `--laya folder`, `--browser` for the page instead of the window,
`--no-browser` for neither, and `--tailscale-name` for your phone:
see [../docs/phone.md](../docs/phone.md)). The served page is the match page,
with its CSS and JS (`assets/match/css`, `js`, and Trongate MX from `assets/js`, built into the exe), for
one local user who is always signed in:
calls, browsers, PDF readers, downloads, llama-server and Laya; right-click a row to stop it),
and Settings (Language models, Local model, Job searches, Setup, Jobnet extension, Learned
terms), with a status line for Laya and the local model under them. Starting it again on the
same database brings the window to the front. Its options are `--port`, `--database file`,
`--laya folder` and `--llama folder`. For one local user, always signed in, the window has:

- the saved matches by list (Shortlist, All, Applied not on Jobnet yet, On Jobnet, Rejected),
  best first, with Show more and the 30-second refresh;
- a saved match's result, with its notices (location, how to apply) and its application and
  résumé as written;
- Not interested and Bring back;
- the free keyword match of new posts against your profile or a chosen CV, one post or up to 10
  ranked;
- with your own key (below), the AI match: the post and CV read by the model (extract_job,
  extract_cv), what the taxonomy can't decide judged by it, scored and saved; a post read from a
  pasted link (fetch_job), public web pages only, never this computer or the home network;
- the job application and the tailored résumé written for a saved match, each writing kept as
  a new version: the box shows the newest, with the earlier ones listed under it (when, by which
  model, with which notes) to copy or save as a PDF; the résumé's own match against the post
  next to the CV's;
- Apply: by email (recipient, subject, body, mailto link) or on the employer's site, with the
  PDFs and your profile links, and the match's Jobnet joblog entry;
- the application, the tailored résumé, the CV and the job post as PDFs;
- reading a PDF CV's text in the app (`src/pdf_text`, with the pdf-extract crate, in a child
  process), so it works offline;
- Language models and Local model, below;
- Laya's reading of the free match and the AI match, when its model is there (below).

The server on http://127.0.0.1:8765 is only for the Jobnet extension (`src/extension_api.rs`:
the saved matches, a joblog entry, the joblog status, the PDFs it attaches, and a post sent from
the browser) and for a second start to find this one (`src/instance.rs`). There are no web
pages.

## Laya

Laya reads a match's requirement verdicts (the Laya summary) and answers how likely the CV meets
every requirement and how good a fit it is, 0 to 4; the result shows it as one line under the
score. The model is `laya-server`'s, run inside the app on ONNX Runtime (linked into the exe), so
no Laya service or Python is needed. It needs the exported English checkpoint in one folder,
`%APPDATA%\JobFinder\laya` (next to the database, or `--laya folder`):

    laya\rl_agent_config.json
    laya\tokenizer\            (tokenizer.json, tokenizer_config.json, ...)
    laya\laya.onnx
    laya\laya.onnx.data         (1.7 GB)

that is, the checkpoint folder and the two files `export.py` writes (see
`../laya-server/README.md`, "One-time: export the model"). Without `laya.onnx` there, the app
says so at start and the matches go on without a Laya line. The model loads with the first match that needs it (a few seconds, about 1.5 GB of memory), and
is let go again after five minutes unused, so the app left open holds no model. When it can't load or answer, the result says why under the score and
the log has it too; the score doesn't depend on it. There is no per-visitor limit: the model
answers only you.

## PDFs

`pdf_writer` reads a document and builds a small page (`pdf::page`, which prints as HTML; the
parity tests compare it). `pdf::layout` places it on A4 the way dompdf 3.1 does: Helvetica, 16 mm side and
18 mm top and bottom margins, the page's styles, dompdf's line boxes, margin collapsing and page
breaks (div.keep, two-line orphans). Checked against dompdf's own PDFs of 120 generated letters,
résumés, CVs and job posts, every line lands on the same page within 0.1 pt. Text with a letter
Helvetica lacks is set in DejaVu Sans, with only the letters used embedded
(`assets/fonts`, Bitstream Vera licence).

The server only answers requests whose Host is its own address, and only takes changes (POST)
from the app itself and the Jobnet extension (their Origin), so other sites open in the browser
can't use it.

## The API key and the language models

The AI features run on your own keys, saved on Language models (`account`): an OpenAI key, an Anthropic key, or a local OpenAI-compatible server
such as Ollama (`http://localhost:11434/v1`) or LM Studio (`http://localhost:1234/v1`), which
needs a model name and usually no key. One key is kept per provider, in the database's
`secrets` table, sealed with XChaCha20-Poly1305 under the database's data key. That key is in
its own file beside the database (`jobfinder.sqlite-key`), wrapped with DPAPI for your Windows
user on Windows and readable only by you elsewhere, so a copy of the database alone opens no key
(`account::data_key`). Keys saved before this were in Windows Credential Manager (the keyring on
Linux); the app moves them into the table at start and removes them there (`account::former_keys`).
`llm_keys` keeps a row per provider with the model, address, the key's last 4 characters
and the uses it is picked for (each use on one key at most); `llm_task_models` keeps the
model each task runs on, on its use's key (`account/task_model.rs`). A key saved before keys were kept
per provider (`user_llm_keys@…`) moves to its provider's credential the first time it is read.
Keys saved while the names had the user's id in them (`user_llm_keys:1:{provider}@…`) move to
the names without it at the first start after migration `0010_one_local_user`. "Check key" sends one
tiny request and says whether it was answered.

`src/llm` is modules/llm: `Llm::use_key` picks the adapter, and `structured()` asks for one JSON
answer that follows a schema. `openai` speaks Chat Completions (and the Responses API with web
search), also for a local server at its `base_url`; `anthropic` speaks the Messages API with
structured output, effort and server-side refusal fallbacks. With no model named, a key runs on
gpt-5.4-mini (OpenAI) or claude-sonnet-5-5 (Anthropic). A call waits up to 180 seconds; errors
come back in the provider's own words for the window, and the log gets the status, the rate-limit
headers and the body, with any key in it cut to its prefix.

The Match screen runs each AI step on the key picked for that use: evaluating job
posts (extract_job, extract_cv, the judging in match), writing applications, tailoring résumés.
With no key picked for evaluating, the free reader reads the post and CV instead, so a match is still
saved and can have its application and résumé written. Without a key for a use, the window says
why (none saved, none picked for the use, or its key no longer kept or sealed with another key file) and goes to Language models.

## The Jobnet extension

The app carries `extension/jobnet-joblog` and writes it to a `jobnet-joblog` folder next to the
database at every start (`%APPDATA%\JobFinder\jobnet-joblog`). Load that folder once in Edge or
Chrome (extensions page, Developer mode, "Load unpacked"); Settings, Jobnet extension shows the
folder and the steps. After an update, press
Reload on the extension. Its manifest `key` fixes its ID, the one `src/extension.rs` lets in.

## Import applications from your Inbox

Open **Settings → Application inbox**. If you already use TideMail, choose **Use TideMail**
to read its local Inbox cache using your configured accounts. Set `messages.search` and
`messages.read` in TideMail's [agent permissions](https://github.com/allisonhere/tidemail/blob/v1.12.0/docs/cli.md#agent-permissions-and-approval).
TideMail must sync the messages before JobFinder can import them.

With **Direct IMAP**, connect your mailbox using IMAP over TLS. For Gmail, use
`imap.gmail.com`, port `993`, your full email address, and a Google app password.
Google app passwords require 2-Step Verification and may be unavailable on some accounts.

Manual and scheduled scans check the Inbox for Danish confirmations such as “Din
ansøgning er blevet sendt til …”. JobFinder keeps the employer, job title and recognised job ad
link when present, and uses the confirmation date as the application date. Find the results
under **Applied, not on Jobnet yet** in JobFinder and in the extension on Jobnet's **Opret
joblog** form. Review the filled fields, complete any missing details, and press **Gem**.

Both sources are read-only and the import runs locally. JobFinder stores a direct IMAP
app password in its encrypted local vault. Use **Disconnect Inbox** to stop checking mail
and remove any saved password.

## Database

The app keeps its data in one SQLite file, `%APPDATA%\JobFinder\jobfinder.sqlite` on Windows.
Its tables are cv_match's MariaDB tables (`migrations/`, applied in order at start-up and
recorded in `schema_migrations`) without the `cv_match` prefix, since the whole app is the
match: `cv_matches` is `matches`, `cv_match_id` is `match_id`, `cv_match_items` is
`match_items`, and so on. Besides the names, there are these changes:

- There is no `trongate_users`: the app has one local user, so no table has a
  `trongate_user_id` (migration `0010_one_local_user`).
- The profile is one row (migration `0011_one_user_schema`): `candidates` and
  `candidate_profiles` are `profile` (its `id` is always 1, and the login columns,
  `postal_code` and `open_to_work` are gone), and `candidate_profile_entries`, `_lines` and
  `_links` are `profile_entries`, `profile_lines` and `profile_links`, without
  `candidate_id`. `candidate_resumes` isn't kept: nothing used it.
- `user_llm_keys` is `llm_keys`, and `user_llm_use_models` is `llm_task_models (task, model)`.
- `llm_keys.uses` (a SET) is three yes/no columns, `use_for_resume`,
  `use_for_application` and `use_for_job_evaluation`; `base_url` is set for a local model.
- The API key itself is sealed in the `secrets` table, so `llm_keys` has no key column.
- The documents written for a match (its application and tailored résumé) are versions in
  `documents` instead of `matches.application_text` and `resume_text`, so writing one again
  keeps the one before; the newest is the one shown. Each version records the model that wrote
  it (`written_by`) and the notes it was written with. The résumé's fields (`match_resumes`,
  `match_resume_entries`, `match_resume_lines`) hang on the résumé version
  (`document_id`) instead of the match.
- The CV a match was made with is a document too (kind `cv`), instead of
  `matches.cv_name` and `cv_text`. `match_documents` says which match uses which document, so
  a CV is kept once however many matches are made with it; a document no match uses any more
  is deleted with the last one (migration 0004).
- `matches` has four more columns for the still-open check (`matches::still_open`, migration
  0008): the post's application `deadline`, when its page was last read for it
  (`still_open_checked_at`), and when and why the job was found closed (`closed_at`,
  `closed_why`). A closed job leaves the Shortlist and All for the "No longer open" list.

While the app is new, `migrations/0001_schema.sql` is changed in place instead of getting new
migrations. A database made from an older version of it is refused at start with a message
saying so: move `jobfinder.sqlite` aside and start again.

### Queries

The app talks to its database through [sqlx](https://github.com/launchbadge/sqlx). Its queries
use the `query!` macros, which check the SQL, its parameters and the Rust types of its columns
at compile time. A query of more than a few lines is its own file in `queries/` (read with
`query_file!`); a short one is a raw string `r#"..."#` laid out like a heredoc where it is used.

The checks run against `.sqlx/`, the descriptions of every query, which is committed, so a
plain `cargo build` needs no database. After adding or changing a query, write them again
against a database made from `migrations/` (`cargo install sqlx-cli --no-default-features
--features sqlite` once):

    $env:DATABASE_URL = "sqlite:target/sqlx-dev.sqlite"   # PowerShell; export DATABASE_URL=... elsewhere
    sqlx database reset -y
    cargo sqlx prepare -- --all-targets

and commit `.sqlx/` with the change. CI fails when it doesn't match the queries.

## Tests

    cargo test --release

`tests/parity.rs` runs every case in `tests/fixtures/parity.json` through the Rust code and
compares the answer with the expected one: 3,092 taxonomy lookups (the skill names of the 200 labelled ads
in `eval/data/gold.jsonl`, plus typos and edge cases), the free reading of synthetic posts and
CVs, all 28 post x CV matches (criteria, verdicts, score, Laya summary) and 27 texts read for how
the post asks to be applied to, and the joblog: 343 deadlines, working hours, places and contact
people, 16 saved matches filled in as joblog entries and 10 days applied in Danish time; and
the 53 PDF pages and 7 download names Pdf_writer makes of letters, résumés, CVs and job posts;
and Laya's two questions, 11 of its answers as Laya_client reads them and the line Match_result
prints for each and for a failure. The model itself isn't in the repo, so the tests never run
it; `laya-server`'s own tests check it against Python's laya when its files are there.

The fixtures are a fixed snapshot of what the web app answered for these cases. When a change
to the matching is meant to change an answer, change the expected answer in `parity.json` in
the same commit, so the diff shows what moved.

`tests/server.rs` sends the Jobnet extension's requests to the server: the history, a joblog
entry and its status, the PDFs, a post sent from the browser, a second start, and requests from
other sites. `tests/ai_work.rs` runs the AI match and writing against a stand-in for a local
model on 127.0.0.1; `tests/match_service.rs`, `job_scan_service.rs` and `account_service.rs`
call the rest of the work the window calls. `tests/llm.rs` calls each adapter against a stand-in for its API on
127.0.0.1 and checks the request it sends and how it reads the answers and failures.

CI (`.github/workflows/app.yml`) runs fmt, clippy and the tests on Windows, and checks `.sqlx/` is what the queries are.

## Running in the background

JobFinder is meant to sit in the background without getting in the way:

- llama-server starts on the first call that needs the local model and stops after five minutes
  unused; Laya's model loads and unloads the same way (`src/idle.rs`).
- llama-server runs at below-normal priority on half the processor's cores, one request at a
  time, and llama.cpp puts as many layers on the graphics card as fit in its free memory, so the
  model isn't spilled into shared memory. The headless browser of the job scan runs at
  below-normal priority too, and the scheduled scan runs below normal anyway.
- The job scan pauses ten seconds between posts, and waits while a game or presentation runs.
  After an hour of that it stops, and the next scan matches the posts left. A game counts when
  Windows is in its full-screen "do not disturb" state, the app in front is in the Xbox Game
  Bar's list of games or in a folder the Epic Games launcher or Battle.net installed a game in,
  any program, in front or behind, keeps a quarter or more of the graphics card's 3D engine
  busy (Windows' GPU counters, any game without a list; not the desktop or a model server),
  Steam runs a game (its RunningAppID), or Feral's gamemode runs one on
  Linux (`src/game_mode/`; the answer is kept ten seconds).
- While a game runs, llama-server stops as soon as no call needs it, and the AI's work that
  would run on this computer goes to the OpenAI key, else the Claude key, so the scan doesn't
  wait. Without a cloud key the scan waits as above (`src/game_mode/stand_in.rs`). There is no
  setting for it.
