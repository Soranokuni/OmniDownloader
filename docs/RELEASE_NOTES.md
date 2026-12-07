# OmniDownloader 1.0.0 — Release notes

**Version:** 1.0.0  
**Date:** 2026-12-07  
**Greek version:** [RELEASE_NOTES.el.md](RELEASE_NOTES.el.md)

If the two languages are different, the English text applies.

---

## 1. What the product does

OmniDownloader is a media ingest service for a television newsroom.
Journalists send links and video files by mail, or paste links into a web
page. The service finds the video, downloads it and converts it to the
broadcast format of the station. Then it checks the result and puts the file
into the Dalet playout watchfolder. MCR operators monitor all jobs on one
desk page. The service is one program (`omni-ingest.exe`) and runs as a
Windows service.

## 2. The on-air output format

Each delivered file has this format. You cannot change it in the settings.

| Item | Value |
|---|---|
| Video | MPEG-2 4:2:2, 50 Mbps constant bit rate (CBR), 1920×1080 |
| Frame rate and scan | 25 fps, interlaced, top field first (TFF) |
| GOP | 12 |
| Pixel format and colour | `yuv422p`, Rec.709 |
| Audio | 8 mono PCM tracks, 24-bit, 48 kHz |
| Loudness | EBU R128, −23 LUFS |
| Container | SMPTE RDD9 OP1a MXF, wrapped with `bmxtranswrap` |
| Delivery | Atomic: a hidden `.tmp` file, then a rename. The service never overwrites a file in the watchfolder. A second file with the same name becomes `…_2.mxf`. |

A compliance check examines each file before delivery. A file that does not
agree with the format never goes into the watchfolder. It goes to review.

## 3. Main features

**Mail ingest (Microsoft Graph).**

- The service reads one Microsoft 365 mailbox through Microsoft Graph. By
  default it has read-only access.
- A deterministic parser finds the journalist, the story numbers, the
  keywords and the links. An optional language model helps only with the
  journalist and the keyword.
- Video attachments, Outlook forwards, Safe Links and file-locker links are
  accepted. Signatures and quoted old links are ignored.

**Web links and the headless browser.**

- yt-dlp downloads from video platforms. Cookie jars of the station unlock
  sites that need a sign-in.
- For news articles, a headless Edge or Chrome finds the video of the story.
  It ignores widgets, promos and the videos that the site shows on many
  articles.
- One-file shares on Dropbox, Google Drive, OneDrive and SharePoint download
  by themselves. Other file lockers wait for MCR.
- The service never connects to an internal network address for a job.

**The repair ladder.** When the usual path finds no video on a page that
shows one, the service tries learned recipes for that site. A repaired video
waits for MCR approval before delivery. Each night, canary pages test the
sites, and the service repairs broken sites before a journalist needs them.

**The MCR desk (`/mcr`).** The «Εισερχόμενα» tab shows each mail with its
text and its videos. The «Χρειάζονται έλεγχο» tab is a work list, grouped by
the action that MCR must do. The desk also has approvals, a late strip,
sounds, keyboard use and a wall board (`/board`). All text is in Greek.

**The Admin page (`/admin`).** A first-setup wizard, the roster of
journalists, cookies, the toolchain, settings, maintenance, site health and
the repair statistics. The page is in Greek, with an English switch.

**The user page (`/user`).** A journalist sends one link or a maximum of 20
links, monitors the submissions and cancels a waiting job. The page also
has «Αποσύνδεση από όλες τις συσκευές».

**Windows service and Setup.exe.** Setup installs, upgrades, changes the
service account and uninstalls. An unattended install is available. The
service runs as `NT SERVICE\OmniIngestService` by default. Windows starts it
again after a failure. An upgrade that does not start puts back the previous
version.

**Alerts in the Windows Event Log.** A red health line, videos that wait for
a person, and a mailbox that does not answer go to the Application log
(source `OmniIngestService`).

**Archive.** The service keeps the downloaded source of each delivered job
for 14 days, with a `.json` sidecar.

