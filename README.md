# OmniDownloader

OmniDownloader is a broadcast-grade media ingest daemon for a television
newsroom. Mails and web links go in. Sony XDCAM HD422 1080i50 MXF files come
out, and the daemon puts them atomically into the broadcast ingest
watchfolder that playout monitors.

It is pure Rust, one `omni-ingest.exe`, and it runs as a Windows service.

**Version:** 1.7.0 (2026-12-30). See the
[release notes](docs/RELEASE_NOTES.md) ([Ελληνικά](docs/RELEASE_NOTES.el.md)).

**Author:** Alex Fountas · Master Control engineer

---

## Documentation

| Guide | English | Ελληνικά |
|---|---|---|
| **Release notes**: what is new in 1.7.0 (far fewer approvals: the system decides from the evidence and asks only when there is a doubt, full quality with sound from more players, preview and «Κατέβασμα» in the Email tab), 1.6.0 (each video of Instagram, X and public Facebook posts, downloads without holes, warnings for a source without sound, attachments tried again, «Ingest στο Dalet» with a copy as an experiment, a desk that keeps its header and tabs on screen), 1.5.0 (long videos sent whole or as a piece, preview on the desk, names from the title of each link, a daily limit and a usage card for the language model, videos of articles on unknown sites), 1.4.0 (a calmer desk grouped by need, recommended rejections and suggested ignore rules, all the videos of an article, own videos of many Greek sites, performance settings), 1.3.0 (two-digit file numbers, a folder for each mail, the LLM assist for «ΣΤΟ ΟΝΟΜΑ …», video names from the article headline, Telegram and Daily Mail videos, full-quality euronews files, unknown players that MCR approves), 1.2.0 (the MCR desk: today first and one line for each earlier day, «Χωρίς βίντεο», the «Απόρριψη» menu, «Αναίρεση» where you click, the same video buttons on each tab, the E and Z keys, sounds for today's videos only, «Προσοχή» and the messages), 1.1.5 (Connatix article videos go to review when they cannot be read, «Έγινε ingest» undo fixes, no `#omni-item` in desk links), 1.1.4 («Ολοκληρώθηκε», «Αρχειοθέτηση» and «Έγινε ingest» on a video, «ΓΙΑ …» for a colleague, X posts with more than one video, the assist journal), 1.1.3 (discard and archive mail, «Καθαρισμός λίστας», mail read only from today), 1.1.2 (mail ignore rules, removable desk jobs), 1.1.1 and 1.1.0 (tray icon, day folders, egress proxy, yt-dlp recovery and more); for 1.0.0, what the product does, the on-air format, the main features, the safety behaviours, the system requirements and the known limits | [RELEASE_NOTES.md](docs/RELEASE_NOTES.md) | [RELEASE_NOTES.el.md](docs/RELEASE_NOTES.el.md) |
| **User Guide**: the MCR desk and the journalist panel, job states, approvals, the action when a job stops | [USER_GUIDE.md](docs/USER_GUIDE.md) | [USER_GUIDE.el.md](docs/USER_GUIDE.el.md) |
| **Administrator Guide**: installation and upgrade, configuration, the toolchain, cookies, health lines, scheduled maintenance, the command line, error codes, troubleshooting | [ADMIN_GUIDE.md](docs/ADMIN_GUIDE.md) | [ADMIN_GUIDE.el.md](docs/ADMIN_GUIDE.el.md) |

If the two languages are different, the English text applies.

**Quick start for a station:**

1. Get `OmniIngest-Setup-<version>-<date>-<arch>.exe` and its `.sha256` from a
   release. Use `x64` for a 64-bit Intel or AMD server.
2. Check the hash.
3. Run the Setup file on the server. Setup installs the Windows service and
   then opens `http://127.0.0.1:8080/admin` on the server.
4. Sign in as `Admin` / `Admin`. This account works only on the server
   itself. The setup wizard replaces it with your own administrator and
   shows the steps for the watchfolder and the mailbox.

Setup also upgrades, changes the service account (Settings → Apps →
OmniIngest → Modify) and uninstalls. The command-line alternative is
`Install.cmd` in the release zip. For each page, the unattended `/quiet`
install and its exit codes, refer to
[Administrator Guide, section 2](docs/ADMIN_GUIDE.md#2-installing).

---

## The problem

A journalist sends a numbered rundown by mail: ten stories, each with a link.
A link can go to a social post, to a news portal article, or to a video three
iframes deep in a page that works only after you accept cookies. Before this
system, a person in Master Control used one hour each day to do this work
manually:

1. download the videos;
2. rename them to the playout convention;
3. transcode them with a preset;
4. put them in a watchfolder, while the bulletin time comes nearer.

The manual procedure fails in expensive ways:

- A file with the wrong frame rate shows judder on air.
- A file with two audio channels instead of eight is silent on the channels
  that the gallery uses.
- Playout ingests a file that is still in the copy, and the file is not
  complete.

The desk does not see these errors. The audience sees them on air.

Thus the objective was never "download videos". The objective is: **make a
file that is correct by construction, or make no file and give the reason.**

---

## The design

### 1. The output format is a contract, not a setting

The on-air specification is fixed, and each part of it is important. Playout
rejects or plays incorrectly a file with one incorrect parameter, and usually
it gives no error.

| | |
|---|---|
| Container | SMPTE RDD9 OP1a MXF (`bmxtranswrap -t rdd9 --tc-rate 25`) |
| Video | MPEG-2 4:2:2 Profile @ Main Level, 1920×1080 |
| Bitrate | 50 Mbps **constant** — `-b:v`, `-minrate` and `-maxrate` all 50M |
| Frame rate | exactly 25 fps — never 29.97 / 30 / 50p / 60 |
| Scan | interlaced, top field first (`+ildct+ilme`, `-top 1`) |
| Chroma / colour | `yuv422p`, Rec.709 |
| GOP | 12, with 2 B-frames |
| Audio | **exactly 8** discrete mono PCM 24-bit 48 kHz tracks (EBU R48): ch 1–2 programme L/R, ch 3–8 silence |
| Loudness | EBU R128, −23 LUFS / −1 dBTP |

The system does not trust the encoder command alone. It enforces the format
two times:

- **Contract tests on the argument builders.** Pure functions make the
  ffmpeg and bmxtranswrap command lines. The tests check the exact
  arguments. If you change `-g 12` to `-g 15`, a named test fails.
- **A compliance gate before delivery.** The system probes the complete MXF
  and compares it with the specification: dimensions, pixel format, field
  order, stream count, bitrate mode. A file that does not agree never goes
  into the watchfolder. It goes to review.

The second check is necessary because the first check proves only the
command that the system *intended*. Only a probe of the real file proves the
result.

### 2. Test the failure that occurs, not the easy assertion

The most useful defect in this codebase was a filter chain that halved the
frame rate of progressive sources. The output file still showed 25 fps and
top field first, because a later `-r 25` duplicated the halved frames. All
the usual checks passed. On air, each camera pan had judder.

A frame-count check cannot find this defect. A count of *unique* frames
finds it:

| | frames | unique frames (`mpdecimate`) |
|---|---|---|
| old chain | 250 | **125** |
| fixed chain | 250 | **250** |

This became a rule for each repair:

1. Find the observation that makes the repaired system different from the
   broken system.
2. Assert *that* observation.
3. Break the code on purpose and make sure that the test fails.

Many tests in this repository have a recorded negative control for this
reason. One concurrency test, when inverted, shows the original defect and
gives it in words: *"8 jobs were RUNNING at once with only 2 worker
permits"*.

### 3. Partial failure is the normal case

Web video extraction fails frequently, for ordinary reasons. A video is
geo-blocked, a portal changed its embed, a link goes to a file-locker page, a
site wants consent before it loads a player. The system makes sure that no
such failure makes an incorrect file or a silent stop:

- Each job has a **lease with a heartbeat**. If a worker stops, the system
  puts its job back in the queue. The job does not stay in `DOWNLOADING`.
- Each external tool runs with a **time limit and a process-tree kill**. Thus
  a stopped ffmpeg cannot keep a worker slot.
- The system **sorts failures into error codes**, and each code has a retry
  policy. A temporary HTTP error gets retries with backoff. A deleted video
  gets no retry. A failure that needs a browser goes to the sniffer.
- Each problem that the system cannot solve becomes a **review item in the
  MCR panel**, with the reason. There, an operator can paste a correct URL
  and send the job through again. Thus there is no incorrect file on air and
  no job that goes away without a trace.

The pipeline never writes a terminal status. The worker that holds the lease
writes it. Thus two workers cannot put a job into an inconsistent state.

### 4. Never damage what is already on air

Delivery is the last step, and it must be simple and safe:

- The system writes to `.{name}.mxf.tmp`, does an fsync, checks the size,
  and then does an **atomic rename**.
- The system **never overwrites** a file in the watchfolder. If the name is
  already there, the new file gets a `_N` suffix, because the existing file
  can be in a rundown.
- The copy path is the *only* path. An earlier version had a rename shortcut
  for a watchfolder on the same volume. Thus the copy logic, which must be
  correct on the SMB share, ran only for a remote watchfolder. That was
  incorrect: the path with the most risk must be the path that always runs.

### 5. Deterministic first, model second

Mail parsing is the one location where a language model is really useful.
People write rundowns in prose, with numbering that is not consistent. But a
newsroom cannot stop when a model endpoint is down. Also, a model that
invents a URL is worse than a model that finds nothing.

Thus the parser is deterministic. The model is an *assist*, and the system
checks each answer before it uses it. A test can prove this rule: **with no
model, the parser must make the same set of jobs.** Language handling is in
the configuration, not in the code. The prompt, the keyword transliteration
and the journalist-name resolution are all configuration. Thus a station can
set its own language and does not change the code.

### 6. The operator network is not always available

The daemon serves the panels itself, and the panels load **nothing from the
internet**: no CDN stylesheet, no icon script, no web font. There are two
reasons. The second reason is the important one:

- Master Control workstations are frequently on a restricted or offline VLAN.
  There, CDN assets make the panel show as plain text, at the time when an
  operator needs it.
- A CDN `<script>` tag is unsigned third-party code with full DOM access. It
  runs on a machine that can write to the playout share.

A test reads the shipped assets and fails on each external reference. The
same test does not let the code build HTML from strings. Job URLs and error
messages come from mail. An older version put them into the page with
`innerHTML`. That gave a path from "a person sent a mail to the newsroom" to
"a script ran in the browser of an operator".

### 7. Security for the real threat model

The threat is not a targeted attacker. The threat is the newsroom LAN, where
each PC can get to each other PC, and one keystroke can make a
misconfiguration. Thus:

- **Each route declares its policy** with a typed extractor. A test reads the
  route table and fails on each route that the access matrix does not name.
  The defects that this replaced were not small bugs. They were routes with
  no policy, and one of them could change the playout watchfolder without a
  session.
- **Convenience has a limited scope.** The MCR desk does not show the sign-in
  page, but only for the client networks that an administrator names in
  CIDR form. Other clients that can get to the port must sign in.
- **The default account does not work from the network.** A new installation
  makes `Admin` / `Admin` one time. It signs in only on the server itself.
  Until you change its password, it can only change the password, make a
  different account, or sign out.
- **Secrets are encrypted at rest** with Windows DPAPI at machine scope. No
  API reads a secret back. The panel shows only whether a secret is set. An
  attacker with an admin session can overwrite the mailbox password, and
  this is visible, but cannot read it.
- **A database error is not a sign-out.** If the database does not answer
  during a session check, the server answers 503 `DATABASE_UNAVAILABLE` with
  a Greek message. The session stays valid.

### 8. Upgrades and failures can be recovered

- **Schema migrations** are ordered and append-only. Before a pending
  migration runs, the system makes a backup through SQLite (thus the backup
  also has the latest commits from the WAL). A schema change never means
  "delete the database", because that loses the record of what went on air.
- **Tool updates are staged and verified.** The system checks the checksum of
  a new yt-dlp against the release manifest, stages it, and swaps it only
  when no download is in progress. It keeps the previous build for a
  one-click rollback, because a release that breaks an extractor is an
  ordinary event.
- **Each path starts at the install directory**, never at the working
  directory. For a Windows service, the working directory is `System32`. An
  older version thus made a second, empty database there, and the operator
  saw an empty queue.

---

## Architecture

The Cargo workspace has eight crates and two binaries: `omni-ingest.exe` (the
daemon and its command line, from the root package) and
`OmniIngest-Setup.exe` (the installer).

| Crate | Responsibility |
|---|---|
| `omni-core` | config, paths, SQLite repository, migrations, auth, secrets, process runner, scheduler, health, tool pins and updates |
| `omni-broadcast` | download → transcode → rewrap → verify → deliver pipeline |
| `omni-browser` | CDP stream sniffer, unified adblocker, a limit on browsers at one time, file-locker capture, repair recipes, site sign-in |
| `omni-email` | Microsoft Graph and `.eml` mail sources, MIME decoding, deterministic parser, LLM assist, the MCR mail view |
| `omni-web` | Axum server, session auth, MCR / admin / user / board panels, SSE |
| `omni-service` | Windows Service Control Manager integration, Event Log |
| `omni-cli` | `install` / `uninstall` from a release folder (`Install.cmd`), answer-file `setup`, service, `admin` recovery and `secrets` commands |
| `omni-setup` | `OmniIngest-Setup.exe`: installs, upgrades (with the way back), changes the service account and uninstalls, with pages or `/quiet` |

The codebase keeps these rules:

- One queue-insertion function. Thus no job can bypass deduplication.
- One process runner. Thus no external tool runs without a time limit.
- One API helper in the front end. Thus no call can forget the CSRF header.
- Timestamps are `Option`. When there is no value, the panel shows a blank,
  never "now".

## Build

Requirements:

- Windows, and a stable Rust toolchain (2021 edition) with the MSVC target.
- The Visual Studio Build Tools (C++): the MSVC linker, and the C compiler for
  the SQLite source that `rusqlite` bundles.

There is no other build step: no Node, no npm, no Python.

```powershell
cargo build --release --locked
cargo test --workspace --locked
```

`--locked` stops the build if `Cargo.lock` does not agree with the manifests.
CI and `scripts\package.ps1` use it.

The external tools are **not** in this repository. They are in `bin/`. A
running daemon installs or repairs them from **Admin → Maintenance →
Toolchain**. `scripts\package.ps1` copies them into a release.

| Tool | Version | Source |
|---|---|---|
| `ffmpeg.exe`, `ffprobe.exe` (x64 hosts, and when the system cannot find the CPU type) | 9.0.2, pinned by SHA-256 | [gyan.dev](https://www.gyan.dev/ffmpeg/builds/) full build |
| `ffmpeg.exe`, `ffprobe.exe` (ARM64 hosts) | 9.0.2-39-g7adfbe40dc, pinned by SHA-256 | [BtbN](https://github.com/BtbN/FFmpeg-Builds) native ARM64 GPL build |
| `bmxtranswrap.exe` (x64 build on all hosts; emulated on ARM64) | 1.6.0, pinned by SHA-256 | [bmx](https://github.com/bbc/bmx) (BBC) |
| `yt-dlp.exe` | latest stable, verified nightly update | [yt-dlp](https://github.com/yt-dlp/yt-dlp) releases |
| `deno.exe` | latest | [Deno](https://github.com/denoland/deno) (yt-dlp needs it for YouTube) |

The encoder and the wrapper are pinned on purpose. The broadcast output was
validated with these exact builds, and the system never updates them
automatically.

To make a release under `dist\`, run the command below. The release is the
folder, its zip, and `OmniIngest-Setup-<version>-<date>-<arch>.exe` with its
`.sha256`. `-Arch x64` is the default. `-ToolsDir` and `-RuntimeDir` give the
location of the tools and of the C++ runtime DLLs of that architecture. For
the details, refer to the Administrator Guide, section 2.

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\package.ps1 -Arch x64
```

## Run

```powershell
# copy the example config and edit it
copy config.example.json config.json

# console mode
.\target\release\omni-ingest.exe run

# first run: open http://127.0.0.1:8080/admin on this machine and sign in
# as Admin / Admin (the setup wizard opens); or apply an answer file from
# another installation (setup wizard, IT mode → Download answer file)
.\target\release\omni-ingest.exe setup --answer omni-answers.json

# the result of each mail; read one mail again at the next poll
.\target\release\omni-ingest.exe mail-history
.\target\release\omni-ingest.exe mail-reprocess --subject "VIRAL"

# account recovery: list the accounts, set a new password (the command asks
# for it; it is not an argument), make an administrator when none can sign in
.\target\release\omni-ingest.exe admin list-users
.\target\release\omni-ingest.exe admin reset-password admin@example.gr
.\target\release\omni-ingest.exe admin create-admin new-admin@example.gr
.\target\release\omni-ingest.exe admin deactivate old-admin@example.gr
.\target\release\omni-ingest.exe admin activate old-admin@example.gr

# credentials never go in config.json
.\target\release\omni-ingest.exe secrets set graph.client_secret
.\target\release\omni-ingest.exe secrets list
.\target\release\omni-ingest.exe secrets clear graph.client_secret
# a secret store that cannot be opened: stop the service first; the old store
# is renamed, never deleted, and you enter the secrets again
.\target\release\omni-ingest.exe secrets reset

# the parser result for the last 10 mails (read-only: the queue and the
# mailbox do not change); or for saved .eml files
.\target\release\omni-ingest.exe mail-preview --last 10
.\target\release\omni-ingest.exe mail-preview --eml .\sample.eml

# put saved .eml files in the queue as if they arrived (the running daemon
# downloads them; a file done before is skipped; no mailbox is touched)
.\target\release\omni-ingest.exe mail-ingest --eml .\sample.eml

# sniff one URL through the headless browser
.\target\release\omni-ingest.exe browser-test "https://example.com/video/..."

# Windows service (admin terminal)
# runs as NT SERVICE\OmniIngestService; for a different account, add
# --account LocalSystem or --account "DOMAIN\svc_omni"
.\target\release\omni-ingest.exe service install
.\target\release\omni-ingest.exe service start|stop|status|uninstall
```

`omni-ingest.exe --help` lists all the commands (also `selfcheck`,
`benchmark`, `cookies`, `adblock`, `report`, `tray`).

The panels are on port 8080 by default: `/mcr` (operators), `/board` (a
read-only wall screen for the control room), `/admin`, `/user`, `/login`. The
desk and the journalist page are in Greek. The admin panel and its setup
wizard are in Greek, with an **English** switch.

The MCR desk has four tabs. It opens on **«Εισερχόμενα»**: each mail (and each
link added manually), newest first, each with a bar of the states of its
videos. An open mail shows:

- its text, with each link tagged with the file that it became, in the colour
  of the state of that file;
- its videos next to the text. When you point to a link, its video shows
  highlighted, and the opposite.
- for a link that the parser did not take, the reason, and a button that
  puts it in the queue.

The system keeps the text for `mail_text_retention_days` (30) and then
deletes it. `/mcr#queue`, `#review` and `#completed` open the other lists
(«Σε εξέλιξη», «Χρειάζονται έλεγχο», «Ολοκληρωμένα») directly. To add a link
manually, use **«+ Προσθήκη συνδέσμου»** (a side panel). The help menu has the
broadcast specification, the keyboard shortcuts (J/K, Enter, R, A, /, ?) and
the wall board. Each browser keeps its own sound settings, with a reminder
while a video waits for a person. The desk refreshes its lists every 5
seconds, and only while you can see it. If its live connection stops, it
opens it again after 5 seconds, then at intervals of a maximum of 30 seconds.
For the details, refer to the User Guide.

A new installation runs the service as the virtual account
`NT SERVICE\OmniIngestService` (no password). This account has Modify only on
`data\`, `temp\`, `logs\`, `archive\`, `bin\`, the file `config.json` and a
local watchfolder, not on the install folder itself. `--account LocalSystem`
opts out. An upgrade keeps the current account of the service, and it shows
how to change it: `Install.cmd --account "NT SERVICE\OmniIngestService"`.

**CAUTION:** If the watchfolder is a network share, install the service with
a domain account, or give the computer account of this PC Modify on the
share. LocalSystem and the virtual account both authenticate to SMB as the
computer account, and most file servers refuse it. The failure shows only at
delivery, after the system made a correct file.

## Office 365 mailbox (Microsoft Graph)

Exchange Online does not accept basic-auth IMAP now. Thus the daemon reads
the ingest mailbox through Microsoft Graph with an app registration. Graph is
the only mail source; the code has no IMAP support now.

1. **Entra ID → App registrations → New registration.** Select single tenant
   and no redirect URI. Write down the *Application (client) ID* and the
   *Directory (tenant) ID*.
2. **API permissions → Add → Microsoft Graph → Application permissions:**
   select `Mail.Read`. Grant admin consent. The daemon needs only this
   permission. It never writes to the mailbox, unless you also grant
   `Mail.ReadWrite` and set `graph.write_access` (refer to the end of this
   section).
3. **Certificates & secrets → New client secret.** Copy the value. You can
   see it only one time.
4. **Limit the app to the ingest mailbox.** If you do not, the application
   permissions get access to all mailboxes in the tenant. Make a
   mail-enabled security group that has only the ingest mailbox. Then, in
   Exchange Online PowerShell:

   ```powershell
   New-ApplicationAccessPolicy -AppId <client-id> `
       -PolicyScopeGroupId omni-ingest-scope@example.gr `
       -AccessRight RestrictAccess -Description "OmniDownloader: ingest mailbox only"
   Test-ApplicationAccessPolicy -Identity ingest@example.gr -AppId <client-id>
   ```

5. **Configure the daemon.** In `config.json`, set `graph.tenant_id`,
   `graph.client_id` and `graph.mailbox`. Put the secret in the encrypted
   store, then restart:

   ```powershell
   .\target\release\omni-ingest.exe secrets set graph.client_secret
   ```

   Alternatively, enter the secret in the Mail step of the setup wizard, or
   in the **Mailbox** card (Admin → Settings). These store it in the same
   way, and the daemon uses it from the next mail check.

   For a console run or a development run, you can set
   `OMNI_GRAPH_TENANT_ID`, `OMNI_GRAPH_CLIENT_ID`, `OMNI_GRAPH_MAILBOX` and
   `OMNI_GRAPH_CLIENT_SECRET` (refer to `.env.example`). A variable that is
   set has priority over `config.json` and the store, and the daemon never
   writes it to them.

   **CAUTION:** Do not use these variables for the service. Windows stores
   the environment of a service in plain text in the registry.

**How the daemon gets mail.**

- Each poll lists the Inbox messages that changed after the last poll, with
  an overlap of 15 minutes. The daemon processes the messages with a
  Message-ID that the database does not know.
- The read state is not important. A person who opens the ingest mailbox in
  Outlook hides nothing, and the daemon never processes a message two times.
- A mail moved into the Inbox later (for example from Junk) is processed, if
  it was received a maximum of 72 hours before the last poll.
- At the first poll, the daemon looks back 24 hours.
- A temporary mailbox error (throttling with Retry-After, a 5xx, 408 or 429
  answer, a time-out, a connection error) does not count as an attempt. The
  daemon tries that mail again after 1 minute, then after double the time, a
  maximum of 10 minutes, and never before the Retry-After of the server. After
  `retry.max_age_mins` (2 hours by default), each such failure counts as an
  attempt. When a mail is held for 15 minutes, the mail health line tells
  you.

With `Mail.Read` only, the mailbox does not change. A mail that fails three
attempts is recorded as failed. It shows on the desk («Εισερχόμενα», filter
«Θέλουν προσοχή»), in **Admin → Maintenance → Recent mail** and in the audit
log (`Gave up on email ...`). It does not show in the mailbox.

**Optional: mark and move the mail in the mailbox.** Grant `Mail.ReadWrite`
instead, and set `"write_access": true` under `graph`. Then:

- the daemon marks a processed mail as read and moves it to
  `Omni/Processed`;
- the daemon moves a mail that it could not process to `Omni/Failed` and
  keeps it **unread**.

The daemon makes the two folders when it uses them for the first time.

## LLM assist (optional)

The deterministic parser makes the decision for each job. The daemon asks
the LLM only when the parser is not sure (a journalist, a keyword, a group),
and it checks the answers before it uses them. With the LLM off, down or
slow, the jobs are the same. After a failed model call, the daemon does not
use the assist for 5 minutes.

To set it, go to **Admin → Settings → LLM assist**:

1. Select a provider preset: LM Studio, Ollama, GenieX, llama.cpp/vLLM,
   OpenAI, Azure OpenAI, Google Gemini, Anthropic, OpenRouter, Mistral, Groq,
   or a different OpenAI-compatible server.
2. Push **Load models**.
3. Push **Test**.
4. Push **Save and apply**. A restart is not necessary.

The daemon stores the keys encrypted (`llm.api_key`). It sends a stored key
only to the base URL that it was saved with.

- **Local** (this machine or the station network): the daemon sends the
  prompt as it is.
- **Online**: https is necessary. The daemon replaces the mail addresses and
  phone numbers in the mail with placeholders, and never sends the address
  of the sender. It sends the subject, a part of the body, the roster
  surnames and the group names.
- The built-in prompt finds the person that the material is for ("για τον
  Γιώργο", "ΓΙΑ ΕΥΗ", nicknames and grammatical cases, compared with full
  names and aliases). It writes the story keywords (place, person, event;
  never VIDEO, VIRAL or the name of the journalist).
- **Let the LLM write every keyword** asks the LLM for all sections, with one
  call for each mail.
- If a mail names a recipient who is not in the roster, the job notes and the
  audit log show `JOURNALIST_SUGGESTED: <name>`. The daemon never changes the
  roster automatically.
- For reasoning models (Gemma 4, Qwen 3.5), keep **Disable thinking** on.
  With thinking on, Gemma 4 E4B used 63 s for each mail on a Snapdragon X
  Elite, not 8–29 s, or it used all its token budget and gave no answer.

## Configuration and data that stay out of git

| Path | Reason |
|---|---|
| `config.json` | specific to the deployment; `config.example.json` gives the structure |
| `data/secrets.bin` | encrypted credential store, tied to the machine |
| `data/journalists.seed.json`, `data/taxonomy.json` | real staff names and work addresses |
| `data/omni.db*`, `data/backups/` | the live queue and archive |
| `data/signin-profile/` | the browser profile with the live site sign-ins |
| `bin/`, `temp/`, `logs/`, `archive/`, `watchfolder/` | runtime state and vendored binaries |

## Licence

There is no licence yet. All rights are reserved until a licence is added.