**Maintenance.** Nightly tasks back up and check the database, update yt-dlp
and the blocklists, remove old data, and test the sites and the cookies.

## 4. Safety behaviours

These behaviours prevent a wrong file or a second copy on air.

- **Loudness.** A loudness measurement that fails or stops at its time limit
  fails the job (`TRANSCODE_FAILED`, with the usual second route, then
  review). Only a clip with silent sound is delivered without loudness
  correction.
- **Long sources.** The service refuses a source longer than 3 hours
  immediately after the probe (`SOURCE_TOO_LONG`, no retry).
- **MCR re-runs.** «Δοκιμή ξανά», «Χρήση αυτού του συνδέσμου» and «Νέα λήψη»
  are refused with «Αυτός ο σύνδεσμος είναι ήδη η εργασία #N.» when a
  different job has the same link. This applies when that job waits or
  runs, was delivered in the last 24 hours, or is in review with a file that
  can already be in Dalet.
- **Cut deliveries.** A delivery that stopped after the delivery record and
  before the confirmation, with no file in the watchfolder, goes to review
  (`DELIVERY_UNCONFIRMED`). The service never puts it back in the queue. MCR
  looks in Dalet for the file name. If the file is there, MCR clicks «Το
  έβαλα στο Dalet». If not, MCR clicks «Δοκιμή ξανά».
- **Staging files.** Each night at 04:15, the task `watchfolder_staging`
  removes the service's own unfinished `.<name>.mxf.tmp` files that are 10
  minutes old or more, from the top level of the watchfolder only.
- **Large mails.** One mail queues a maximum of 100 jobs automatically. The
  desk shows the links after the 100th as not downloaded, each with a button
  that queues it, and a note on the mail.
- **No second delivery after a crash.** The service records the file name
  before the final rename. After a restart, it does not deliver that video
  again.
- **A share that does not answer.** Finished videos wait on the server and go
  to the watchfolder when the share answers again.

## 5. System requirements

- Windows 10/11 or Windows Server 2019 or later, 64-bit (x64). An ARM64
  build is also available.
- Microsoft Edge or Google Chrome.
- Internet access for downloads and nightly updates.
- A minimum of 5 GB free disk space for new jobs. Plan for tens of GB.
- For mail: a Microsoft 365 mailbox and an Entra ID app registration with the
  Microsoft Graph application permission `Mail.Read` (or `Mail.ReadWrite`).
- Write access for the service account to the Dalet watchfolder share
  (`\\server\share`, not a mapped drive letter).

The release contains ffmpeg, ffprobe, bmxtranswrap, yt-dlp, Deno and the C++
runtime that they need. You do not install other software.

## 6. Install and upgrade

Refer to the [Administrator Guide](ADMIN_GUIDE.md):

- §2.1 Install with Setup, and §2.1b the first-setup wizard.
- §2.2 Upgrade. The settings, the database and the service account stay.
- §2.4 Unattended install, with its exit codes.

The daily work of MCR and the journalists is in the
[User Guide](USER_GUIDE.md).

## 7. Known limits

- **Inline video attachments.** A phone mail client can mark a video in the
  mail body as inline. The service possibly drops such a video, because it
  ignores inline attachments (for logos). This is not yet tested with real
  mail from iPhone or Outlook mobile. Ask journalists to attach videos as
  usual attachments.
- **Twin check of MCR re-runs.** For delivered jobs, the check looks back 24
  hours only. A link that was delivered more than 24 hours ago can be
  delivered again by «Δοκιμή ξανά» or «Νέα λήψη». The new file becomes
  `…_2.mxf` if the old file is still in the watchfolder.
- **Two services on one slow share.** If two service installations deliver
  to the same very slow share, the staging sweep has a race of some
  microseconds. No file is lost, but a delivery can be copied again.
- **Colour of web sources.** The service converts a web source with no colour
  tags as BT.601. It does not tone-map HDR or BT.2020 sources. A decision of
  the owner is pending.
- **Final check on the MCR machine.** Before unattended use, do a final check
  on the real MCR machine: the service account, the rights on the
  watchfolder share, and the restart actions of the service.
