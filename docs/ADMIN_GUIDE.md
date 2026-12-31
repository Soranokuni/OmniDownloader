# OmniDownloader — Administrator Guide

This guide tells you how to install, configure, maintain and repair the service.
For the MCR desk and the journalist page, see the [User Guide](USER_GUIDE.md).

This guide uses the ASD-STE100 writing rules. The glossary at the end gives the
fixed terms and their Greek equivalents. The Greek guide has the same sections
in the same order.

**CAUTION** marks a risk of data loss, of a second copy on air, or of a wrong
file on air. **NOTE** gives information. A note comes before the step it
applies to.

---

## 1. Requirements

- Windows 10/11 or Windows Server 2019 or later, 64-bit.
- Microsoft Edge or Google Chrome. The service uses it headless to read news
  pages.
- Internet access. The service downloads videos and updates yt-dlp, Deno and
  the adblock lists each night.
- Disk space. New jobs do not start when free space is below 5 GB. Plan for
  tens of GB: working files, a 14-day archive of sources, and held videos.
- For mail: a Microsoft 365 mailbox and an Entra ID app registration. The app
  needs the Microsoft Graph **application** permission `Mail.Read` (or
  `Mail.ReadWrite`, see §5.2).

You do not install other software. Each release contains its tools and the C++
runtime that the tools need.

---

## 2. Installing

A release is for one architecture: `<arch>` is `x64` or `arm64`. A release has
two parts:

- **`OmniIngest-Setup-<version>-<date>-<arch>.exe`**. This one file installs,
  upgrades, changes the service account and uninstalls. The file
  `OmniIngest-Setup-<version>-<date>-<arch>.exe.sha256` is next to it. This is
  the usual procedure (§2.1).
- **`OmniIngest-<version>-<date>-<arch>.zip`** (and the same folder, unpacked).
  It contains `omni-ingest.exe`, `bin\` (ffmpeg, ffprobe, bmxtranswrap, yt-dlp,
  Deno, the C++ runtime DLLs), `Install.cmd`, `Uninstall.cmd`, `README.txt`,
  `docs\` (these guides) and `SHA256SUMS.txt`. Use it for the command-line
  procedure (§2.5).

A 64-bit Intel or AMD server needs the **x64** files. The `arm64` files are for
Windows on ARM. The Setup file contains the release folder.

**How to build the release package.** In a checkout, run this command. The
output goes to `dist\`.

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\package.ps1 -Arch x64 -ToolsDir D:\Tools\x64\bin -RuntimeDir D:\Tools\x64\vcrt
```

- `-Arch x64` (the default) or `-Arch arm64` sets the Rust target of
  `omni-ingest.exe` and of the Setup program. The value is part of each output
  name.
- `-ToolsDir` (default `bin`) is the folder for `ffmpeg.exe`, `ffprobe.exe`,
  `bmxtranswrap.exe`, their DLLs, yt-dlp and `deno.exe`.
- `-RuntimeDir` (default `%SystemRoot%\System32`) is the folder for the C++
  runtime DLLs `msvcp140.dll`, `vcruntime140.dll` and `vcruntime140_1.dll`.
- The script reads the PE header of each `.exe` and `.dll` before it makes the
  zip or the Setup file. An x64 package must contain only x64 programs. An
  arm64 package can also contain x64 programs: they run under emulation, and
  bmxtranswrap is available only as x64. If a file is wrong, the script stops
  and gives its name.
- Thus an x64 package needs the x64 tools and the x64 runtime DLLs. On an ARM64
  PC, the service's own `bin\` (native ARM64 ffmpeg) is not x64. The runtime
  DLLs in System32 are not x64 either.
- No `omni-ingest` command downloads the pinned tool set into a folder. Copy
  the tools from the `bin\` folder of an x64 installation.
- The script starts the programs that it builds (`--version`, and Setup's
  `--pack`, `--verify` and `/?`). Thus you can build an x64 package on an ARM64
  PC, where x64 programs run under emulation. You must build an arm64 package
  on an ARM64 computer.
- `omni-ingest.exe --version` and the first line of `OmniIngest-Setup.exe /?`
  show the version and the commit of the build, for example
  `omni-ingest 1.0.0 (abc1234)`. A build outside a git checkout shows
  `(unknown)`.

### 2.1 Install with Setup

**Step 1: Check the file.**

1. Copy the Setup file and its `.sha256` file to the server. Use the file that
   ends in `-x64` for a 64-bit Intel or AMD server. Use `-arm64` only for
   Windows on ARM.
2. Open PowerShell in the folder of the two files.
3. Run these two lines:

```powershell
$f = 'OmniIngest-Setup-1.0.0-20261118-x64.exe'
(Get-FileHash $f -Algorithm SHA256).Hash -eq (Get-Content "$f.sha256").Split(' ')[0]
```

The result `True` means that the file is the file that was built. If the
result is `False`, do not run the file. Copy it again.

**Step 2: Start Setup.**

NOTE: The file has no code signature. Thus Windows shows two warnings.

1. Double-click the file.
2. If SmartScreen shows **Windows protected your PC**, click **More info**.
   This can occur at the first run of a downloaded copy.
3. Make sure that the file name is the name that you checked. Then click
   **Run anyway**.
4. Windows asks for administrator rights and shows an unknown publisher.
   Click **Yes**. If you click No, Setup tells you that it needs administrator
   rights. It changes nothing.

The pages are in Greek when the Windows display language is Greek. Otherwise
they are in English. `/lang el` or `/lang en` sets the language. This guide
quotes the English pages. Setup's own lines (progress details, reasons for a
refusal) are in English on the Greek pages too.

**Step 3: The pages, in sequence.**

| Page | What it shows | What you do |
|---|---|---|
| **Install OmniIngest \<version\>** | The folder. This is `C:\OmniIngest` unless `/dir` gives a different folder. | Click **Install**. For a different folder, first click **Change folder…**. A drive root such as `D:\` becomes `D:\OmniIngest`. A folder directly on a drive, or under Program Files, passes the checks in §2.1c. |
| **Select the account for the OmniIngest service** | **The built-in service account (recommended)** and **A Windows account…** | Read *The account* below. Then click **Next >**. |
| The Windows credential prompt **OmniIngest service account** | This page shows only after **A Windows account…**. | Type the account as `DOMAIN\user` (or `.\user` for an account of this computer) and its password. |
| **Ready to install OmniIngest \<version\>** | The folder, the account, the service, the firewall rule. Under **Read these notes before you continue:** it shows each warning (§2.1c). | Click **Install**. **< Back** goes back to the account page. **Cancel** changes nothing. |
| **Setup installs OmniIngest \<version\>…** | The current step. **Show details** shows the installer's own lines. | Wait. The first start of the service can take some minutes. |
| **OmniIngest is installed.** | The address of the admin page. | Click **Close**. |

If you click **Cancel** on a page before **Install** on the summary page,
Setup changes nothing.

**The account.** The service needs an account that can write to the
watchfolder. There are three possible conditions:

| The watchfolder is | Select |
|---|---|
| A folder on this computer | **The built-in service account (recommended)**. This is the virtual account `NT SERVICE\OmniIngestService`. It has no password. |
| A share on a Windows file server in the same domain, and the share accepts the account of this computer (`DOMAIN\THIS-PC$` has Modify on the share and on the folder) | **The built-in service account**. It connects to a share as the account of this computer. |
| A NAS, or a share that asks for a user name | **A Windows account…**. Use a user that has Modify on the share. Setup gives the user the right "Log on as a service". Setup checks the password with Windows before it changes the service. If Windows refuses the account, the account page shows again with the reason. |

On a new installation, Setup does not ask for the watchfolder. The watchfolder
is the folder `watchfolder` in the installation folder. It stays there until
you set the real watchfolder in the setup wizard (§2.1b). If you know that the
watchfolder is on a NAS, select the Windows account now. If not, change the
account later (§2.2a).

The configuration can already name a network share as the watchfolder. This
occurs when a folder kept its data from an earlier installation, or with an
answer file. If you then select the built-in account, the summary page starts
with **The watchfolder is on a network share**. Its default button is
**< Back**. This button opens the account page with **A Windows account…**
selected. If you click **Install** on that summary, the service runs as the
built-in account.

**What Setup does to the computer.**

- It makes the installation folder. It copies the program and its tools into
  the folder (`omni-ingest.exe`, `bin\`). It also copies Setup itself, as
  `OmniIngest-Setup.exe`. Apps & Features uses this copy later. The guides
  stay in the zip.
- It restricts the folder. It stops inheritance. SYSTEM and Administrators get
  full control. Users can read.
- The service account gets Modify only on `data\`, `temp\`, `logs\`,
  `archive\`, `bin\`, the file `config.json` and a local watchfolder.
- A watchfolder in the installation folder also keeps Modify for Authenticated
  Users. The ingest account of Dalet uses this right. The owner can make it
  stricter.
- The folder itself and the executable get no write right. Thus no local user
  can replace the program.
- After this, only SYSTEM, Administrators and the service account can read
  `data\` and `temp\`. Thus CLI commands on the installation need an elevated
  prompt.
- It registers and starts the Windows service **OmniIngestService**. The
  service starts with Windows (delayed start) and restarts after a failure.
  Setup waits up to 4 minutes for the service to answer.
- It sets the time that Windows waits for the service at a Windows restart or
  shutdown to 60 seconds (§11).
- It adds the Windows Firewall rule **OmniIngest web panel**. The rule opens
  the panel port (8080) on domain and private networks. Setup does not add the
  rule with `/no-firewall`, or when the panel listens only on `127.0.0.1`.
- It adds **OmniIngest** to Apps & Features (Settings → Apps), with Modify and
  Uninstall.
- It writes each action to `setup.log` in the installation folder (§4).

**The end of the installation.**

1. Click **Close** on the last page. The browser of this computer opens
   `http://127.0.0.1:8080/admin`.
2. Sign in as **`Admin` / `Admin`**. This is the first-run account.
3. Do the setup wizard (§2.1b). The wizard replaces the first-run account with
   your own administrator. It also helps you set the watchfolder and the
   mailbox.
4. Configure the network for the MCR desks (§5.1).
5. If necessary, configure the LLM (§5.4).

The first-run account is made one time, only on a new installation. It works
only from this computer. From a different PC the password is refused. The
refusal looks like a wrong password, and the audit log records the attempt.

- If the folder already contains a database (from an uninstall that kept the
  data), there is no first-run account. The last page tells you this. Sign in
  with the administrator of that installation.
- If you start Setup from an elevated prompt, Setup does not open the browser.
  Open the address that the last page shows.
- To sign in from this computer, the panel must listen on all addresses
  (`web_host` `0.0.0.0`, the default) or on `127.0.0.1`. If `web_host` names one
  LAN address, set the password from an elevated prompt:
  `omni-ingest admin reset-password admin`.

### 2.1a The watchfolder and its share

Use the `\\server\share` path of the share. Do not use a mapped drive letter.
A mapping belongs to your Windows session, and the service cannot see it.

The installer, the setup wizard and the health page refuse a mapped letter.
Where they can find the mapping, they show the correct path. An elevated
installer cannot see the drives of your desktop. Thus it reads the mapping
that your Windows account remembers. The service cannot do this. It tells you
only that the letter is not usable, and asks for the `\\server\share` path.

Share permissions:

- The service account needs **Modify** on the share. By default this is the
  computer account of the server, `DOMAIN\SERVER$`. This works only on a
  server in a domain.
- For a NAS, or for a share with an IP address, run the service as a Windows
  account that the share accepts. Select **A Windows account…** in Setup
  (§2.1), or change the account later (§2.2a).
- MCR and Dalet need **Modify** to move files out of the share.
- No other person needs access.

**Day folders.** The **Watchfolder** card has the switch **A subfolder per
journalist and day** («Υποφάκελος ανά δημοσιογράφο και ημέρα»,
`watchfolder_per_journalist_day` in `config.json`). It is off by default.

- When the switch is on, each file goes into a subfolder
  `<watchfolder>\<JOURNALIST>_<YYYY-MM-DD>\`, for example
  `\\nas01\ingest\PAPADAKI_2026-12-09\`. The journalist part is the same as
  in the file name. A surname with `-` gets `_` there: `NEA-KRITI` gives
  `NEA_KRITI_2026-12-09`.
- Each mail gets its own mail folder in the day folder:
  `<day folder>\<NN>_<SUBJECT>\`, for example
  `PAPADAKI_2026-12-18\01_EPITHESI_STI_RIAZAN\`. NN is the number of the
  mail among the mails of that journalist on that day: `01`, `02`, … Each day
  starts again at `01`. SUBJECT is the subject of the mail without `RE:`,
  `FW:`, `ΠΡΘ:` or `ΣΧΕΤ:`, in Latin letters, with 32 characters or less
  (`EMAIL` if nothing stays). Two mails with the same subject get `01_X` and
  `02_X`. A mail with one video also gets a mail folder.
- The service gives the number when it queues the first job of the mail.
  All jobs of the mail use the same folder: the other videos of the article,
  the links that MCR queues from the mail, a new reading of the mail and each
  retry.
- The date of a mail folder is the date the mail arrived (local time of the
  server). Thus a video that you get after midnight goes into the folder of
  its mail. A video with no mail (MCR, `/user`, the browser extension) uses the
  date of the delivery and goes directly into the day folder.
- A job with no journalist goes into `MCR_<YYYY-MM-DD>`.
- The service makes the folder when it needs it. The hidden `.tmp` file and
  the rename stay in that folder. A second file with the same name gets `_2`
  in the same folder. The service never puts the file into the top level
  instead.
- If the service cannot make the folder, the job waits as for a watchfolder
  that does not answer (§11.1).
- The change applies to the next delivery. You do not restart the service.

CAUTION: Keep the switch off when the path is the Dalet watchfolder. Use day
folders only for a plain folder that persons open manually.

- With the switch on, **Test** also makes and removes a test subfolder. If
  the service account cannot make folders, the test tells you.
- The nightly task `watchfolder_staging` (§7) also looks into the day folders
  of the last 14 days and into the mail folders in them. It does not look
  deeper. It never deletes a folder. An empty mail folder stays.
- A person can delete a day folder or a mail folder while the service does
  not yet know if a delivery into it arrived (for example after a restart).
  The service then reads the file as missing. The job goes to review with
  `DELIVERY_UNCONFIRMED` (§11.1).

**The `Ingested` subfolder.** On the MCR desk, **Έγινε ingest** moves the file
of a delivered video into a subfolder `Ingested` in its own folder:
`<mail folder>\Ingested\`, `<day folder>\Ingested\`, or
`<watchfolder>\Ingested\` for a file at the top level.

- The service makes the folder when it needs it. Nothing watches it.
- The move never replaces a file. A name that is taken gets `_2`, `_3`.
- A name in `Ingested` is also taken for a new delivery into the folder above
  it. Thus a new file never has the name of a file that MCR has moved.
- **Αναίρεση** moves the file back if its old name is free.
- The nightly task `watchfolder_staging` (§7) never looks into `Ingested`.
- The service never deletes a file in `Ingested`. Remove old files manually.

CAUTION: Do not set the watchfolder to a folder that Dalet scans together with
its subfolders. Dalet then sees each file again in `Ingested`.

### 2.1b The first-setup wizard

You configure a new installation in the browser.

1. On the server itself, open `http://127.0.0.1:8080/admin`.
2. Sign in with the first-run account `admin` / `Admin`. It works only from
   the server.

The Admin page then shows the wizard on the full page. The wizard also shows,
for each administrator, while `setup_completed` is `false` in `config.json`.
A configuration that this version makes starts with `false`. A configuration
from an older version does not have this key, and counts as complete. Thus an
upgrade never shows the wizard.

The wizard has three modes. You select the mode on the first screen. The modes
differ only in the number of screens:

| Mode | Screens |
|---|---|
| Beginner | The minimum settings with safe defaults: administrator account, watchfolder, mail, journalists, tools, check, test download. |
| Intermediate | Beginner, plus network access, archive and the language-model note: service account, MCR open networks, archive on/off and days, web port. |
| IT / sysadmin | Intermediate, plus TLS, reverse proxy, metrics and the answer file. |

**Back** and **Next** move between the screens. **Next** stays disabled until
the screen is valid. Each field shows its default and a one-line explanation.
The wizard is in Greek. The **English** button at the top changes it to
English (§6). This guide quotes the English screens.

1. **Welcome.** Select the mode.
2. **Administrator account.** This screen shows only while the first-run
   account works.
   - Type a full name.
   - Type a login: minimum 3 characters, no spaces, not `admin`.
   - Type a password two times: minimum 12 characters. The ticks become green
     when the password obeys the rules.
   - Click **Next**. The service makes the new administrator. It disables the
     first-run account `admin` and ends its sessions. This browser signs in as
     the new administrator.
   - If a step fails, the first-run account does not change. You can try
     again.
   - **Change the password instead** gives the older procedure: you keep
     `admin` and change only its password.
3. **Watchfolder.**
   - Type the `\\server\share` path of the share. The placeholder is
     `\\192.168.4.42\FileIngest`. Do not use a mapped drive letter (§2.1a).
     The field starts with the folder of the current setting.
   - Click **Test**. The test runs in the service, as the service account. It
     makes the folder if it is missing. It writes a probe file, renames it and
     deletes it. It must finish in 15 seconds.
   - If the service cannot write there, the screen gives the account that needs
     **Modify** on the share and on the folder. It tells you the cause: the
     service does not run as an account that the share accepts. It tells you
     how to run the service as a named account. On an installation with Setup,
     use Apps & Features → OmniIngest → Modify (§2.2a).
   - **Next** saves the path. **Next** is enabled only after a test that
     passes.
   - **Skip for now** changes nothing. The first click tells you the result,
     and the button changes to **Skip anyway**. Files then go to the current
     watchfolder until you set the share. On a new installation, this is the
     local default folder next to the program. Playout never reads this
     folder. A warning tells you this.
4. **Mail (Microsoft 365).**
   - The screen gives numbered instructions for the Entra app registration. A
     **Copy** button is next to each value that you type in Entra: the name
     `OmniIngest`, the permission `Mail.Read` (Microsoft Graph, *application*,
     then "Grant admin consent"), and the `New-ApplicationAccessPolicy` command.
     This command limits the app to the ingest mailbox.
   - Type the tenant ID, client ID, mailbox, client secret and the expiry date
     of the secret (§5.2).
   - Click **Test connection**. The test reads the mailbox. **Next** is enabled
     only after a test that passes with the values on the screen. If you
     change the tenant or the client, type the secret again.
   - The secret goes into the encrypted store. The screen never shows it
     again.
   - The expiry date is the "Expires" column that Entra shows under
     Certificates & secrets. `Mail.Read` cannot read this date, so the wizard
     asks for it. The `mail` health line becomes amber 30 days before the date
     and red 7 days before it.
   - **Skip for now** shows a warning: the service ingests no mail until you
     set a mailbox. MCR must then add the links on the desk.
5. **Journalists.**
   - Paste the list from Excel: surname, full name, email. Put more addresses
     in more columns, or in one cell with `;` between them.
   - Or select a CSV file: comma or semicolon, "CSV UTF-8" or the plain "CSV"
     of Excel.
   - Click **Preview**. It shows the persons to add, and the persons already
     on the list (the import does not change them). It shows each line that it
     cannot import, with its number and the reason: no surname, not an email
     address, an address of a different person, a repeated line, `MCR`.
   - Click **Import**. The service keeps a copy of the list in
     `data/backups/taxonomy`. Then it adds the new persons.
   - Or click **Learn them as mail arrives**. Mail from an unknown address then
     goes to MCR. On the desk tab «Εισερχόμενα», MCR selects the journalist one
     time. The service then remembers the sender («Να το θυμάμαι για αυτή τη
     διεύθυνση»).
6. **Tools.** The screen shows yt-dlp, ffmpeg, ffprobe, bmxtranswrap (and
   Deno), their state and the pinned build. Click **Install** or **Repair** for
   each tool that needs it (§3). **Next** is enabled when all tools have the
   pinned build. **Skip for now** shows a warning: each video fails at the
   stage that needs a missing tool, and goes to review.
7. **Network, archive and language model** (Intermediate and IT).
   - Set the web port.
   - Set the MCR open networks: one CIDR on each line. If the field is empty,
     all persons must sign in.
   - Set the archive of delivered sources: on/off and the number of days.
   - You set the language model on the **LLM assist** card (§5.4). **Leave the
     wizard and open the LLM card** opens it.
   - A short note tells you that a NAS or an IP share needs the service to run
     as a named account (§2.2a).
8. **TLS, reverse proxy and metrics** (IT only).
   - Set the path of the `.pfx` certificate and its passphrase.
   - Set if the service trusts the proxy header, and from which networks.
   - Set more allowed host names.
   - Set `/metrics` on/off and its networks.
   - **Download answer file** gives the answer file.
   - The wizard marks a trusted-proxy range wider than /24 (IPv4) or /64
     (IPv6). Each computer in such a range can speak for each client address.
   - The wizard opens the certificate with its passphrase before it saves it.
     It refuses a file that is not a PKCS#12 bundle, and a wrong passphrase.
     Such a certificate stops the web listener at the next start.
9. **Check.** The screen shows the current health lines of the service: green,
   amber or red, each with its hint. It shows a notice if a restart is
   necessary. It shows the repair mode (`repair.mode`). A new installation
   runs repair in `shadow`: it records what it can do and changes nothing.
10. **Test download.**
    - A known-good link goes through all stages, as each video does. The screen
      shows the stages and the last lines of the job.
    - At the end, the screen shows the file name in the watchfolder:
      `01_MCR_OMNIINGEST_TEST.mxf`, or `_2`, `_3`… if that name exists.
    - Dalet imports the file as it imports all files. If you do not want to
      keep it, remove it in Dalet.
    - The link is `setup_test_url` in `config.json`. By default it is the first
      YouTube video ("Me at the zoo", 19 seconds,
      `https://www.youtube.com/watch?v=jNQXAC9IVRw`). If this computer cannot
      connect to YouTube, change the link on this screen.
    - If the test fails, the screen gives the error. Correct the error (**Back**
      opens the earlier steps). Then click **Start the test download** again.
    - **Finish** is enabled only after the file is delivered. **Finish**
      records `setup_completed` and the mode, and opens the usual panel.
    - **Skip for now** completes the setup without the test. The first click
      tells you that then nothing proves that a video gets to playout. The
      button changes to **Skip and finish**.
    - The audit log records which of the two you used.

The setup is complete only through the last screen. If you leave the wizard
before this (**Open the admin panel**, also immediately after you make the
administrator), the setup stays incomplete. The **Overview** then shows it,
with **Continue the setup wizard**. A new installation always starts with the
setup incomplete, also with a `config.json` copied from a different computer.

The table shows which settings apply immediately and which settings need a
restart of the service:

| Applies immediately | Needs a restart |
|---|---|
| `setup_completed` and mode, MCR open networks, trust proxy header, trusted proxies, metrics networks, mailbox settings (from the next mail check), archive on/off and days, watchfolder (between videos, see below) | web port, TLS, allowed hosts, metrics on/off |

The wizard tells you when a restart is necessary: after each save, and again on
the last screen. The **Setup** card then shows **Restart the service**:

1. Click **Restart the service**. The page tells you what occurs, and the
   button changes to **Restart now**.
2. Click **Restart now**. The service does the graceful stop: videos that it
   copies into the watchfolder finish first. Then the service starts again.
3. The page loads again when the service answers. This usually takes less than
   one minute.

The button shows only when the program runs as the Windows service. Setup lets
the service account stop and start its own service, and nothing more. For
NetworkService and LocalService, the right goes to the SID of the service,
`NT SERVICE\OmniIngestService`, not to all services of that account. A second
click during a restart does nothing. A service that an older version
registered gets this right at the next upgrade.

**A new watchfolder.** The service never changes the watchfolder under a video.

- When you save, the queue stops. It takes no new videos. It waits for the
  current videos to finish (maximum 10 minutes). Then the service uses the new
  folder.
- If videos still run after this time, the save tells you that the change is
  pending. The Setup card shows "New watchfolder pending". Files continue to go
  to the current folder, and the queue runs as usual. Every 30 seconds a check
  applies the change when no video runs.
- If you save a different folder before the change applies, the service uses
  only the latest folder. It never uses the earlier one.
- Finished videos that waited for the old folder (because it did not answer)
  go to review as `DELIVERY_UNCONFIRMED`.

CAUTION: The service never delivers these videos to the new folder by itself,
because an earlier copy can be in the old folder. Check the old folder and
Dalet before you click «Δοκιμή ξανά».

After the change, the service watches and writes only the new folder. The
service refuses a watchfolder in the archive folder, or a watchfolder that
contains the archive folder.

**Leave early.** On each screen after the account step, **Open the admin
panel** closes the wizard for this browser session. The setup stays
incomplete. The Setup card then shows "Setup not finished", and the wizard
shows again at the next sign-in.

**Run the wizard again.** The Admin page has a **Setup** card with **Run setup
wizard again**. The wizard skips the account step when the first-run account
does not exist. An administrator can also use the settings of the wizard
through `GET /api/admin/settings` and the `POST /api/admin/settings/...`
routes that the screens use.

**The answer file.** `GET /api/admin/settings/answer-file` (the **Download
answer file** button) gives the selected settings as `omni-answers.json`:

- It contains the watchfolder, mode, ports, networks, archive, TLS path, proxy
  and metrics settings, the mailbox address and the LLM provider.
- It never contains a secret: not the mailbox client secret, not the LLM key,
  not the certificate passphrase. Type these again on the new computer.
- It is the record of an installation. Setup reads it for a new installation
  with `/answer` (§2.4).
- On an installed computer, `omni-ingest setup --answer <file>` applies it to
  the current `config.json` (§9).

The wizard is the only interactive setup. There is no separate setup page.

### 2.1c What Setup refuses

Setup checks the folder, the configuration and the account before it changes
anything. A refusal ends on the page **Setup cannot continue**, with the reason
and **Setup did not change anything.** The exit code is 5. With `/quiet`, Setup prints the
reason.

A refusal about the account (the last five rows) opens the account page again,
with **Setup cannot use this account:** and the reason. A named account keeps
the right "Log on as a service" that Setup gave it. Setup changes nothing more.

The messages below are short forms. `<…>` is the folder or account that Setup
names.

| Setup says | Meaning | What to do |
|---|---|---|
| `<folder> exists and belongs to <owner>, not to Administrators.` | A different account made the folder. That account can change the permissions at any time. | Select a different folder, or remove this folder. If the folder is yours, run the line `icacls "<folder>" /setowner Administrators /T` from the message. Then run Setup again. |
| `<folder> already exists and <who> can write to it, so files could be planted in it before Setup secures it.` | A folder exists without an installation, and other users can write to it. | Remove the folder and let Setup make it, or select a different folder. |
| `<folder>\omni-ingest.exe belongs to <owner>, not to Administrators, so Setup cannot tell whether this installation is the one you made.` | No administrator put this program in the folder. | If the program is yours, run the line `icacls … /setowner Administrators /T` from the message. Then run Setup again. |
| `<folder> is reached through a link (<link>). Give the real folder with /dir.` | The folder, or a folder above it, is a junction or a symbolic link. | Select the real folder (**Change folder…** or `/dir`). |
| `<parent> can be renamed or re-permissioned by <who>, so the service's folder could be swapped.` | A different user can rename a folder above the installation (for example a folder in a user profile). That user can then replace the full installation. | Install directly on a drive (`D:\OmniIngest`) or under Program Files, or remove that permission. Setup upgrades an installation that already exists there, and only shows a warning. |
| `<path> is a link inside the installation.` | A junction or a link is in the folder (for example `data` that points to a different folder). | Remove it, or give the real folder in `config.json`. Then run Setup again. |
| `Cannot install: Z: is a mapped network drive (\\nas01\ingest). The service cannot see drive mappings; use \\nas01\ingest\… instead.` | The watchfolder in the configuration is a drive letter. A mapping belongs to the session of one user (§2.1a). | Put the `\\server\share` path into `config.json` or into the answer file. |
| `A network watchfolder needs --account (a domain account), or the computer account granted on the share.` | `/quiet` with a share as watchfolder and no `/account`. | Give `/account` (§2.4). Or give the account of this computer access to the share, and give `/account default`. |
| `<account> needs a password, which an unattended install is never given.` | `/quiet` with an account that has a password. | Run Setup with its pages, or use `/account default`. |
| `Windows does not know the account <account>; check the spelling (DOMAIN\user or .\user).` | The account name is wrong, or its domain is not known to this computer. | Correct it on the account page. |
| `Windows did not accept the password given for <account>; …` | The password is wrong. | Type it again. |
| `<account> may not log on as a service on this computer (a Group Policy denies it); …` | A domain policy refuses "Log on as a service" for the account. | Ask the domain administrator to allow it for that account. |
| `Windows could not reach a domain controller to check <account>. …` | The computer cannot connect to a domain controller now. | Check the network and try again. |
| `The password of <account> has expired…` / `The account <account> is disabled…` / `… is locked out…` | The account cannot sign in. | Correct the account in Active Directory (or Computer Management). Then try again. |

**Folders through a mounted volume or a link.** Setup gives the service account
rights on some paths outside the installation folder: a local watchfolder, or
an archive in a different folder. If such a path goes through a link or a
mounted volume, Setup does not refuse it. Setup does not change its
permissions. It tells you this under **Read these notes before you continue:** on the summary (with
`/quiet`, in `setup.log`). It gives the line to run if the path is correct:

```text
! E:\Media\ingest is reached through a link or a mounted volume (E:\Media): Setup did not change its permissions. If that is intended, grant them yourself: icacls "E:\Media\ingest" /grant "NT SERVICE\OmniIngestService:(OI)(CI)M"
```

### 2.2 Upgrade

1. Check the `.sha256` of the new Setup file (§2.1).
2. Run the new Setup file on the server. The first page is **OmniIngest is
   installed on this computer**. It shows the folder, the version and the
   service account.
3. Click **Upgrade to \<version\>** (*Setup keeps the settings, the database
   and the service account.*).
4. The page **Ready to upgrade OmniIngest to \<version\>** shows what Setup
   keeps. It ends with *If the new version does not start, Setup puts the
   previous version back.* Click **Upgrade**.

Setup then does these steps:

- It stops the service.
- It closes the tray icons of this installation, for all users (§2.6). The
  tray of your own session starts again when Setup ends. The trays of other
  users start again at their next sign-in.
- It replaces the program and the broadcast tools. It replaces yt-dlp and Deno
  only when they are missing, because they update themselves.
- It applies the service registration again: description, delayed start,
  restart actions and the 60-second shutdown wait. Thus an older registration
  also gets these settings. If this step fails, the upgrade does not fail.
- It starts the service. It waits up to 4 minutes for an answer on
  `/api/health`.

Setup keeps `config.json`, the database, the saved passwords and keys, the
service account, and the previous program as `omni-ingest.exe.prev`.

Database migrations run at the first start. Before they run, the service
writes a backup of the database to `data\backups\` (`omni.db.v<N>.<time>`, where
`<N>` is the old schema version). The backup includes the newest records, also
after an unclean stop. If the database is larger than 2 GB, or the disk does
not have sufficient space, the service makes no backup. The log then shows a
warning, and the migrations continue. The newest nightly backup (§7) is then
your copy.

A new version of the program can bring a new version of SQLite, the database
engine. The service then makes the same backup at the first start, also when
there are no migrations. `<N>` is then the current schema version.

The result:

| Last page | Exit code | Meaning |
|---|---|---|
| **OmniIngest was upgraded to \<version\>.** | 0 | Done. |
| **Setup put the previous state back** | 7 | The new version did not start. The previous version is back and runs. Example: *The upgrade failed (The service did not answer on 127.0.0.1:8080 within 240 s) and the previous version was put back; it is running.* Send `setup.log` and `logs\` to support. |
| **Setup could not put back all of the previous state** | 1 | The message tells you what is back, what is not back, and if the service runs. Do the actions that it gives. `setup.log` has each step. |
| **Setup could not complete the work** | 1 (4: a damaged Setup file) | The message, and *The details are in C:\OmniIngest\setup.log.* |

After the upgrade to this version, all persons sign in one more time. The
service now keeps session tokens as hashes.

**Upgrade to 1.1.3 and later.**

- Setup keeps the settings, the users, the rules and the full job history.
- After the upgrade, the service does not read old mail again. It reads only
  mail from today 00:00 (§5.2).
- The «Εισερχόμενα» tab of the desk can show many old mails after the
  upgrade. MCR pushes «Καθαρισμός λίστας», or the nightly task
  `mail_archive` (§7) clears the list at 00:30.

### 2.2a Change the service account

1. Open Apps & Features → **OmniIngest** → **Modify**. Setup opens on the
   account page. (It runs `C:\OmniIngest\OmniIngest-Setup.exe /change-account`.)
   A Setup file that you start manually gives the same function as **Change the
   account the service runs as** on its first page.
2. The account page shows *The service runs as \<account\> now.* Select the
   account as in §2.1. Click **Next >**.
3. The page **Ready to change the service account** shows *Setup will
   restart the service with the new account. If the service does not start,
   Setup puts the previous state back.* Click **Change**.
4. The last page shows **The service now runs as \<account\>.** Setup keeps the
   files and settings. The new account gets the folder rights of §2.1.

If the service does not start with the new account, the last page is **Setup
put the previous state back** (*The account change failed (…) and was undone;
it is running.*, exit code 7).

For an unattended change to an account without a password, use:
`OmniIngest-Setup.exe /change-account /account default /quiet`.

The service account has the right to control its own service (for the
restart from the panel). After an account change, Setup removes this right
from the old account. An older Setup did not remove it.

### 2.3 Uninstall

1. Open Apps & Features → **OmniIngest** → **Uninstall**. Or run
   `OmniIngest-Setup.exe /uninstall` from the installation folder.
2. The page **Remove OmniIngest from this computer?** shows the result:
   - *Removes:* the Windows service, its firewall rule, the Apps & Features
     entry and the program files (`omni-ingest.exe` and its `.prev`, the tools
     and DLLs in `bin\`, `OmniIngest-Setup.exe`).
   - *Keeps:* `config.json`, the database, the secrets, logs, temp and
     archive.
   - *Never removes:* the watchfolder or a video in it.
3. Click **Remove**. The last page is **The removal is complete** (*OmniIngest was
   removed.*).

When Setup runs from the installation folder (Apps & Features starts it from
there), Windows removes its file at the next restart of Windows. The file
cannot be removed while it runs.

**Remove the data too.**

CAUTION: This removes the database, the secrets and the videos that wait for
MCR approval. You cannot restore them.

1. Select *Also remove the database, the saved passwords and keys, the
   settings, the backups, the logs, the temporary files and the archive of
   delivered videos from the installation folder*.
2. Click **Remove**. The page shows again, with the list of data to remove. Its
   default button is **Cancel**.
3. Click **Remove** on that page to continue.

This also removes these items, only in the installation folder:

- `config.json` and `config.json.prev`, and `setup.log`.
- `data\`: the database and its backups, the secret store, the roster seeds,
  the adblock lists, the sign-in browser profile.
- `logs\`.
- `temp\`, which includes the videos that wait for MCR approval.
- `archive\`.

Setup keeps a database, temp or archive folder that is configured outside the
installation folder. The page tells you this. Setup removes the installation
folder when it is empty.

Setup never touches the watchfolder. It keeps a folder that is the watchfolder
or contains it, in all locations. A watchfolder in the installation folder
thus keeps the installation folder too.

If Setup cannot remove an item, the last page gives the number of items. The
Apps & Features entry stays, so that you can do the removal again from there.
`Uninstall.cmd` (§2.5) removes only the service and the firewall rule.

### 2.4 Unattended install

Use this for deployment tools that run as administrator. Setup shows no page
and asks no question.

```text
OmniIngest-Setup-1.0.0-20261118-x64.exe /quiet [/dir <folder>] [/account <name>] [/no-firewall] [/answer <file>]
```

- `/quiet` needs an elevated process. If the process is not elevated, the exit
  code is 3. `/quiet` never asks for elevation. It prints only an error. Each
  line of a run that changes something goes to `setup.log`. A refusal, a
  cancel or a usage error writes no line.
- `/dir` is the installation folder, as an absolute path (default
  `C:\OmniIngest`). For an upgrade, give the folder of the installation.
- `/account` accepts only an account without a password: `default` (the
  virtual account `NT SERVICE\OmniIngestService`), a different
  `NT SERVICE\…` account, `NT AUTHORITY\NetworkService`,
  `NT AUTHORITY\LocalService` or `LocalSystem`.
  - A user account needs its password. A command line never gives a password.
    Install with the pages, or install with the default account and change it
    later with the pages (§2.2a).
  - Without `/account`, a new installation runs as the virtual account. An
    upgrade keeps its account.
- `/no-firewall` adds no firewall rule.
- `/answer <file>` is the answer file from the IT mode of the setup wizard
  (**Download answer file**, `omni-answers.json`, §2.1b).
  - Setup uses it only for a new installation. If the folder already has a
    `config.json`, Setup keeps that file and tells you this.
  - Setup takes from it: the watchfolder, the web port, the MCR open networks,
    the proxy and allowed-host settings, the archive, the metrics, the tenant,
    client and address of the mailbox, the LLM mode (`off`, `assist` or
    `primary`), provider, endpoint and model, and the wizard mode.
  - Setup never takes: a secret (a key that looks like a secret refuses the
    full file); TLS (Setup checks and records the certificate path, but does
    not apply it, because the certificate and its passphrase are not on the
    new computer); "setup completed" (a new installation always starts with
    the wizard).
  - An unknown key, or a value of the wrong type, refuses the full file before
    Setup installs anything (exit code 5).
  - With `/quiet`, an answer file with a share as the watchfolder also needs
    `/account` (§2.1c).

Setup is a windowed program. A script must wait for it explicitly:

```bat
start "" /wait OmniIngest-Setup-1.0.0-20261118-x64.exe /quiet /dir D:\OmniIngest /answer C:\Deploy\omni-answers.json
echo %ERRORLEVEL%
```

```powershell
$p = Start-Process .\OmniIngest-Setup-1.0.0-20261118-x64.exe -ArgumentList '/quiet', '/dir', 'D:\OmniIngest' -Wait -PassThru
$p.ExitCode
```

In Windows PowerShell 5.1, put a value with a space in double quotes inside the
single quotes (`'"D:\Omni Ingest"'`). `& .\OmniIngest-Setup….exe` does not
always wait. `cmd /c "… > file"` captures nothing. To keep the error text, add
`-NoNewWindow -RedirectStandardError setup-error.txt` to `Start-Process`.

The same switches remove the installation (`/uninstall /quiet`; add
`/remove-data` to remove the data too). They also change the account
(`/change-account /account <name> /quiet`).

| Exit code | Meaning |
|---|---|
| 0 | Done. |
| 1 | Failed. For an upgrade or an account change, the return to the previous state was not complete (the message tells you what). See `setup.log`. |
| 2 | Wrong command line. |
| 3 | Needs administrator rights. |
| 4 | The Setup file is damaged or incomplete. Copy it again and check its `.sha256`. |
| 5 | Refused before Setup changed anything (§2.1c). |
| 6 | Cancelled, or the administrator prompt was refused. |
| 7 | The upgrade or the account change failed. The previous state is back and runs. |

### 2.5 From the command line (Install.cmd)

You can install the zip without Setup, in a console window.

NOTE: Do not unzip on a mapped network drive. The copy of `Install.cmd` that
runs with administrator rights does not see your drive letters.

1. Unzip the zip into a local folder on the server.
2. Double-click **`Install.cmd`**. It asks for administrator rights.
3. Type the Dalet watchfolder when it asks.
4. Continue in the browser as in §2.1 (*The end of the installation*).

`Install.cmd` installs in the same way as Setup, but it makes no Apps &
Features entry. Setup can later upgrade such an installation, change its
account and remove it.

| Option | Meaning |
|---|---|
| `--watchfolder "\\nas01\ingest"` | The Dalet watchfolder. |
| `--account "NEWSROOM\svc_omni"` | Run the service as this account. The console asks for its password. The default for a new installation is the virtual account `NT SERVICE\OmniIngestService`. `--account LocalSystem` cancels this default. A network watchfolder needs an account that the share accepts (§2.1, *The account*). An upgrade keeps the account. `--account "NT SERVICE\OmniIngestService"` changes an old LocalSystem installation. |
| `--dir D:\OmniIngest` | Install in a different folder. |
| `--port 8081` | Use a different web port. |
| `--yes` | Accept the defaults. Ask no questions. |
| `--no-firewall` | Do not add the firewall rule. |
| `--import D:\OmniDownloader` | Move a current setup on this PC (configuration, database, keys, seeds). |

To upgrade, run the `Install.cmd` of the new release. It upgrades as in §2.2.
To uninstall, run `Uninstall.cmd`. It removes the service and the firewall
rule. The installation folder (database, configuration, logs) stays. Delete it
manually if you want.

### 2.6 The tray icon and the service rights

Setup adds a small icon to the notification area of the server (the tray,
next to the clock).
The icon starts at the sign-in of each user. The sign-in entry is
`OmniIngest-Setup.exe --start-tray` (registry value `OmniIngestTray`). This
entry starts `omni-ingest.exe tray` from the installation folder. No console
window opens.

The dot on the icon shows the state of the service:

| Dot | State |
|---|---|
| green | The service runs. |
| grey | The service is stopped. |
| amber | The service starts or stops, or the icon cannot read the state. |

The menu of the icon:

| Item | What it does |
|---|---|
| «Άνοιγμα MCR» | Opens the MCR desk in the browser. |
| «Άνοιγμα Admin» | Opens the Admin page in the browser. |
| «Εκκίνηση υπηρεσίας» | Starts the service. |
| «Διακοπή υπηρεσίας» | Stops the service. The icon asks first. |
| «Επανεκκίνηση υπηρεσίας» | Stops and starts the service. The stop waits for the deliveries in progress, a maximum of 3 minutes. |
| «Κλείσιμο εικονιδίου» | Closes the icon. The service continues. The icon starts again at the next sign-in. |

**The service rights.** Setup gives the signed-in (interactive) users of the
server the right to start, stop and query this one service. Thus the icon
needs no UAC prompt. The right applies only to `OmniIngestService`. It does
not apply to other services. The owner of the station decided this.

CAUTION: Each person who signs in on the server, also through Remote
Desktop, can stop ingest. While the service is stopped, no mail is read and
no video is delivered. Give sign-in rights on the server only to persons who
must have them.

If a command of the icon fails with "access denied", the icon tells you that
your account does not have the right. Run Setup again (§2.2). Setup gives the
right again.

Setup also does these steps:

- An upgrade compares the rights. It does not add a second entry for a right
  that exists. An older Setup added duplicate entries at each upgrade.
- An uninstall removes the sign-in entry.

---

## 3. The tools

| Tool | Version | How the service keeps it |
|---|---|---|
| ffmpeg / ffprobe, x64 computers | 9.0.2 (gyan.dev full build) | **Pinned** by SHA-256. It never upgrades by itself. |
| ffmpeg / ffprobe, ARM64 computers | 9.0.2-39-g7adfbe40dc (BtbN GPL build, native ARM64) | **Pinned** by SHA-256. It never upgrades by itself. |
| bmxtranswrap | 1.6.0 (BBC bmx) | **Pinned** by SHA-256. It never upgrades by itself. |
| yt-dlp | latest stable | Verified update each night at 03:00. The service keeps the previous build for a rollback. |
| Deno | latest | yt-dlp needs it for YouTube. The service keeps it current. |

Each delivered file has the label BT.709 (colour primaries, transfer and
matrix), in the MPEG-2 video and in the MXF picture descriptor.

**Admin → Maintenance → Toolchain** shows each tool with its state ("pinned
build", "not the pinned build", "missing" or a version), and an **Install** or
**Repair** button. **Install** downloads the exact pinned build and checks its
checksum. Jobs wait while the service replaces the file.

**Admin → Maintenance → Download engine** shows the installed yt-dlp and the
latest yt-dlp. It has **Update yt-dlp now** and a rollback to the previous
build. The card waits a maximum of 30 seconds for each answer: first the
version of the installed yt-dlp, then the latest release on GitHub. If an
answer does not come, the card shows «Unknown» or «Error running binary». The
page does not wait longer.

If the service stops while the nightly update checks a new yt-dlp or Deno
build, the next start puts the previous build back. The next update checks the
release again.

**Early yt-dlp update.** The verified yt-dlp update also runs before 03:00
when these conditions are true:

- One platform (YouTube, X, Facebook, Instagram, TikTok, Vimeo, Dailymotion,
  Streamable) has 3 extraction failures in 30 minutes. A rate limit or a login
  wall does not count.
- The last early update was more than 6 hours ago.
- The nightly update is on (`ytdl_auto_update_nightly`).

The early update waits a maximum of 1.5 minutes for the current jobs. If they
are still busy, it tries again later. The service records it as a run of
`ytdl_update` with the note `early: …` (§7). The 03:00 run also occurs. When the
service keeps the new build, the jobs in review that wait for it get their
second chance (§5.3, `retry.second_chance_window_mins`).

**A missing yt-dlp or Deno.** The service does not wait for 03:00.

- If `yt-dlp.exe` is missing, the service puts back the previous build
  (`yt-dlp.exe.prev`). If there is no previous build, it installs yt-dlp
  again. This occurs at start-up, and after a job that did not find yt-dlp.
- After 3 failed repairs in a row, the service tries a repair a maximum of
  one time each hour.
- If Deno is missing, the `deno` health line is red (§8).

**Checks of a new yt-dlp build.**

- A new build must answer `--version` before the service uses it. If it does
  not answer, the service keeps the current build.
- If the download of a new build fails, the service tries again after 2
  hours, a maximum of 3 times.
- The service does not download a release again that it already refused.
- Two failed `ytdl_update` runs in a row make the `maintenance` health line
  red. A red line goes to the Event Log (§5.3, *Event Log entries*).

**One try with the nightly yt-dlp.** Some links fail because the stable
yt-dlp cannot read them yet. The nightly build of yt-dlp can sometimes read
them.

- A job gets this try when the usual retries ended with one of these codes:
  `NO_STREAM_FOUND`, `UNSUPPORTED_URL` or `VIDEO_UNRESOLVED`.
- The service downloads the nightly build only when a job needs it, into
  `bin\yt-dlp.nightly`. It does this a maximum of one time in 6 hours. It
  checks the SHA-256 of the build, and the build must answer `--version`.
- Each job gets one try with the nightly build. The live `yt-dlp.exe` does
  not change.
- When the try gives a video, the audit log records `Job #<id>: nightly
  yt-dlp used for <platform>`.
- The try is off when the automatic yt-dlp updates are off
  (`ytdl_auto_update_nightly`). The service reads this setting at start-up.

**How the service starts yt-dlp.** The service always starts yt-dlp with
`--ignore-config`, `--no-plugin-dirs`, `--encoding utf-8` and
`--ffmpeg-location`, which points to the pinned ffmpeg in `bin\`. This applies
to downloads, probes, the cookie test, the self-check, the canaries, the
benchmark and the repair route.

- The service ignores a `yt-dlp.conf` in the profile of the service account,
  and a yt-dlp plugin folder.
- A merge always uses the pinned ffmpeg.
- `--encoding utf-8` makes yt-dlp write Greek titles and error messages in a
  form that the service can read. The Windows language settings have no
  effect.
- The service shows the full error of a tool, also when the output contains
  characters that it cannot decode.

**The CPU of the computer.** The service reads the CPU of its computer.

- On an ARM64 Windows computer, it installs the native BtbN ARM64 ffmpeg and
  ffprobe. The x64 build runs under emulation there, and it stopped (hung) in
  the past.
- On all other computers, and when it cannot read the CPU, it uses the x64
  gyan.dev build.
- bmxtranswrap has no ARM64 build. The x64 build is used on all computers (with
  emulation on ARM64).
- An install at start-up occurs only when a file is missing. It then installs
  the full pinned archive of that tool (ffmpeg and ffprobe together).
- If an x64 ffmpeg is in `bin\` on an ARM64 computer, the `pinned_tools` health
  line tells you this. **Admin → Maintenance → Toolchain → Repair** replaces it
  with the native build.

**Why the encoder is pinned.** The broadcast output was validated with that
exact build. The service never uses an ffmpeg, ffprobe or bmxtranswrap from the
system PATH. If a tool is missing from `bin\` at start-up, the service
downloads the pinned build (maximum 3 minutes, smallest first). If this fails:

- The queue stops.
- The `pinned_tools` health line gives the missing tool.

To correct it:

1. Click **Admin → Maintenance → Toolchain → Install**.
2. Restart the service.

---

## 4. File locations

All paths are relative to the installation folder, never to the current
directory. The global option `--root <folder>` sets a different installation
folder for a command (§9).

| Path | Content |
|---|---|
| `config.json` | The configuration (no secrets). |
| `config.json.prev` | `config.json` before the installer, or `setup --answer`, last wrote it. |
| `config.json.v1.bak` | A first-version `config.json` before the change to config v2 (§5), with the secrets removed. |
| `omni-ingest.exe.prev` | The previous program, from an upgrade. |
| `OmniIngest-Setup.exe` | The copy of Setup that Apps & Features runs for Modify and Uninstall. |
| `setup.log` | The actions of Setup. Setup adds each run that changes something, under a line with its date (UTC). |
| `data\omni.db` | The database: queue, mail, users, audit. |
| `data\secrets.bin` | The encrypted secret store (Windows DPAPI, tied to this PC). |
| `data\backups\` | The database backups (before migrations and each night, §7). |
| `data\backups\config\config.json.last-good` | The last good copy of `config.json` (§5). It contains no secret. |
| `data\signin-profile\` | The browser profile for `cookies sign-in`. |
| `bin\` | The tools. |
| `logs\omni-ingest.YYYY-MM-DD.log` | The daily log, with secrets removed. The service keeps 30 days (`log.retention_days`). The older days together can use a maximum of `log.max_total_mb` (2048 MB). Each night the service removes the oldest files first. It never removes the file that it writes now. |
| `temp\jobs\<id>\` | The working files of a job. The service removes them when the job ends. |
| `temp\held\<id>\` | Repaired videos that wait for approval. |
| `temp\clip\<id>\` | The downloaded original of a long video that waits for the selection of MCR, and its preview. The service removes them when the video is delivered, or after 3 days. After that, a selection downloads the video again. CAUTION: an original of some hours can use many GB. Keep sufficient free space on this volume for the long videos of 3 days. |
| `temp\preview_src\<id>\` | The preview of any other downloaded video («Προεπισκόπηση» on the desk). The service removes it 24 hours after the last use. |
| `archive\YYYY\MM\DD\` | The downloaded source of each delivered job, and a `.json` sidecar. The service keeps them 14 days. |

NOTE: The log never contains a web address from a Graph error or from the yt-dlp
update check. It does not contain the answer of the language model.

**Delivered files.** Delivered files go into the watchfolder as
`<index>_<JOURNALIST>_<KEYWORD>.mxf` (for example `01A_PAPADAKI_FOTIA.mxf`).

- The index has a minimum of two digits: 1 becomes `01`. Files that a
  version before this rule delivered keep their names (`1A_…`).

- The service writes the file as a hidden `.…tmp` file. It renames the file
  when it is complete. Thus Dalet never sees a partial file.
- The service never overwrites a file. A second delivery becomes `…_2.mxf`.
- If a copy stops before the end, a hidden `.<name>.mxf.tmp` file stays (and
  possibly a `.omni-probe-<number>.tmp` file). The service removes such a file
  when it is older than 10 minutes and no program has it open. It does this at
  start-up, each night at 04:15 (the `watchfolder_staging` task, §7), and when
  it needs the name again. It never touches finished `.mxf` files or other
  files.

**No second delivery after a crash.** Just before the final rename, the job
records the name of the file. After a crash, a restart or a lost lease, the
service uses this record. The start-up recovery and the lease reaper apply the
same rules:

- If the file is in the watchfolder, the job ends as delivered ("Recovered
  after a restart"). The service never delivers it a second time.
- If the file is not in the watchfolder, the job goes to review
  (`DELIVERY_UNCONFIRMED`). Possibly the rename did not occur, or possibly
  Dalet took the file already. The service cannot know which. Thus it never
  runs the job again from its link. The job history gives the file name.
  Check Dalet for that name before you try again (§11.1).
- If the share does not answer at that time, the job waits for the
  watchfolder (§11.1) with that record. When the share answers, the two rules
  above apply.
- If the job has no record (it stopped before the final rename), the job runs
  again from its link. It does this only while it has tries left and is not
  older than `retry.max_age_mins`. If not, it goes to review
  (`LEASE_EXPIRED`).

---

## 5. Configuration

Most settings are on the Admin page. The other settings are in `config.json`.
`config.example.json` shows each key.

**How to edit config.json.**

NOTE: The write right of the service on `config.json` is an entry on that file
itself. A tool that replaces the file removes the right. If this occurs, run
the installer again to restore it.

1. Edit the file in place (Notepad is applicable).
2. Save the file.
3. Restart the service.

The service ignores one UTF-8 byte-order mark at the start of the file.
(Windows PowerShell 5.1 writes one.)

**Config v2.** The first versions kept some settings at the top of the file. At
its first start, a newer version moves them into their sections:

- `ollama_endpoint` and `ollama_model` become `llm.endpoint` and `llm.model`.
- `email_poll_interval_secs` becomes `mail.poll_interval_secs`.
- The service removes the old `imap_*` and `email_*` keys. IMAP is not
  supported. The mailbox is the `graph` section.
- If a key is in the two locations, the service keeps the key in the section.
- The service log gives each key that it moved.

The service keeps the old file next to the new file as `config.json.v1.bak`
(`config.json.v1.2.bak` and so on if that name exists). It never overwrites a
copy. It removes all passwords and secrets from the copy. If the service
account cannot make files in the installation folder, the copy goes to
`data\backups\config\`, and the log tells you this. If the service cannot write
the new file and `config.json` changed, the log gives the copy that contains
the previous settings.

**The last good copy.** After each save that is successful, from the panel or
from the service, the service writes a last good copy:
`data\backups\config\config.json.last-good`. Each start that can use
`config.json` also writes the copy. Thus the copy always contains the last
configuration that was fully saved or that started correctly. It never
contains a secret. The service writes it only when `data\` is next to
`config.json`. If the service cannot write the copy at start, the `config`
health line becomes amber.

**A config.json that is not usable.** `config.json` can be missing. It can be
not valid after a power cut during a save, or after an error in a manual edit.
It can contain a value that the service cannot start with. In these
conditions, the service starts with the last good copy. It tells you this on
the `config` health line and with a Warning in the Event Log. A valid
`config.json` always has priority over the copy.

1. If `config.json` is missing, copy the last good copy back as `config.json`.
   Then restart the service.
2. If `config.json` is not valid, correct it. Then restart the service.
3. Alternatively, save a setting in the admin panel. The save replaces
   `config.json` with the settings that the service uses now.

If a different program holds `config.json` open (for example a backup agent or
an antivirus agent), the service tries again for a short time. It never
replaces such a file with the copy. If the file stays locked, the service stops
with "Failed reading config file at …", and Windows starts it again.

**A value that is not usable.** The service gives the key, the value and the
correction, in the log and in the error when it does not start. Example:
``config.json: `web_port` = (text, 6 characters) cannot be read (expected
u16). Fix: write a value like the default, 8080, or remove `web_port` to use
the default.``

- The message shows a wrong number or yes/no value as you wrote it.
- For text where a number or yes/no belongs, the message gives only the
  length. The text can be a key that you pasted in the wrong location.
- The message shows the value of a password, secret, key, token, cookie or
  credential as `<removed>`.
- For a section, a list, a mode or a path in the wrong location, the message
  gives the name, without the value.

The service does not use a `config.json` with a value of the wrong type, a
`web_port` of 0 or an empty `watchfolder_path`. It starts with the last good
copy when that copy exists, and tells you this. It refuses to start only when
there is no copy.

The service reads some values only in a range. It logs a value outside its
range at start, with the value that it uses. The ranges are:

| Setting | Range |
|---|---|
| Concurrent downloads (`max_concurrent_downloads`) | 1–10 |
| Concurrent encodes (`max_concurrent_transcodes`) | 1–8 |
| `mail.poll_interval_secs` | 10–3600 |
| `retry.max_age_mins` | 30–360 |
| `pacing.per_host_concurrency` | 1–4 |
| `pacing.min_gap_secs` | 0–120 |
| `performance.cpu_percent` | 25, 50, 75 or 100 |

The service ignores a key that no setting reads (for example the wrong
spelling `watchfoldr_path`). It logs the key at start with the nearest known
key (`watchfolder_path`). A value outside its range and an unknown key both
make the `config` health line amber.

### 5.1 Network and sign-in (`security`)

| Key | Default | Meaning |
|---|---|---|
| `mcr_open_networks` | `["127.0.0.1/32", "::1/128"]` | Networks whose PCs open `/mcr` **without** a sign-in, for example `["10.20.0.0/16"]`. If the list is empty, all persons sign in. |
| `trust_proxy_header`, `trusted_proxies` | off | Use only behind a reverse proxy. The service then reads the client address from `X-Forwarded-For`, **from the right**. It skips the entries from a peer in `trusted_proxies`. The first different address is the client. Thus the service never believes a forged entry on the left. If an entry is not an address (or a header line is not plain ASCII), the client is **unknown**. An unknown client is on no allowlist, and the service never thinks that it is the proxy. If a trusted proxy sends `X-Forwarded-Host`, that header must also name an allowed host (see `allowed_hosts`). |
| `allowed_hosts` | `[]` | More names for the panel, for example a DNS alias or the name of the reverse proxy (syntax example only: `["mcr.example.net"]`). See the text below the table. |
| `egress_allow_networks` | `[]` | Internal networks (loopback, private, link-local, reserved) that jobs can connect to. If the list is empty, the service never downloads a link to an internal address. Addresses in these networks pass the internal-address rule. Syntax example only: `["10.0.0.0/8"]`. The egress proxy applies this rule to each connection, also after a redirect (see *The egress proxy* below). |
| `session_hours_admin` / `session_hours_user` / `session_days_mcr` | 8 / 12 / 30 | The length of a session. |
| `session_idle_hours` | 12 | The service signs a person out after this idle time. |
| `login_rate_limit_per_5min`, `login_rate_limit_per_account_hour` | 5, 10 | The sign-in lockout. |

**`allowed_hosts` in detail.**

- The service always answers to `localhost`, `127.0.0.1`, `::1`, the NetBIOS
  name of this PC, its DNS host name and FQDN, each address of its network
  interfaces, and `web_host`.
- For each different `Host` header, or no `Host` header, the answer is **421
  Misdirected Request**. This is a defence against DNS rebinding.
- Add a name when users type an alias that is not in that list. Then restart
  the service.
- The service reads the names at start-up. It reads the interface addresses at
  start-up. It reads them again, a maximum of one time each minute, when a
  request names an unknown IP address. Thus a new DHCP lease or VPN needs no
  restart.
- The `Host` that the service receives must always be allowed. Behind a
  trusted proxy, each entry of `X-Forwarded-Host` must also be allowed. Thus
  the proxy must keep the client's `Host`, or send a name from this list.
- If a request has an absolute URI and a `Host` header, the two must agree.

**The database does not answer.** If the database does not answer during a
sign-in check (for example during a long compaction), the service does not sign
the person out. The answer is HTTP 503 with the code `DATABASE_UNAVAILABLE` and
the text «Η βάση δεδομένων δεν απαντά αυτή τη στιγμή· δοκιμάστε ξανά σε λίγο. Η
σύνδεσή σας δεν έληξε.» A wrong or expired session token is refused as usual.

**HTTPS.** Set `tls.cert_path` to a `.pfx` file. Keep its passphrase with
`omni-ingest secrets set web.tls_password`.

**The egress proxy.** A mailed link can point, directly or after a redirect,
to an address on the station network. The service does not let a job
connect there.

- The headless browser, yt-dlp (also the segment downloads of its ffmpeg),
  the ffprobe of the repair gate and the cookie test connect to mailed links
  only through a local egress proxy on `127.0.0.1`.
- The proxy checks each connection. It refuses private and LAN addresses,
  also after a redirect. Only the networks in `egress_allow_networks` pass.
- The headless browser also has WebRTC and preconnects locked.
- If the proxy cannot start, the job fails with a network error and tries
  again later. The service never connects directly.
- The `egress` health line shows the state of the proxy (§8).

NOTE: A machine policy that forces a browser proxy (`ProxyMode` or
`ProxyServer` in the Edge or Chrome policies) has priority over the egress
proxy. Ask IT to check the browser policies on the server that runs the
service.

### 5.2 Mailbox (`graph`)

| Key | Meaning |
|---|---|
| `tenant_id`, `client_id` | The Entra ID app registration. |
| `mailbox` | The address of the ingest mailbox. |
| `write_access` | `false` (default): the service never changes the mailbox. `true` (needs `Mail.ReadWrite`): the service marks processed mail as read and moves it to `processed_folder`. It moves failed mail to `failed_folder`. You can read a mail again after such a move (**Reprocess**, «Να διαβαστεί ξανά»): the service asks Graph for ids that do not change when a mail moves. This is not possible for a mail that an earlier version moved. |
| `client_secret_expires` | The expiry date of the client secret, `YYYY-MM-DD`. If it is absent, nobody entered it. The `mail` health line becomes amber 30 days before the date. It becomes red 7 days before the date and after it. This is not a secret, and it is not in the answer file. |

**The client secret.** The client secret goes into the secret store, never into
`config.json`. Use one of these:

- **Admin → Settings → Mailbox**, with its expiry date.
- **Credentials → Microsoft Graph client secret**.
- `omni-ingest secrets set graph.client_secret`.

The **Mailbox** card tests the access (**Test mailbox**) and saves the settings
(**Save**). The service uses them from the next mail check, without a restart.
The service reads the mailbox every `mail.poll_interval_secs` seconds (default
10, minimum 10).

The deterministic parser processes each mail by itself. The service also
processes mail from an address that is not in the roster. It names the files
with a placeholder until you add the person (§6.3). A mail that matches an
ignore rule makes no jobs (§6.4).

**A maximum of 100 automatic jobs for each mail.** The limit is fixed. You
cannot change it.

- The service always queues video attachments. They count toward the limit.
- The service queues the links in the order of the mail until the total is
  100.
- The service does not queue the links after that point. The desk shows them
  as links not downloaded, each with the button that queues it («Λήψη και
  αυτού ως N»). The mail also gets a note with the number of these links.
- Links that the parser skips for a different reason (photos, repeated links,
  action pages, links in a signature) do not count.
- A second reading of the mail queues the same jobs. It never queues link 101
  by itself.

**A mail that the service cannot read.**

- The service tries a mail three times. Then it records the mail as failed and
  leaves it for a person (the desk tab «Εισερχόμενα», filter «Θέλουν
  προσοχή»).
- A temporary answer from the mailbox (busy, throttled, unreachable, HTTP 408,
  429 or 5xx, a timeout) does not count as one of the three tries. The service
  tries the mail again after a wait. The wait starts at 1 minute and doubles to
  a maximum of 10 minutes. It is never shorter than the wait that the mailbox
  asks for (Retry-After).
- The service does this for a maximum of `retry.max_age_mins` (2 hours by
  default). After this time, each such failure counts as one of the three
  tries.
- While the service holds a mail for a temporary failure, the desk does not
  show it. After 15 minutes, the `mail` health line becomes amber. It gives the
  number of held mails and the minutes since the oldest one. An expiring
  client secret has priority on this line.

**An attached video that does not download.**

- When the download of an attachment fails for a temporary cause (for example
  a dropped connection), the service tries it again by itself. The first wait
  is 1 minute. The waits increase to a maximum of 10 minutes. The service
  handles new mail first.
- During this time the job is in «Χειροκίνητη λήψη». Its card gives the time of
  the next try.
- The service stops after `retry.max_age_mins` (2 hours by default). It stops
  immediately if the mailbox says that the attachment is not there, or if a
  file of more than approximately 240 MB arrives too slowly. The card then
  tells you to save the attachment from the mail.

**One automatic second reading.** The service reads a failed mail again one
time, by itself. This occurs after the first good mail check that follows one
of these events:

- A restart of the service.
- A tool update: yt-dlp or Deno kept after the nightly check, or a tool
  installed or updated from the Admin page.

These limits apply:

- Only a mail received in the last `retry.max_age_mins` (2 hours) gets this
  chance.
- A mail that made a video before it failed never gets it.
- A mail that a person already asked to read again (**Reprocess** here, or «Να
  διαβαστεί ξανά» on the desk) never gets it.
- The second reading does not queue a link again if it was delivered in the
  last 24 hours, under any journalist.
- The second reading does not queue a second job for a link that already has a
  job from that mail, in any status. A **Reprocess** by a person queues as
  usual.

If the mail fails again, it stays failed. **Recent mail** marks it **needs a
person**. The service does not try it again by itself.

**Mail only from today 00:00.** The service reads only mail that arrived at
or after 00:00 today (local time of the server).

- After an outage, a restart, an upgrade or a new install, the service never
  reads mail that arrived before today 00:00. Thus an old backlog never
  floods the desk.
- A service that ran at midnight still reads the last minutes of the day
  before.
- A mail of an earlier day that a person moves out of Junk is not read. MCR
  queues its links by hand.
- `omni-ingest mail-ingest --eml` (§9) has no such limit. A second reading
  that a person asks for (**Reprocess** in **Recent mail**, or «Να διαβαστεί
  ξανά» on the desk) also has no such limit.

**Archived mail.** MCR can move a mail to «Αρχειοθετημένα» («Απόρριψη»,
«Καθαρισμός λίστας»), and the nightly task `mail_archive` does this for
finished mail (§7). The database keeps all archived mail and its jobs. While
a mail is archived, the service does not read it again, and nobody can queue
a link from it. This also applies to **Reprocess** in **Recent mail**. MCR
first puts the mail back with «Επαναφορά» (User Guide §4.3).

**Read a different mailbox.** The service can read a different mailbox
directly, for example the master mailbox of the desk. Then the desk does not
forward mail to the ingest mailbox. Do these steps:

1. In Exchange Online PowerShell, let the app read the mailbox:

   ```powershell
   New-ApplicationAccessPolicy -AppId <client id> `
       -PolicyScopeGroupId desk@example.gr -AccessRight RestrictAccess
   ```

2. Run `Test-ApplicationAccessPolicy -Identity desk@example.gr -AppId <client
   id>`. The result must be `Granted`. After that, Graph can need up to
   approximately one hour before it gives access.
3. In **Admin → Settings → Mailbox**, type the mailbox. Click **Test
   mailbox**, then **Save**. Keep `write_access` off: the service must not
   change the mailbox of the desk.
4. Disable each forward or Bcc rule that sends the same mail to the service.
   Thus each mail arrives one time.

### 5.3 Processing

| Key | Default | Meaning |
|---|---|---|
| `max_concurrent_downloads` | 3 | Jobs that download at the same time. This number also sets how many headless browsers can run at the same time: minimum 3, maximum 4. The service reads it at start. A job that gets no free browser in time is tried again later with `NETWORK`. |
| `max_concurrent_transcodes` | 2 | Videos encoded at the same time. The speed test can set it (see *How much of the PC the encoder uses* below). |
| `performance.cpu_percent` | 100 | The part of the logical processors that all encodes and loudness passes together can use: 25, 50, 75 or 100. Processor 0 stays free below 100. |
| `performance.low_priority` | true | The encode, the loudness pass, the packet scan and the rewrap run below normal priority. |
| `performance.gpu_decode` | off | `auto`: the graphics card decodes the source, only if it is progressive 8-bit 4:2:0 H.264. The CPU decodes all other sources. |
| `performance.auto_tune` | true | The speed test sets `max_concurrent_transcodes` by itself. |
| `retention_days` | 7 | How long the service keeps the working files of finished jobs. The file of a mail attachment stays while its job waits for a person, for a maximum of 90 days. |
| `mail_text_retention_days` | 30 | How long the service keeps mail text for the desk. The real maximum is 90, because the service removes the handled-mail records after 90 days. |
| `archive.enabled`, `archive.retention_days` | true, 14 | The archive of downloaded sources. |
| `log.retention_days`, `log.max_total_mb` | 30, 2048 | The number of daily log files to keep, and the maximum size (MB) of the older files together. `0` = no size limit. The service reads them at start. An environment variable `RUST_LOG` on the service replaces `log.filter`. The log then tells you this at each start. |
| `retry.max_age_mins` | 120 | No automatic retry for a job older than this. The age starts when the job was queued, or at the last «Δοκιμή ξανά» of MCR. Range 30 to 360. See §10. |
| `retry.late_after_mins`, `retry.late_after_urgent_mins` | 10, 5 | After this number of minutes, a job that waits or runs (not yet delivered) is late: ordinary and urgent jobs. The age is counted as for `retry.max_age_mins`. Range 1 to 120. The desk shows a late job in the «Καθυστερούν» strip with its reason, and plays a sound one time. A live stream that waits for its next check is in the strip at all ages. See the User Guide, §4.9. |
| `clip.ask_over_mins` | 30 | A video longer than this number of minutes is not sent by itself. It waits (`LONG_VIDEO`) until MCR selects the whole video or a piece. Range 0 to 180. `0`: the service never asks, and it refuses a video longer than 3 hours (`SOURCE_TOO_LONG`). See the User Guide, §4.4. |
| `retry.second_chance_window_mins` | 120 | See *The second chance* below. Range 30 to 360, and never longer than `retry.max_age_mins`. |
| `locker.max_file_gb` | 20 | The largest file that a one-file share on Dropbox, Google Drive, OneDrive or SharePoint can bring when it downloads by itself (minimum 1). The service does not download a larger file. The job waits for MCR (`MANUAL_DOWNLOAD`), and its card gives the limit. |
| `locker.direct_shares` | true | A one-file share on Dropbox, Google Drive, OneDrive or SharePoint downloads by itself through its direct address. `false`: each such link waits for MCR (`MANUAL_DOWNLOAD`). Its card tells you that direct downloads are off. |
| `locker.browser_capture` | false | See *Browser capture* below. `false`: such links wait for MCR immediately. |
| `pacing.per_host_concurrency` | 1 | The number of yt-dlp runs that start at the same time on one video platform (YouTube, X, Facebook, Instagram, TikTok, Vimeo, Dailymotion, Streamable). Thus a mail with many links does not start the bot check of the platform. Range 1 to 4. A download gives back its turn when the video transfer starts. Thus downloads still overlap. A probe keeps its turn until it ends. A job that waits for its turn keeps its download slot. A wait of more than 2 s goes into the job history. |
| `pacing.min_gap_secs` | 8 | Seconds between two starts on one platform, plus up to 4 s at random. Range 0 to 120. `0` stops the gap. After a platform refuses a run as a rate limit (`RATE_LIMITED`), no new run starts there for 2 minutes. |
| `parser.urgent_keywords` | ΕΚΤΑΚΤΟ, BREAKING, URGENT | Mail with these words goes to the front of the queue. |
| `parser.max_attachment_mb` | 2048 | The largest attachment that the service takes. Graph must start to send it in 60 s. The full download can take 60 s plus 1 s for each MB. The download fails if no data arrives for 60 s. The service leaves no partial file. |
| `adblock_*` | on | Blocklists for the page reader. The service updates them each night. |
| `alerts.waiting_for_person_mins` | 15 | The service writes a video that waits for a person (in review, for a manual download, or held for approval) to the Windows Event Log one time after this time. Range 1 to 1440. |

**How much of the PC the encoder uses** (**Admin → Settings → Performance**).
These settings never change the format of the delivered file. They apply from
the next encode, without a restart.

- **Share of the CPU.** The card shows how many threads this PC has, and how
  many the limit leaves. On a PC with more than 64 logical processors the limit
  does not apply, and the log tells you this.
- **Decoding on the graphics card.** It may be faster on some PCs. But a
  graphics card can decode a damaged video wrongly without reporting it. Leave
  it off unless the speed test shows a clear gain. It applies only to
  progressive 8-bit 4:2:0 H.264 sources. If the encode fails, reports a decode
  error, or makes no picture for 60 seconds, the service runs it again without
  the graphics card and writes this in the job history. If this occurs in 3
  encodes in a row, the graphics card stays off until you save the card again
  or the service starts again. The card and an audit record tell you this. The
  service does not change `config.json`.
- **Videos encoded at once.** The service never stops an encode when you
  decrease the number. An increase above the number at start applies in full
  only after a restart.

The **Speed test** encodes a 12-second test video in `temp\speed_test`. It
measures the present settings, the graphics card, two videos at once, and 50 %
of the CPU. It delivers nothing and takes 2 minutes at most. It does not start
while a job waits or runs. If a job arrives, the test stops and the job runs.

The test also runs by itself (task `performance_test`, §7), one time for each
combination of CPU, ffmpeg version and CPU share. It then sets the number of
videos encoded at once: two, only if the two together do 15 % more work or
more. If not, one. It never selects more than two.

A test that fails, stops or does not complete changes nothing. The test never
changes the graphics card, the CPU share or the priority. For the graphics card
it only shows how much faster it was. If you set the number of videos yourself,
the automatic setting goes off. The test then only shows its result, with an
**Apply** button. A number of videos other than 2 that no test set (for example
from an earlier version) also stays. The test also changes nothing if you edited
`config.json` after the service read it. The results are in
`data\performance.json`. You can delete this file: the service then makes the
test again.

**The second chance** (`retry.second_chance_window_mins`). A job in review goes
back to the queue by itself when the cause of its failure is corrected:

- A new yt-dlp or Deno is kept after the nightly self-check: for jobs that did
  not find or read the video.
- A cookie jar is uploaded, signed in or tested good: for the jobs of that site
  that needed a login or were rate-limited.
- A news site works again: for the jobs of that site that did not find the
  video.

These limits apply:

- One time for each cause, a maximum of one time for a site, and three times
  in total.
- Never for a job that a person acted on («Δοκιμή ξανά», cancel,
  «Ολοκληρώθηκε», «Αρχειοθέτηση», reject, wrong video, a queued offered video…).
- Never for a job whose link is already in the queue, or was delivered again
  in the meantime.
- Only while the job is younger than this window. The age is counted as for
  `retry.max_age_mins`.

The job history shows «Αυτόματη επανάληψη» and the reason.

**Browser capture** (`locker.browser_capture` = `true`). Some file-locker pages
need a person: WeTransfer and similar services, or a share without a direct
address. With this setting, the service opens such a page one time in the
headless browser.

- The browser clicks the «Download» and «I agree» buttons. It keeps the one
  file that it downloads.
- The limits are 15 minutes and `locker.max_file_gb`.
- Each connection of the browser (from the page, a popup, a worker or a
  WebSocket) first passes the outbound rule of
  `security.egress_allow_networks`. It goes only to the address that the rule
  checked, on port 80 or 443 (or the port of the link). The service refuses a
  name that does not resolve.
- WebRTC sends nothing.
- The service keeps the file in `temp\captures\{job}` until the job ends. Thus
  a retry uses the same file.
- If the capture fails for any reason, the job waits for MCR
  (`MANUAL_DOWNLOAD`) one time. Its card gives the service and the reason. The
  service never tries the capture again by itself.

**Event Log entries.** The service writes to the Windows **Application** log
(source `OmniIngestService`) when nobody has the panel open. It writes one
entry when a condition starts and one entry when it ends. It does not repeat
an entry.

| Condition | Start | End |
|---|---|---|
| A health line becomes red | Error, event id 3000 | Information, 1000 |
| Videos wait for a person longer than `alerts.waiting_for_person_mins` | Warning, 2000 (one entry that names them) | No entry |
| The mailbox does not answer for 10 minutes | Error, 3000 | Information, 1000 |

- The service writes the change of a health line only after it stays for 3
  minutes. Thus a line that changes again and again at a limit writes nothing.
- The entries do not show email addresses and known secrets.
- After a restart, the service writes a condition that is still true one more
  time.
- A program fault (panic) goes into the log with its location. Under the
  service, it also goes to the Event Log, a maximum of one line each 10
  minutes.
- A console run (`omni-ingest.exe run`) writes these lines only to its log
  file.

### 5.3a Ingest into Dalet with a copy (`experimental`)

This function is experimental. It is off by default. When it is off, MCR puts
each file into Dalet manually and pushes «Έγινε ingest», as before.

When it is on, the button of MCR is «Ingest στο Dalet». The service copies the
delivered file into a folder that you set. Then it moves the original into the
subfolder `Ingested`. The original moves only after the copy is complete.

| Key | Default | Meaning |
|---|---|---|
| `experimental.ingest_copy_enabled` | false | `true`: the button copies the file, then moves the original. |
| `experimental.ingest_copy_path` | empty | The folder that gets the copies. |

**Turn it on**

1. Make the folder, or find the folder that Dalet reads. The service does not
   make it.
2. Give the account of the service the Modify permission on the share and on
   the folder (§2.1a, §2.2a).
3. Open **Admin → Settings → Ingest into Dalet with a copy**.
4. Type the network path of the folder, for example `\\nas01\dalet-in`. Do not
   use a mapped drive letter: the service does not see it.
5. Click **Test**. The result also gives the account of the service.
6. Set **On**, then click **Save**. No restart is necessary.

The folder cannot be the delivery folder, the archive or the temporary folder,
or be inside one of them.

**Rules**

- The service makes one copy at a time. The other copies wait for their turn.
- It never replaces a file. A name that is taken gets `_2`.
- It never deletes the copy in the folder, also when MCR pushes «Αναίρεση».
- The subfolder for the originals is always `Ingested`, beside the delivered
  file. You cannot change it.
- If the service stops during a copy, the original stays in its folder. After
  the start, the card of the video tells MCR that the copy stopped, or to look
  in Dalet first. The service does not start the copy again by itself.
- The history of the job and the audit log show each copy and who made it.

**Turn it off.** Clear **On**, then click **Save**. No test is necessary. The
desk gets «Έγινε ingest» again after some seconds. The files that the service
copied stay in the folder.

**CAUTION:** Tell MCR when you change this setting. With the function on, a
person who also drags the file into Dalet makes a second clip.

### 5.4 LLM assist (optional)

Use **Admin → Settings → LLM assist**. The parser makes the decision for each
job. The service asks the model where the parser is not sure (who the mail is
for, or a keyword), and for better names from what the links say (below).

1. Select a provider: LM Studio, Ollama, OpenAI, Azure OpenAI, Gemini,
   Anthropic, OpenRouter, Mistral, Groq or an OpenAI-compatible server.
2. Click **Load models**.
3. Click **Test**.
4. Click **Save and apply**.

The service keeps the keys encrypted. Online providers need https. They never
receive email addresses or phone numbers. When the LLM is off or does not
answer, the jobs are the same.

When the LLM is off, the service still reads the headline of a linked page if
the mail gives no keyword for that link (USER_GUIDE, file names). It uses the
same address rules as the LLM assist: never an internal address, at most 6
seconds for each page. If the page does not answer, the keyword comes from the
link.

When a worker starts a mail job that only its link named (or `ASSET`), it
reads the headline one more time. If there is no headline, it asks yt-dlp for
the title. This step takes at most 20 seconds and never stops the job. It
occurs one time for each job and only before the download. It also occurs when
the repair mode is off.

The service does not ask the model for 5 minutes after one of these failures:
no connection, no answer in the time limit, a refused key, a limit of the
provider, or an internal error of the provider. Thus a model that hangs delays
one mail, not the queue behind it. The service marks each mail in that time
`LLM_ASSIST_SKIPPED`. The parser still processes and queues the mail. If the
model answers but the service cannot use the answer, only that mail continues
without the model.

**What the service sends.** The model gets the roster, the groups, the subject
and the text of the mail, and what each link says about itself: the title, the
description and the account. For a post on Instagram, Facebook or TikTok, the
service asks yt-dlp for these words, with the cookies of the site if you gave
them. It does not download the video for this. It does not ask while a download
uses or waits for that platform, or during an update of yt-dlp. Then the name
comes from the mail and the link. The parts of a link after `?`
do not go into the list of videos. The mail text goes as the journalist wrote
it. For an online provider, the service first removes the email addresses and
the phone numbers from all of this. It never writes the text that it sends, or
the answer, in the log file.

**Names from links.** With **Let the model name the videos also from the title
or description of their link** on (`llm.names_from_links`, the default), the
model can give a better name to each video whose link says what it shows. Thus
«ΣΕΙΣΜΟΣ» can become `SEISMOSSITEIA`. If the journalist wrote a name for that
video or for its section, and the name is certain, its first word always stays
first. The service refuses a different name. Set the check box to off to ask
only about the uncertain names. The service waits at most 15 seconds for the
links of one mail.

**Daily limit.** The service makes at most `llm.max_calls_per_day` (300) calls
each day to an online provider. `0` = no limit. A model on this computer or on
the local network has no limit. At the limit, the parser makes all the
decisions until the next day, and the log file has one warning.

**Cost.** One mail is at most one call. The **Assist journal (LLM)** card
shows the calls and the tokens of today and of the last 30 days. For
`claude-haiku-5-5` it also shows an estimated cost in US dollars. This is an
estimate: the invoice of the provider is correct.

**NOTE:** For Anthropic, the service uses the Messages API of Anthropic with
the same key. The usual **Answer token limit** (400) is sufficient. When a
mail has many videos, the service uses a higher limit for that call.
**Disable thinking** has no effect there.

A model answer that is not valid does not go into the log file. The **Assist
journal (LLM)** card (§6) shows each mail where the service asked the model,
and the result.

### 5.5 Self-healing extraction (`repair`)

When a news page fails on the usual route, the repair route can collect page
evidence. It can then try saved recipes, a live page load and (optionally) a
model.

| `repair.mode` | Effect |
|---|---|
| `off` | The service operates as without repair. A `config.json` from before this version with no mode has this value. |
| `shadow` (default of a new installation) | The service records what repair *can* do. **Admin → Sites → Repair report (30 days)** shows it. Use this mode for one or two weeks first. When repair can have fixed 3 or more jobs in the last 14 days, the **Repair in shadow** card on the **Overview** shows **Switch repair to hold**. One click saves it to `config.json`. It applies from the next job, without a restart. The audit log records it. |
| `hold` | Repair runs. A video that it finds waits for MCR approval. The service deletes the video if MCR does not approve it in `hold_hours` (24) of open MCR desk time. Time with no desk open, or with the service stopped, does not count. The desk shows a reminder every 30 minutes while a video waits. The exceptions are good evidence and a trusted recipe (below). |

**Optional model step.** Set `repair.llm_enabled = true` with an explicit
`repair.llm_model`. The maximum is `llm_max_calls_per_day` (15) calls. First,
make one call manually with **Admin → Sites → Test URL** and **Use the model**.

**The service decides in place of a person.** `repair.auto_approve` (default
**on**, also in an old `config.json`) controls this. The service sends a video
to the watchfolder without approval when the evidence is good. It asks MCR only
when there is a doubt. Restart the service after you change this value.

A video from an unknown player goes directly to the watchfolder when all of
these are true:

- The address of the player contains an identifier of one video.
- The article shows no player from a different site.
- The site does not show the same player address in its other articles. (This
  condition is not applicable to a player that MCR approved.)
- MCR did not reject the last video from that player.
- MCR did not reject a video of this job. After «Λάθος βίντεο» and «Νέα λήψη»,
  the new video waits, also from an approved player.
- The file has sound, and its length is known and at least 5 seconds. When the
  page asked for video advertising, the minimum is 32 seconds.

A repaired video goes directly to the watchfolder when all of these are true:

- A saved recipe found it, not the model. MCR did not reject this recipe on this
  site.
- MCR did not reject a video of this job.
- The video is not already in the queue as a different job of the same article.
- All the checks are good, and the video is in the article.
- Its length is the length that the page gives. If the page gives no length, it
  is the only video that passed the checks, the page showed no advertisement
  file, and it is longer than 31 seconds.
- The file has sound.

All other videos wait. The desk shows the reason. When such a video is wrong,
press «Λάθος βίντεο»: the next videos from that player or recipe then wait for
MCR. Remove the file from Dalet manually.

Set `repair.auto_approve` to `false` to go back to approvals only: each unknown
player and each recipe then waits until MCR approves it.

**Trusted recipes deliver by themselves.** `repair.auto_deliver_after_approvals`
(default **5**, `0` = never) controls this.

- When MCR approved a recipe this number of times on a site, with **no**
  rejection there, the recipe delivers its video directly to the watchfolder.
  It does not wait for approval.
- The recipe must still be active on that site and not changed.
- A recipe from the model counts in the same way: it needs 5 real MCR
  approvals first.
- A video that the model found itself always waits for approval.
- MCR's «Επόμενη επιλογή» always waits for approval, also from a trusted
  recipe.
- The delivery is the usual atomic delivery. The job log shows «Παραδόθηκε
  χωρίς έγκριση». The **Repair report (30 days)** counts these deliveries for
  each site (column *Auto-delivered*).

**How trust ends.**

- **Each** MCR rejection of a video from that recipe on that site ends the
  trust immediately («Λάθος βίντεο», «Δεν είναι αξιοποιήσιμο» or «Άλλο»).
- «Λάθος βίντεο» also suspends the recipe on that site. Its videos then wait
  for MCR again.
- The service remembers a rejection permanently for the recipe steps and the
  site. The rejection stays after you delete the job, after the 90-day
  retention purge, and after the recipe becomes a player recipe.

CAUTION: The service checks the trust when the repair starts. A job of the same
recipe that already downloads when MCR rejects a different job still goes to
Dalet. After a rejection, check the deliveries from that site for the next few
minutes.

To go back to "nothing repaired gets to Dalet without MCR", set `0`. This also
stops the repaired videos with good evidence.

**Players learned from MCR.** An article can show its video in a player from a
different site that the service does not know. The video from such a player
is judged as above. When `repair.auto_approve` is off, it waits for MCR approval.

- When MCR approves one, the next videos from that exact player host go
  directly to the watchfolder, also when the address has no identifier. The job
  log shows a line that names the host. A file with no sound, or with a length
  that is not known, waits.
- Each rejection, for any reason, makes the videos from that host wait again.
  «Επόμενη επιλογή» is also a rejection. A later approval trusts the host
  again.
- **Admin → Sites → Video players learned from MCR** lists the hosts. Use
  **Forget** to remove one. Its next video is then from an unknown player.
- An approval of a player does not apply to repaired videos. «Επόμενη επιλογή»
  always waits for approval.

The `0` setting above does not stop the players. The videos of a player wait
again only after an MCR rejection, or when `repair.auto_approve` is off and you
**Forget** the player.

CAUTION: The service checks the trust when the browser chooses the video. A job
from the same player that already downloads when MCR rejects a different job
still goes to Dalet.

### 5.6 Secrets

The service keeps secrets only in `data\secrets.bin` (DPAPI). Manage them in
**Admin → Settings → Credentials**, or with the CLI:

| Key | Content |
|---|---|
| `graph.client_secret` | The Microsoft Graph app secret. |
| `llm.api_key` | The LLM provider key. |
| `teams.webhook_url` | The Teams webhook. |
| `web.tls_password` | The `.pfx` passphrase. |

The service never writes them to `config.json` or to the logs. The keys work
only on the PC where you saved them.

**A secret store that does not open.** A store can be copied from a different
PC, or damaged. The service never writes over such a store. It refuses a save
with the code `SECRET_STORE_UNREADABLE` and a message that gives the reason.
Thus the other secrets in the store are not lost. The health line `secrets`
(«Αποθήκη κωδικών») is red while the store does not open.

1. Stop the service.
2. Run `omni-ingest secrets reset`. The command renames the file that does not
   open to `secrets.bin.unreadable-<date-time>`, in the same folder. It does
   not delete the file.
3. Start the service.
4. Type the secrets again.

### 5.7 Metrics for a monitoring system (`metrics`)

Metrics are optional and **off by default**. When they are off, `GET /metrics`
is a 404, as for each unknown address, and the service measures nothing. To
switch them on, set the keys in `config.json` and restart the service:

| Key | Default | Meaning |
|---|---|---|
| `metrics.enabled` | `false` | Serve `GET /metrics` in the Prometheus text format. |
| `metrics.allow_networks` | `["127.0.0.1/32", "::1/128"]` | Clients that can scrape without a sign-in, for example `["10.20.5.10/32"]`. The service logs and skips an entry that is not valid. |

These clients can scrape: a client in `metrics.allow_networks`, or an **Admin**
session. A client in `security.mcr_open_networks`, or a person signed in as MCR
or as an ordinary user, cannot scrape. These get 403. Behind a reverse proxy,
the same `trust_proxy_header` rules give the client address.

The text contains only numbers. It contains no addresses, file names, paths,
persons or credentials. Example Prometheus job:

```yaml
scrape_configs:
  - job_name: omni-ingest
    metrics_path: /metrics
    scrape_interval: 30s
    static_configs:
      - targets: ["ingest-pc:8080"]
```

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `omni_jobs` | gauge | `status` | The jobs in each status now (all statuses, 0 when there are none). |
| `omni_jobs_finished_total` | counter | `status` | The jobs that got to a final status since the service started. |
| `omni_stage_duration_seconds` | histogram | `stage` | The time that a job used in a stage (buckets 1 s to 30 min), since the service started. |
| `omni_mail_last_poll_age_seconds` | gauge | none | Seconds since the last successful mail check. It is absent until one check is successful. |
| `omni_disk_free_bytes` | gauge | `volume` = `temp`, `watchfolder`, `archive` | The free space on each volume, as last read (every 15 s). A volume that did not answer for one minute is not included. |
| `omni_workers_busy`, `omni_workers_max` | gauge | none | The job runs now, and the maximum number of runs (downloads + encodes). |
| `omni_health` | gauge | `check` | 0 ok, 1 degraded, 2 down, for each check on the Admin page. |

The counter and the histogram start at zero at each start of the service.
Prometheus handles this as a counter reset.

---

## 6. The Admin page

The page has five sections in a sidebar on the left. The address ends in the
name of the section (`/admin#settings`), so a bookmark opens the section
directly. Each section loads only when you open it the first time. The search
box at the top of the sidebar finds a setting by its name. Accents and
upper/lower case have no effect. The page then shows only the cards that
agree, in all sections.

**Language.** The page and the setup wizard are in Greek. The **English**
button at the top changes them to English. **Ελληνικά** changes them back to
Greek.

- The browser keeps the selection, only for that browser. The MCR desk stays
  in Greek.
- The panel loads again after a change. The wizard draws the open step again.
  A value that you typed and did not save comes back from the saved settings.
- Terms such as CIDR, the proxy header, recipes and canaries have a one-line
  explanation where they show.
- A text from a tool or from the server (an error detail, a task description,
  an audit message) shows as it comes.
- This guide quotes the English labels of the panel, with the Greek name of
  each section. The Greek guide quotes the Greek labels.

The sections and their cards:

- **Overview** (Επισκόπηση): Needs the administrator, Health, Autonomy, Repair
  in shadow.
- **Settings** (Ρυθμίσεις): Setup, Watchfolder, Ingest into Dalet with a copy,
  Mailbox, Credentials, LLM
  assist, Network, TLS and archive, Operation, Performance.
- **People** (Άνθρωποι): User accounts, Newsroom taxonomy (groups, people and
  backups).
- **Sites** (Ιστότοποι): Sites, Cookies, Recipes, Repair report (30 days), Test
  URL, Self-heal, Self-check.
- **Maintenance** (Συντήρηση): Toolchain, Download engine, Database
  maintenance, Diagnostic bundle, Scheduled maintenance, Benchmarks, Audit log,
  Mail ignore rules, Recent mail, Assist journal (LLM).

Each action that removes or replaces something asks you first, on the page.
The action button tells you what it does.

| Card | Use |
|---|---|
| **Needs the administrator** | The items that need the administrator now: incomplete setup (with **Continue the setup wizard**), a pending watchfolder, each amber or red health line. Each item has a button to the section that corrects it. |
| **Health** | Each health line (§8) with its detail. |
| **Repair in shadow** | What the repair route can have done while `repair.mode` is `shadow`: the runs and the jobs that it can have fixed, for each site, and the latest such jobs. It shows **Switch repair to hold** when the condition is met (§5.5). |
| **Watchfolder** | Test and save the watchfolder (the same rules as the wizard). The service applies it between jobs. The switch **A subfolder per journalist and day** puts each file into a day folder (§2.1a). |
| **Ingest into Dalet with a copy** | Experimental, off by default. The folder where the button of MCR copies the delivered file: **Test**, **Save**, the switch **On** (§5.3a). |
| **Network, TLS and archive** | Web port, MCR open networks, TLS certificate and passphrase, trusted proxies, allowed host names, archive on/off and days. |
| **Operation** | Repair mode, downloads at the same time, how often the service reads the mailbox, Graph write access and its two folders, yt-dlp pacing, the retry, second-chance and late-strip windows, and the length from which MCR is asked about a video («Ask for videos longer than»). The card refuses a value outside its range, and gives the name and the range. The late strip, the question for long videos and the Graph settings apply immediately. The other settings apply after **Restart the service**. |
| **Performance** | How much of the PC the encoder uses, the videos encoded at once, and the speed test (§5.3). |
| **Setup** | If the setup wizard is complete. **Run setup wizard again** (§2.1b). A pending watchfolder. **Restart the service**. |
| **Download engine** | yt-dlp version, update now, rollback. |
| **Toolchain** | Install or repair ffmpeg, ffprobe, bmxtranswrap, yt-dlp, Deno. |
| **Credentials** | Set or clear the secrets of §5.6. |
| **Database maintenance** | See *Database maintenance* below. |
| **Diagnostic bundle** | See *The diagnostic bundle* below. |
| **Autonomy** | How often a video got on air with no person, and why a person was necessary (below). |
| **Self-heal** | The overnight retries of the last 30 days on news sites that stopped to give video. The service downloads nothing. |
| **Self-check** | The daily check links ("a link that has a video" for each site). **Add link**, remove, **Run the check now**. |
| **Sites** | The health of each site (healthy, degraded, broken): recent success, last error, canary checks, **Run now**. |
| **Video players** | Players that MCR approved or rejected: **Forget**. |
| **Recipes** | Learned extraction recipes: **Export recipes.json** / import, **Suspend**, **Retire for good**. |
| **Repair report (30 days)** | What the repair route did, or can have done. |
| **Test URL** | Send a page through extraction and the repair ladder. The service queues nothing (**Run**). |
| **Cookies** | Login cookies for each site (§6.1). |
| **Benchmarks** | Run the 65-link corpus, "Extraction only" or "Full". |
| **User accounts** | **Create user**, set the role, link to a journalist, **Reset password**, **Deactivate**. |
| **Mail ignore rules** | The rules that stop mail with no news video before it makes jobs: **New rule**, **Edit**, **Delete**, the **On** switch, the number of matches and the last match (§6.4). |
| **Recent mail** | Handled mail. **Reprocess** one mail. **needs a person** shows on a failed mail that the service already read again by itself (§5.2). |
| **Assist journal (LLM)** («Ημερολόγιο βοηθού (LLM)») | The mails where the parser rules were not sufficient, and the names that MCR changed. See *The assist journal* below. |
| **LLM assist** | §5.4. |
| **Newsroom taxonomy** | Groups and persons (roster), import/export, backups (§6.3). |
| **Audit log** | Who did what. |
| **Scheduled maintenance** | The nightly tasks (§7). **Run now** runs one task now. |
| **Mailbox** | Check the Graph access with new or stored credentials. Save the mailbox, a new client secret and its expiry date (from the next mail check). |

**Database maintenance.**

- The card purges completed jobs older than 7–90 days. It also purges their
  timeline, their evidence and their decided held records.
- It keeps a job whose held video still waits.
- It deletes in batches. Each batch is a separate transaction. If a batch
  fails, the card still reports what it removed, and the audit log records it.
- **Vacuum** compacts the database. See `vacuum` in §7. While jobs run, the
  card refuses the vacuum with «Τρέχουν εργασίες· η συμπίεση της βάσης γίνεται
  μόνο όταν δεν τρέχει καμία. Δοκιμάστε ξανά αργότερα.» (`JOBS_RUNNING`).

**The diagnostic bundle.** **Download the diagnostic bundle** gives one zip for
support.

- It contains the service log of the last 7 days (maximum 8 MB for each day
  and 40 MB in total, the newest first), `config.json`, the health checks, the
  tool versions, and the last 50 failed jobs with their history.
- Known secret values show as `***`. Web addresses lose the user name, the
  password and the query (`?…`). Cookie and authorization headers and
  `omni_session` show as `<removed>`. Settings with secret names show as
  `<removed>`.
- Tokens that look like plain words (only letters, or less than 8 characters)
  after a `…token` name or `Bearer` can stay in the bundle.
- The bundle never contains the encrypted secret store, cookie jars, the
  database or sessions.
- The service also keeps the zip in `temp\diagnostics` (the newest three). The
  audit log records each bundle.
- The service makes one bundle at a time. A second click during that time, or
  an error, shows a short page that tells you this, with a link back.

**Autonomy report.** This card is on the **Overview**.

- *Delivered untouched* is the percentage of the videos that got on air
  (delivered to the watchfolder, or put into Dalet manually) that nobody
  touched.
- A touch is: a retry, rename, approval or rejection, next choice, cancel,
  new download, "wrong video", "run now", remove or manual completion.
- A video that MCR queued manually from an offered video, or from a skipped
  mail link, starts as touched (*Queued by MCR from an offer or a skipped
  link*). A link added on the desk or on the journalist page does not start as
  touched.
- Automatic retries and a wait for the watchfolder are not a touch.
- A video that a person later marks as wrong counts as touched.
- The 14-day soak test uses this figure. The target is 95 % or more.
- The smaller *Strict* figure divides by all finished jobs, which includes
  cancelled and removed jobs.
- The tables show the first error code of the jobs that needed a person (*Why a
  person was needed*), the first action of the operator (*What the operator
  did*), and the sites.
- *Waiting for a person now* counts the jobs in review, manual download or
  waiting for approval.
- Select 7, 14 or 30 days.

The same figures are available on the server. The command only reads, so it is
safe while the service runs:

```powershell
.\omni-ingest.exe report autonomy --days 14
```

The report keeps one small row for each finished job for 400 days. It keeps
only the domain of the site. It never keeps a link, a file name or a
journalist.

**The assist journal.** The card **Assist journal (LLM)** («Ημερολόγιο βοηθού
(LLM)») is on **Maintenance**. It has one line for each mail where the parser
rules were not sufficient: the service asked the model, or it would ask the
model if the model was on, or the call failed. It also has a line when MCR
changed the name of a video. Use it to find the rules to make better.

- The card shows the last 30 days, the newest first. **Download CSV (90
  days)** gives all the lines of the last 90 days.
- It keeps only codes, roster surnames, keywords and one word. It never keeps
  the text, the subject or an address of a mail, a prompt or a model answer.
- The service deletes the lines that are older than 90 days.
- The two filters, **Reason** and **Result**, select the lines.

The counts at the top: the reasons, the calls, the answers about the
journalist, the most frequent words after «ΓΙΑ» (for), the name changes by
MCR, and the usual answer time (median).

| Column | Meaning |
|---|---|
| **When** | The time when the service wrote the line. |
| **Reason** | Why the service asked the model (codes below). |
| **Rules** | How the parser rules found the journalist, and the journalist that they found (empty when they found none). |
| **Call** | What the call to the model did (codes below). |
| **Model** | What the service did with the answer about the journalist, and the journalist that it took from the answer. Empty when the service did not ask about the journalist. |
| **Word after “GIA” (for)** | The word after «ΓΙΑ» that is not on the roster. |
| **ms** | The answer time of the model, in milliseconds. |
| **MCR** | How many times MCR changed the name, and the keyword before → after. |

| Reason | Meaning |
|---|---|
| Says “GIA” or “STO ONOMA” (for, in the name of), but no journalist was found | The mail says «ΓΙΑ» or «ΣΤΟ ΟΝΟΜΑ», and the rules found no journalist. |
| “GIA” (for) with a name that is not on the roster | A sender on the roster wrote «ΓΙΑ X», and the rules could not find X on the roster. |
| No group was found | Groups exist, and the rules selected none. |
| A section has no keyword | A part of the mail has no keyword. |
| The keyword of a video is not certain | The keyword of a video has a low score. |
| Keyword polish (setting) | The setting that lets the model write each keyword is on. |
| A name from the title or description of the link (setting) | The name was certain, but the link says what the video shows (`llm.names_from_links`, §5.4). |
| MCR changed the name | MCR changed the name of a video. The service did not ask the model. |
| “STO ONOMA” (in the name of), “GIA TON/TIN” (for), “ek merous” (on behalf of) or “gia logariasmo” (for) in an email from a known sender | The mail has such a phrase with a name of a different journalist on the roster, but the rules gave the sender (or the writer of a forwarded mail). The service uses the answer only if the phrase names that journalist. |

| Call | Meaning |
|---|---|
| Answered | The model answered. |
| No answer in time | The model did not answer in the time limit. |
| Not reachable | The service could not connect to the model. |
| Provider error | The provider sent an error. |
| Incorrect answer format | The answer was not in the correct format. The service did not use it. |
| Paused after an error | The model or its provider was not available less than 5 minutes before. The service did not ask (§5.4). |
| Daily call limit reached | The calls of the day are used (`llm.max_calls_per_day`, §5.4). The service did not ask. |
| The model is off | The LLM assist is off. The line shows what the service would ask. |
| Not asked | The service did not ask the model. |

| Model | Meaning |
|---|---|
| Accepted | The service used the journalist of the answer. |
| Not on the roster | The answer gave a journalist that is not on the roster. The service did not use it. |
| Does not agree with the “GIA” (for) name | The answer gave a journalist that the «ΓΙΑ» (or the «ΣΤΟ ΟΝΟΜΑ», «εκ μέρους», «για λογαριασμό») of the mail cannot mean. The service did not use it. |
| The sender | The answer gave the sender. The journalist stays the same. |
| No answer | The answer gave no journalist. |
| Incorrect format | The journalist part of the answer was not in the correct format. |
| A name not on the roster | The model found a name in the mail that is not on the roster. The open mail on the desk shows the name. Add the person to the roster if necessary (§6.3). |

### 6.1 Cookies for sites that need a login

Some sites give video only to an account that is signed in: X, Instagram,
Facebook, and YouTube when it shows "confirm you're not a bot".

CAUTION: Use a **dedicated station account**. Never use a personal account.

**From the Admin page:**

1. Sign in to the site in a private browser window.
2. Export `cookies.txt` with a cookies.txt browser extension.
3. Close the private window. Do **not** sign out first: a sign-out cancels the
   cookies.
4. Open **Admin → Sites → Cookies**.
5. Type the site (`x.com`, `youtube.com`, …).
6. Click **Choose cookies.txt…** and select the file.
7. Click **Upload**.
8. Click **Test** with a known link.

**From the command line** (you handle no file):

1. On the desktop of the server, open an Administrator prompt.
2. Run this command:

   ```powershell
   omni-ingest cookies sign-in youtube.com
   ```

3. Edge opens with its own profile. Sign in.
4. Close the window. The service keeps the cookies.

The Cookies card shows this command, ready to copy.

**From the Start menu** (no prompt):

1. Open **Start → «OmniIngest – Σύνδεση σε ιστότοπο»**. Setup adds this entry
   for all users.
2. Give administrator rights when Windows asks.
3. Select a site from the list (1 youtube.com, 2 x.com, 3 facebook.com,
   4 instagram.com), or type the domain of a different site. Enter alone
   stops.
4. Do the sign-in as above.
5. Read the result. Then press Enter. The window stays open until you press
   Enter.

The uninstall removes the entry. Setup never replaces or removes an entry that
runs a different installation, or an entry that it cannot read. `setup.log`
tells you this.

- `youtu.be` uses the `youtube.com` jar. The service keeps `twitter.com` as
  `x.com`.
- The service tests each jar again each night. It calculates the `cookies`
  health line again each day. The line shows a warning 7 days before the
  cookies expire.
- While jobs in review wait for a login to a site (no jar, an expired jar, or a
  jar that failed its test), the MCR desk counts them for each site.

YouTube cookies are optional. Most YouTube links work without them. Add them
only if LOGIN_REQUIRED occurs again and again.

### 6.2 User roles

| Role | Access |
|---|---|
| Journalist — submits links (`user`) | `/user` only |
| MCR operator — runs the queue (`open_mcr`) | `/mcr` |
| Administrator — full access (`admin`) | all pages |

### 6.3 The roster («Newsroom taxonomy»)

Each person has a Latin surname (for file names), a full name, email
addresses, aliases (Greek spellings, nicknames, cases) and groups. The parser
compares the address of the sender and the names in the mail with this list.

Export the list as `taxonomy.json` for a backup. The service makes a backup
before each delete or import.

CAUTION: `taxonomy.json` contains names and addresses of the staff. Keep it out
of shared folders and out of git.

**Surnames with two words or a hyphen.** The import accepts a surname such as
`NEA-KRITI` («Νέα Κρήτη»). A Greek or two-word surname in a file becomes this
Latin form.

- The import refuses two surnames that are different only by `-` or `_`
  (`NEA-KRITI` and `NEA_KRITI`). The two names give the same file names.
  Keep one of the two.
- File names and day folders use `_`: `01A_NEA_KRITI_FOTIA.mxf` and
  `NEA_KRITI_2026-12-10` (§2.1a).

### 6.4 Mail ignore rules

Some mail never has a video for the news: notices from a transfer service,
newsletters, alerts. A mail that matches an ignore rule makes no jobs, and the
service does not keep its attachments. The mail goes to the filter
«Αγνοημένα» on the «Εισερχόμενα» tab of the desk, in grey, with the name of
the rule. MCR can read it normally from there (User Guide §4.3).

The card is **Admin → Maintenance → Mail ignore rules**. It shows each rule:
**Name**, **Sender**, **Subject contains**, **Text contains**, **Matches**,
**Last** (the last match, or «never») and the **On** switch.

**The built-in rules.** The service has four built-in rules. They are on
after the upgrade.

| Rule | It ignores |
|---|---|
| Transfer-service notices about files we sent | Receipts from a transfer service (for example wetransfer.com) for files that the station sent: sent successfully, about to expire, your transfer was sent, the storage is full. A mail «X has sent you files» is a delivery to the station. No rule ever ignores it. |
| Ad delivery notices (DIGI8) | Notices about the delivery of advertisements to the channel. |
| Social networks and bulk mail | Pinterest and bulk newsletters from outside the station. |
| Missing-child alerts (hamogelo.gr) | The alerts of hamogelo.gr. |

- You can switch a built-in rule off and on again. You cannot edit or delete
  it.
- A built-in rule never ignores a mail from a journalist on the roster or
  from an address of the station.
- A built-in rule never ignores a mail that makes a job (a link or an
  attachment), or a mail with links that wait for MCR. The exception: links
  to the site of the same service (for example a pin in a Pinterest mail).

**Rules that a person makes.** Click **New rule**, or use the MCR button
«Αγνόηση και των επόμενων» on a mail (User Guide §4.3). A rule has:

- a sender: one address, or a domain with **Whole domain** (this includes
  its subdomains);
- a phrase of the subject, a phrase of the text, or both (optional);
- a name. If you leave it empty, the service makes one.

A mail matches when the sender and each phrase that you gave agree. Upper and
lower case and accents have no effect.

The service refuses a rule in these cases, with the reason:

- a whole-domain rule for a public mail provider (for example gmail.com), for
  the domain of the station, or for a transfer service;
- a whole-domain rule with no phrase, if more than one address of that
  domain sent mail;
- a rule for the address of a transfer service with no phrase;
- a phrase that is too general: a single word such as «βίντεο» or «video», a
  link, a site address, or less than 4 characters;
- a phrase longer than 120 characters, or a name longer than 80 characters.

A rule that a person makes ignores a mail from a journalist on the roster
only if the rule gives the exact address of that journalist.

**What a rule never does.**

- It never changes a job that exists. It applies only to new mail.
- A change to a rule does not change the mails that it already ignored. A
  deleted rule leaves its mails under «Αγνοημένα».
- «Επεξεργασία κανονικά» on the desk reads a mail with no rules.

The audit log records each new, changed, switched-off and deleted rule.

**A rule that MCR takes back.** MCR can make a rule from the desk: with the
rule window, or with «Απόρριψη και αγνόηση…» in the menu of «Απόρριψη ▾»
(User Guide §4.3). «Αναίρεση» on the desk can then delete that rule again.
The service deletes it only when all these conditions are true:

- the same user made the rule;
- it is not a built-in rule;
- nobody changed the rule after it was made;
- the rule is not older than 10 minutes.

In all other cases the service refuses, and the rule stays. Delete it here.
The mails that the rule ignored in the meantime stay in «Αγνοημένα». The
audit log records the action as «Mail rule #N '<name>' taken back».

The service does not make a rule from «Απόρριψη και αγνόηση…» for a
journalist of the roster or for an address of the station. For these
senders, MCR must use the rule window.

---

## 7. Scheduled maintenance

| Task | When (local time) | What it does |
|---|---|---|
| `mail_archive` | each day 00:30 | Moves each finished mail with no activity since before today to «Αρχειοθετημένα» on the «Εισερχόμενα» tab. A mail is finished when each of its videos is delivered, cancelled, removed, or failed and cleared by MCR, or when it has no videos; and the mail itself has no failure and no links that wait past the limit of 100 videos. It stops nothing, deletes nothing and changes no video. The database keeps all mail and jobs (§5.2). |
| `db_backup` | each day 02:30 | Backs up the database into `data\backups\omni-YYYY-MM-DD.db` while the service runs. The service checks the copy before it counts. It keeps the 7 newest copies, and one for each of the 4 weeks before them. |
| `db_check` | every 7 days, 02:45 | Integrity check of the database (`PRAGMA quick_check`). |
| `ytdl_update` | each day 03:00 | Checks, verifies and prepares a new yt-dlp. It also runs early when a platform starts to fail, with the note `early: …` (§3). |
| `adblock_update` | each day 03:30 | Updates the blocklists. It checks each list before it replaces the list in use (see *The adblock lists* below). |
| `retention` | each day 04:00 | Deletes expired archive copies, orphaned temp files, old login records, old mail text, old log files above `log.max_total_mb`, and the old database records below. |
| `watchfolder_staging` | each day 04:15 | Removes the unfinished copies of this service from the top level of the watchfolder, from the day folders of the last 14 days and from the mail folders in them (§2.1a): hidden `.<name>.mxf.tmp` and `.omni-probe-<number>.tmp` files that are 10 minutes old or more, that no program has open, and that no job of this service writes now. It never touches finished `.mxf` files or other files. If the watchfolder does not answer in 15 seconds, the task removes nothing. This is not a failure. |
| `performance_test` | each day 04:45 | Makes the speed test one time on each PC (§5.3), only between 02:00 and 06:00 and only while no job waits or runs. If a job stops the test, the task tries again the next night, for 3 nights at most. After that, use the button in **Admin → Settings → Performance**. |
| `selfcheck` | each day 05:15 | Browser check and the check links of each site. |
| `cookie_test` | each day 05:30 | Tests each cookie jar. |
| `vacuum` | every 30 days, 04:30 | Compacts the database. See *The vacuum* below. |

**The vacuum.**

- The vacuum stops new downloads before it starts.
- It waits a maximum of 5 seconds for the current jobs to end.
- If jobs still run, it does nothing. The nightly task then tries again the
  next night at 04:30.
- While the vacuum runs, no new job starts. This continues until the vacuum
  ends, also if the person who started it closes the page.
- After the vacuum, the service writes a checkpoint. Each database connection
  limits the size of the write-ahead log (WAL).

**A task that fails or does not run.** If a task fails on its last run, the
**maintenance** health line becomes amber and gives the task. This also occurs
when a task did not run for more than two times its interval (for example a
daily task that did not run for two days). The next good run clears the line.
Two failed `ytdl_update` runs in a row make the line red (§3).

**The adblock lists.** The `adblock_update` task checks each downloaded list.
It refuses a list in these conditions, and keeps the list in use:

- The download is empty.
- The download is an HTML page, not a list.
- The list has fewer rules than the minimum for that list.
- The list has less than half of the rules of the copy in use.

A list can really become smaller. The service accepts a smaller list when the
copy in use is 7 days old or more. If the task accepts no list, the run fails.
The `adblock` health line (§8) gives the age of each list and the reason for a
refusal.

**A run that a stop cut short.** The service runs the task again after it
starts, when all of these conditions are true:

- The scheduled time of the run is more than 2 hours in the past. (A younger
  run can still continue in a different service on the same database.)
- The scheduled time was less than 6 hours ago, or the next regular run is
  more than 24 hours away (the compaction, the integrity check).

If not, the task waits for its next time. The scheduler starts only after the
start-up recovery of the jobs.

**A damaged database.** The **database** line shows the last integrity check
and the last backup. It becomes red if the check finds damage.

CAUTION: The backups contain the full database, which includes accounts and
sessions. They stay in `data\`, which only the service and administrators can
read. Do not copy them to a shared folder.

To restore the newest backup:

1. Stop the service.
2. Move `data\omni.db`, and `omni.db-wal` and `omni.db-shm` if they exist, to a
   different folder.
3. Copy the newest `omni-YYYY-MM-DD.db` from `data\backups\` to
   `data\omni.db`. Do not use a `.tmp` file: it is a copy that is not complete,
   or that failed its check.
4. Start the service.

**Database records.** The `retention` task keeps these records for these
times. The times are fixed. You cannot change them.

| Records | Kept |
|---|---|
| Finished jobs (completed, failed, needs review, manual download, cancelled), with their timeline | 90 days after they finished. The service never removes a job that waits, runs or waits for approval. It also keeps a job whose held video still waits, or is approved and not yet delivered. After the decision, the job goes as all other jobs, with its held record. |
| Handled-mail records | 90 days after the mail was received. |
| Audit log | 365 days. |
| Expired sessions | Removed each day. |

- Each run that removes records adds one `retention` line to the audit log,
  with the numbers.
- The service never removes the newest audit entry.
- A purged mail record must not let an old mail in again. Thus the mail
  watcher never ingests a mail received more than 83 days ago, whatever the
  checkpoint says.

---

## 8. Health

The health lines are at `http://<pc>:8080/api/health` and on the panels.
Green = ok, amber = degraded, red = down.

After a start of the service, the panels open immediately. Each line that
waits for its start-up check is amber, with "checking… (start-up self-test
running)". The health pill of the desk shows «Έλεγχος…» (Checking). When the
check ends, the line shows its result. During this short time, **Install /
Repair** of the tools, the yt-dlp update and rollback, and the save of the
watchfolder answer
"The start-up checks are still running; try again in a minute."

| Line | Amber / red means |
|---|---|
| `mail` | The service cannot read the mailbox. Or mails wait for 15 minutes or more for a temporary mailbox error (amber, with the number of mails and the minutes, §5.2). Or the client secret expires in 30 days (amber), in 7 days or has expired (red). For the secret: make a new secret in Entra. Type it with its date in **Admin → Settings → Mailbox**. |
| `llm` | The LLM endpoint does not answer (amber). Jobs are not affected. |
| `tools` | A tool is missing (red). |
| `pinned_tools` | A tool is missing, or it is not the pinned build. Use **Admin → Maintenance → Toolchain → Install / Repair**. If the tool was missing, restart the service. |
| `encoder` | The encoder self-test failed. |
| `watchfolder` | The service cannot write to the watchfolder (red), or the watchfolder did not answer in 15 seconds. |
| `browser` | Amber: Edge/Chrome failed its test page. Red "sandboxed launch failed": the browser does not start. The browser always runs with the Chromium sandbox, which the service never switches off. Check the service account and the browser installation. Amber "no browser was free": all browsers were busy for 3 minutes. The test runs again later. The line names the browser in use. If Edge (or Chrome) does not start, the service tries the other brand one time, with its own profile, and remembers the browser that started. The line then also names this fallback. |
| `disk` | Low space (amber). Almost full: no new job starts (red). The service reads the figures every 15 seconds. A volume that does not answer for one minute (a share that hangs) shows as unknown, and does not stop jobs. |
| `queue` | Jobs wait or run for an unusually long time. |
| `selfcheck` | A daily check link failed. |
| `deno` | Red: Deno is missing. yt-dlp needs it for YouTube. Use **Admin → Maintenance → Toolchain → Install**. |
| `accounts` | `Admin` / `Admin` still works. Change it. |
| `sites` | The recent success of a site decreased. |
| `cookies` | A jar failed its test, or expires in 7 days. |
| `lockdown` | The `data` and `temp` folders are not restricted to SYSTEM, Administrators and the service account. |
| `archive` | The archive disk is low. |
| `config` | Amber: `config.json` has a key that no setting reads (usually a wrong spelling; the line gives the nearest known key, for example `watchfoldr_path` → `watchfolder_path`). Or a value is outside the range that the service reads (§5). Or the service started on the last good copy, or could not write that copy (§5). Correct the file and restart the service. |
| `maintenance` | Amber: a scheduled task failed on its last run, or did not run for more than two times its interval. The line gives the task. The next good run clears it (§7). Red: two `ytdl_update` runs in a row failed (§3). |
| `database` | Shows after the first weekly integrity check, with the last backup. Amber: the check could not run. Red: the check found damage. Restore the newest backup (§7). |
| `workers` | Amber: a job run had an internal error in the last 24 hours. Before delivery, the job goes back to the queue one time (after 30 s), then to review. During delivery, the job never goes back to the queue: it ends as delivered when its file is in the watchfolder, or it goes to review with `DELIVERY_UNCONFIRMED`. If this occurs again, send `logs\` to support. Red: the queue worker loop stopped. The service stops with an error, Windows starts it again, and the start-up recovery examines the jobs that were running. |
| `tasks` | Amber: a background task had an internal error in the last 24 hours. The line gives the task and the time. The task continues. Red: one task had 3 errors in 10 minutes. The tasks are mail polling, the scheduler, the lease reaper, the share watch, the alerts, the model check, the metrics upkeep, and the Deno and browser checks at start-up. The log has the details. If this occurs again, restart the service and send `logs\` to support. |
| `secrets` | Red: `data\secrets.bin` does not open. It was copied from a different PC, or it is damaged. The service writes no secret over it. Do the procedure in §5.6. The line becomes green at the next save in the panel, when you open the secrets card, or at a restart. |
| `adblock` | Gives the age of each blocklist and the reason for a refused download (§7). Green when the automatic update is off. Amber: the first update did not run yet, or a list is missing or more than 7 days old. Red: no list is in the cache after an update, and only the built-in ad rules apply. Then ads can be taken as the video. Run `adblock_update` with **Run now** (§7), or `omni-ingest adblock update`. |
| `egress` | Shows the egress proxy (§5.1). Red: the proxy did not start. Pages and downloads wait until it starts. Amber: the proxy did not start a short time ago, and it starts again now. If the line stays red, send `logs\` to support. |

---

## 9. Command line

Run the commands from the installation folder. On an installed service, use an
elevated prompt.

If you start an admin command in a PowerShell without administrator rights,
the command stops with this message (and the same text in Greek):
`Access to C:\OmniIngest\data is denied. Run this command in PowerShell
opened with 'Run as administrator'.` Open PowerShell with **Run as
administrator** and run the command again.

Two options apply to each command: `--config <file>` (default `config.json`)
and `--root <folder>` (the installation folder; default: the folder of
`omni-ingest.exe`, or `$OMNI_ROOT`).

| Command | What it does |
|---|---|
| `omni-ingest run [--config <file>]` | Runs in a console window, not as a service. |
| `omni-ingest install …` / `uninstall` | The commands that `Install.cmd` / `Uninstall.cmd` use (§2.5). |
| `omni-ingest service install\|start\|stop\|status\|uninstall` | Controls the Windows service. |
| `omni-ingest tray` | Shows the tray icon of the service for the signed-in user (§2.6). It needs no administrator rights. Usually the sign-in entry starts it. |
| `omni-ingest setup --answer <file> [--force]` | Applies an answer file (§2.1b) to the `config.json` of this installation, with the rules of Setup and of the panel. It refuses a watchfolder that the service cannot use, and an online `http://` LLM endpoint. A different LLM provider removes the stored LLM key. The old file stays as `config.json.prev`. The command refuses while the service runs, unless you give `--force`; then restart the service immediately. It applies no secrets. Restart the service after it. The interactive setup is the wizard on `/admin`. |
| `omni-ingest admin list-users` | Lists the accounts. |
| `omni-ingest admin reset-password <email>` | Sets a new password (it asks for it) and signs the user out. |
| `omni-ingest admin activate\|deactivate <email>` | Enables or disables an account. |
| `omni-ingest admin create-admin <username> [--force]` | Makes an administrator when nobody can sign in. It asks for the password two times. It never shows or logs the password. It refuses while an active administrator exists, unless you give `--force`. |
| `omni-ingest secrets list\|set <key>\|clear <key>` | Manages the secret store. It asks for values and never shows them. |
| `omni-ingest secrets reset` | Renames a secret store that does not open, so that you can type the secrets again. It never deletes the store. It does not touch a store that opens (§5.6). |
| `omni-ingest cookies sign-in [<domain>] [--browser edge\|chrome]` | Signs in one time and keeps the cookies of the site. Without a domain, it shows a list of sites (the Start-menu entry runs this). |
| `omni-ingest cookies list` | Lists the cookie jars (not their content). |
| `omni-ingest mail-preview [--last 10] [--hours 72] [--eml <file>] [--llm]` | Shows what the parser does with mail. It changes nothing. |
| `omni-ingest mail-ingest --eml <file>…` | Queues saved `.eml` files as if they arrived in the mailbox. |
| `omni-ingest mail-history [--last 20]` | Lists handled mail, the newest first. |
| `omni-ingest mail-reprocess --message-id <id> \| --subject <part>` | Reads a mail again at the next mail check. |
| `omni-ingest report autonomy [--days 14]` | Gives the figures of the Autonomy card as text, for the last N days (1 to 365). It only reads, so it is safe while the service runs (§6). |
| `omni-ingest browser-test <url>` | Shows what the page reader finds on a URL. |
| `omni-ingest selfcheck` | Runs the check links now. It downloads nothing. |
| `omni-ingest benchmark run [--mode extract\|full] [--targets 1-65] [--parallel 2]` | Runs the benchmark corpus. Also `benchmark list` and `benchmark report <id>`. |
| `omni-ingest adblock status\|update` | Shows or updates the blocklists. |

Two PowerShell scripts are in the `scripts\` folder of the source code, not in the release folder:

- `scripts\benchmark_corpus.ps1` starts `omni-ingest benchmark run` for the 65 corpus links and writes the report to `data\benchmarks\`.
- `scripts\soak_feed.ps1` sends test mail into a test instance and checks each MXF that it delivers (the 14-day soak test).

**Setup** (`OmniIngest-Setup.exe`, §2). You can write a switch as `/x`, `-x` or
`--x`, in upper or lower case. Without `/quiet`, Setup shows its pages and asks
for administrator rights itself. `OmniIngest-Setup.exe /?` prints this list.

| Command | What it does |
|---|---|
| `OmniIngest-Setup.exe [/dir <folder>] [/account <name>] [/no-firewall] [/answer <file>] [/quiet]` | Installs, or upgrades the installation in the folder (§2.1, §2.2, §2.4). |
| `OmniIngest-Setup.exe /change-account [/account <name>] [/quiet]` | Runs the service under a different account (`default` = the virtual account). With `/quiet`, `/account` is necessary (§2.2a). |
| `OmniIngest-Setup.exe /uninstall [/remove-data] [/dir <folder>] [/quiet]` | Removes the service and the program files. `/remove-data` also removes the configuration and the data in the installation folder. It never removes the watchfolder (§2.3). |
| `OmniIngest-Setup.exe --pack <release folder> --out <file>` | Builds a Setup that contains a release folder (`scripts\package.ps1` does this). It refuses an `--out` file that exists. |
| `OmniIngest-Setup.exe --start-tray` | Starts the tray icon of the installation in the folder of this Setup file, and does nothing else (§2.6). The sign-in entry uses it. It shows no page and asks for no rights. |
| `/lang el\|en` | The language of the pages (default: the Windows display language). |

There is no password switch. You type a password only in the Windows credential
prompt. For the exit codes, see §2.4.

---

## 10. Error codes

A stopped job has one of these codes. The desk shows a hint in Greek.

**Automatic retries.** "Auto" means that the job tries again by itself.

| Code | Retries |
|---|---|
| Most "Auto" codes | After 30 s, 2 min, 5 min and 10 min, then review. Five tries in total, approximately 17 minutes. |
| `HTTP_403` | After 30 s and 2 min (three tries). Then the checks of the page and the repair route (§5.5), or review. |
| `LOW_DISK` | After 10 minutes, three times (four tries), then review. The clip can need more space than the temp or watchfolder volume has. |
| `RATE_LIMITED` | After 2, 5, 10 and 15 minutes (five tries, approximately half an hour). |
| `LIVE_STREAM` | See the table below. |

- The service does not retry a job older than `retry.max_age_mins` (2 hours).
  The age starts when the job was queued, or at the last «Δοκιμή ξανά» of MCR.
  This limit applies to all automatic retries.
- While the disk check is red, no job starts. Jobs wait in the queue.
- While a job waits for its next try, the desk shows it as late after
  `retry.late_after_mins`. MCR's «Τώρα» runs it immediately. This counts as a
  person action on the job.
- Some jobs in review can go back to the queue by themselves: the second
  chance of §5.3 (`retry.second_chance_window_mins`). This applies to
  `LOGIN_REQUIRED` and `RATE_LIMITED` (after a cookie jar for the site is saved
  or tested good), and to `NO_STREAM_FOUND`, `VIDEO_UNRESOLVED`, `HTTP_403` and
  `UNSUPPORTED_URL` (after a new yt-dlp or Deno is kept, or the news site works
  again).

**The second route.** A job that fails with `PROBE_FAILED`, `TRANSCODE_FAILED`,
`REWRAP_FAILED` or `COMPLIANCE_FAILED` first tries a second route. This occurs
one time for each job, with no person.

- A link is downloaded again with different formats: a different video codec,
  or a file that the site gives already merged as MP4. Each has a minimum of
  720 lines.
- An attached file is used as it is.
- The service copies the file into a clean container (new timestamps). Then it
  does the usual encode, wrap and compliance check.
- The job history shows «second route», the size of the new source, and the
  result.
- If the second route does not help, the job goes to review with its first
  code.
- The service never shortens a file to make it fit. A file goes to review when
  its index gives more frames than it contains (a download that stopped
  before the end). It also goes to review when its copy is shorter than the
  file says (a clock that jumps).
- A service that stops does not use the second route.

**No second copy from an MCR action.** «Δοκιμή ξανά», «Χρήση αυτού του
συνδέσμου» and «Νέα λήψη» put a job back in the queue. The service refuses
these actions when a different job has the same link and one of these
conditions is true:

- The other job waits in the queue or runs.
- The other job was delivered in the last 24 hours, for any journalist.
- The other job is in review and its file can already be in Dalet (for
  example `DELIVERY_UNCONFIRMED`).

The desk then shows «Αυτός ο σύνδεσμος είναι ήδη η εργασία #N.». The job does
not change. Look at job #N first.

| Code | Auto | Meaning / action |
|---|---|---|
| `NETWORK` | yes | A network problem. Also used when no browser is free in time for a job. |
| `RATE_LIMITED` | yes | The platform refuses downloads for some time (the YouTube bot check, HTTP 429, "try again later"). No new run starts there for 2 minutes (§5.3, `pacing`). After the last retry, the card adds the cookie advice for the site (§6.1). The same bot check on X, Facebook or Instagram is `LOGIN_REQUIRED`. |
| `HTTP_403` | yes | The source refused. Try later, or use a different link. |
| `EXTRACT_TIMEOUT`, `DOWNLOAD_TIMEOUT` | yes | The download timed out. No data arrived for 10 minutes (no progress and no growth of the download files), or the download still ran after 4 hours. |
| `DELIVERY_FAILED`, `DELIVER_TIMEOUT` | yes | The service could not write to the watchfolder. Check the share and the rights of the service account. |
| `LOW_DISK` | yes | The disk was full during the download, the encode or the wrap (or the space is not sufficient for the clip). Make disk space free. |
| `LIVE_STREAM` | yes | The stream is still live, or a premiere has not started. The service checks it again 10, 30, 60 and 120 minutes after the first try found it live. The checks stop at the age limit (`retry.max_age_mins`, from when the job was queued). Then the job goes to review. While it waits, the late strip shows it as «Ζωντανή μετάδοση· επόμενος έλεγχος HH:MM». |
| `LOGIN_REQUIRED` | no | The site wants a login. Add cookies (§6.1). |
| `GEO_BLOCKED` | no | Not available from Greece. |
| `PRIVATE_OR_REMOVED` | no | Ask for a different link. |
| `PAGE_NOT_FOUND` | no | 404. Check the link. |
| `UNSUPPORTED_URL` | no | Not recognised. Try a direct video link. |
| `NO_STREAM_FOUND`, `NO_VIDEO_ON_PAGE` | no | No video on the page. |
| `VIDEO_UNRESOLVED` | no | A video is on the page, but the service could not get it. Download it manually. |
| `DRM_PROTECTED` | no | Copy-protected. Get the file from the source. |
| `LONG_VIDEO` | no | Not an error. The video is longer than `clip.ask_over_mins` and waits until MCR selects the whole video or a piece (User Guide, §4.4). The service keeps the original for 3 days (§4). |
| `SITE_CHECK` | no | The site shows a check for human visitors in place of the article. The service does not try to pass this check. The public WordPress interface of the site gave no video. MCR opens the article and sends the link of the video itself. |
| `SOURCE_TOO_LONG` | no | The source is longer than 3 hours, and MCR is not asked: `clip.ask_over_mins` is 0, or a repair found the video. The service refuses it immediately after the probe, before the encode. There is no second route, and the service does not look for a different video on the page. The desk shows «Το βίντεο διαρκεί πάνω από 3 ώρες. Κόψτε το σε μικρότερα κομμάτια και στείλτε τα ξανά.» Ask for the video in parts that are shorter than 3 hours. |
| `MANUAL_DOWNLOAD` | no | A file-transfer link that a person must get (WeTransfer, MyAirBridge, TransferNow, Filemail, MEGA, or a shared folder). Download it manually and mark it done. The service downloads one-file shares on Dropbox, Google Drive, OneDrive and SharePoint directly, with no account. Or an attached video that the service could not download from the mail: save it from the mail. |
| `PROBE_FAILED` | no | The downloaded file is not readable, or is not an accepted video container. Accepted: MP4/MOV/3GP, MKV/WebM, MPEG-TS, MPEG-PS, AVI, WMV, FLV, MXF, DV, GXF, Ogg, raw H.264/HEVC/MPEG video and still images. The service always refuses playlists (HLS, DASH, concat) and scripts (AviSynth, VapourSynth). |
| `TRANSCODE_FAILED`, `TRANSCODE_TIMEOUT` | no | The encode failed, or took longer than six times the length of the clip (minimum 10 minutes, maximum 3 hours). If the service cannot read the length, it calculates the length from the size at 1 MB for each second. A loudness measurement (EBU R128) that fails, stops at its time limit or gives no result is also `TRANSCODE_FAILED`. Its time limit is two times the length of the clip (minimum 60 seconds, maximum 6 hours). The service never delivers such a clip without loudness correction. Only a clip with silent sound, or sound too short to measure, continues without correction. `TRANSCODE_FAILED` uses the second route (above) one time, then goes to review. Report it if it occurs again. |
| `REWRAP_FAILED`, `REWRAP_TIMEOUT` | no | The MXF wrap failed, or took longer than the file size allows (2 minutes plus 1 second for each 20 MB, minimum 10 minutes). Report it if it occurs again. |
| `COMPLIANCE_FAILED` | no | The result is not to broadcast specification. The service did **not deliver** it. |
| `LEASE_EXPIRED` | no | A crash or a restart interrupted the job. The job has no tries left, or it is older than `retry.max_age_mins`. The service does not run it again automatically. |
| `REJECTED_BY_MCR` | no | MCR rejected a repaired video. |
| `APPROVAL_EXPIRED` | no | Not approved in 24 h of open MCR desk time. The service deleted the held file. |
| `HELD_FILE_CHANGED` | no | The held file changed. The service did not deliver it. |
| `REPAIR_EXHAUSTED` | no | Repair used all its time or tries. |
| `NON_PUBLIC_ADDRESS` | no | The link, or a stream behind it, is an internal address. The service did not download it (see `egress_allow_networks`). |
| `DELIVERY_UNCONFIRMED` | no | A delivery stopped before the end, and the service cannot confirm that the file arrived. The service never runs the job again by itself. Look in Dalet for the file name of the job (on the card or in the job history). If the file is there, click «Ολοκληρώθηκε». If it is not there, click «Δοκιμή ξανά» (§11.1). |
| `PIPELINE_FAILED` | no | An unexpected error. See the job history. |

---

## 11. Troubleshooting

| Symptom | Check |
|---|---|
| The panel does not open | The service runs (`omni-ingest service status`). The firewall. The port. See also *The panels do not open* below. |
| No administrator can sign in | See *A forgotten administrator password* below. |
| The tray icon is grey | The service is stopped. Click «Εκκίνηση υπηρεσίας» on the icon, or run `omni-ingest service start`. Then find the reason in the Event Log and in `logs\`. |
| A command of the tray icon says that your account does not have the right | Run Setup again (§2.2). It gives the signed-in users the right again (§2.6). |
| An admin command says *Access to … is denied* | Open PowerShell with **Run as administrator** and run the command again (§9). |
| The `adblock` line refuses a list | The line gives the reason (§7). The service keeps the list in use. If a list really became smaller, the service accepts it when the copy in use is 7 days old. |
| The `egress` line is red | The egress proxy did not start. Jobs wait. Restart the service. If the line stays red, send `logs\` to support. |
| No mail arrives | The `mail` health line. **Admin → Settings → Mailbox → Test mailbox**. The client secret has not expired in Entra ID. |
| YouTube LOGIN_REQUIRED | Update yt-dlp (**Download engine**). If it continues, add `youtube.com` cookies. |
| X / Instagram posts fail | Upload the cookies of that site and click **Test**. |
| Wrong video from a news site | Use **Test URL** on the article. Report the article link. |
| Files do not show in Dalet | The `watchfolder` health line. For a share, the service must run as an account with write rights on the share (§2.2a), or the computer account must have access to the share. |
| All jobs wait | The `disk` health line. No new jobs start below 5 GB. |
| The desk shows videos under «Καθυστερούν» | Read the reason on each row. «Περιμένει τον φάκελο παράδοσης»: the watchfolder does not answer (§11.1, `watchfolder` health line). «Νέα προσπάθεια στις …»: an automatic retry, with the hint of the code (§10). «Ζωντανή μετάδοση· επόμενος έλεγχος …»: a stream that is still live (`LIVE_STREAM`). Many YouTube rows with «Ο ιστότοπος περιορίζει προσωρινά τις λήψεις»: `RATE_LIMITED`; see `pacing` (§5.3) and cookies (§6.1). |
| Windows shows *Windows protected your PC* when Setup starts | The file has no code signature. Check its `.sha256`. Then click **More info** → **Run anyway** (§2.1). |
| Setup shows **Setup cannot continue** | A refusal. Setup changed nothing. Find the message in §2.1c. |
| Setup shows **Setup cannot use this account:** | The reason follows (§2.1c). Correct the account or the password on the same page. |
| Setup shows **Setup could not complete the work** | The page gives `setup.log` in the installation folder. The service log is in `logs\`. |
| Setup shows `Another Setup is working on this installation. Wait for it to finish.` | A different Setup works on the same installation. Wait until it ends. Then run Setup again. |
| Setup shows **Setup put the previous state back** | The new version or the new account did not start. The previous state runs (exit code 7). `setup.log` and `logs\` give the reason. |
| Setup shows **Setup could not put back all of the previous state** | The message gives the current state. Do the actions that it gives. Then run Setup again. |
| Setup says that the file is damaged (exit code 4) | Copy it again and check its `.sha256`. |
| Setup ends with *Could not remove Setup's work folder … delete it by hand.* | Delete the folder that it names under `C:\ProgramData`. |

**A forgotten administrator password.** Do these steps on the server, in
PowerShell opened with **Run as administrator**, in the installation folder:

1. Run `omni-ingest admin list-users`. Find the sign-in name of an
   administrator.
2. Run `omni-ingest admin reset-password <login>`. Type the new password
   when the command asks for it. If the account is disabled, run `omni-ingest
   admin activate <login>`.
3. If there is no administrator account, run `omni-ingest admin create-admin
   <username>`.

NOTE: If you activate the first-run account `admin` and it still has its
default password, the setup wizard opens again at the next sign-in. Select
«Αλλαγή κωδικού» there, and type a new password.

**Logs.** The service log is `logs\omni-ingest.YYYY-MM-DD.log`. Setup writes
to `setup.log` in the installation folder. A refusal or a cancel changes
nothing and writes nothing. After an uninstall with the data, there is no
`setup.log`. The step-by-step history of each job is also on its card, under
«Τεχνικές λεπτομέρειες».

**The service does not start, or stops by itself.**

1. Open Event Viewer → Windows Logs → Application.
2. Find an Error from **OmniIngestService**. It gives the reason, for example a
   `config.json` that the service cannot read, or a `temp` or `bin` folder that
   it cannot make (the entry names the folder).
3. Read the full detail in `logs\`.
4. Correct the cause.

Windows starts the service again by itself: after 1 minute, again after 1
minute, then every 5 minutes, until the cause is corrected. Windows resets this
count after 24 hours without a failure. A Stop by an administrator, an upgrade
or the restart from the panel never causes such an automatic start.

A watchfolder share that does not answer at start does not stop the service
(§11.1).

You can run Setup while the service is in that restart cycle. While Setup
works, the service does not start (an Information event tells you this).
Windows continues to try, and Setup starts the service when it is done.

**Windows restarts and shutdowns.** A Windows restart or shutdown (also from
Windows Update) stops the service with the same graceful stop as a Stop.
Windows waits up to 60 seconds for the service. Thus videos that the service
copies into the watchfolder finish first. During a copy, a restart can take up
to one minute longer.

**A Stop during start-up.** The start-up checks can take one or two minutes when
the watchfolder share does not answer. Each check of the share has a limit of
15 seconds. A Stop that arrives during start-up applies immediately. The
service recovers the jobs that ran at the last stop when it starts again.

**Programs that the service starts end with it.** When the service process
ends, Windows ends the headless Edge/Chrome, yt-dlp and ffmpeg. This also
occurs after a crash or a forced stop. Thus no browser stays open in the
background. The only exception is the helper of the panel restart, which starts
the service again.

**The panels do not open but the service runs.** The port of the panels can be
in use by a different program, or the HTTPS certificate can be not readable.

- The service continues to receive mail and to deliver videos.
- It tries to start the panels again by itself: after 5 seconds first, then a
  maximum of every 5 minutes. It never uses plain HTTP when the certificate
  does not open.
- After one minute without panels, it writes an Error from
  **OmniIngestService** to the Event Log. The Error gives the cause.
- When the panels are available again, it writes an Information entry.
- Videos that wait for approval continue to wait until the panels open.

**Rollback.** The installer keeps the previous release. The pre-migration
database backup is in `data\backups\`. A restored backup needs the older
program that agrees with it, because the database schema only moves forward.

### 11.1 When the watchfolder share is down

- A finished video that the service cannot write to the watchfolder waits on
  this computer. The service delivers it when the share answers again,
  however long that takes.
- The service does not download or encode it again, with two exceptions. A
  waiting video whose saved file changed or is missing is downloaded and
  encoded again from its link. A job that the service recovered after a
  restart and that must still deliver is also downloaded and encoded again.
- If the service cannot read the saved file of a waiting video for 2 hours,
  the video goes to review with `PIPELINE_FAILED`.
- The `watchfolder` health line is red while the share does not answer.
- A watchfolder name check that does not answer in 15 seconds counts as a
  share that does not answer. The video then waits. The service never selects
  a file name that it could not check.
- A share that is down when the service starts does not stop the service. The
  service starts, the `watchfolder` health line is red, and finished videos
  wait as above.
- A video whose delivery stopped (a restart, a crash or an error during the
  copy), and whose arrival the service cannot confirm, goes to review with
  `DELIVERY_UNCONFIRMED`. The service never puts it back in the queue by
  itself, because Dalet can have the file already.

CAUTION: Before you act on a `DELIVERY_UNCONFIRMED` video, check in Dalet if
the file is already there. A retry of a delivered video puts a second copy on
air.

1. Get the file name of the job, from the card or the job history (for example
   `03_PAPADAKI_FOTIA.mxf`).
2. Look for that file name in Dalet.
3. If the file is there, click «Ολοκληρώθηκε».
4. If the file is not there, click «Δοκιμή ξανά».

You cannot rename a waiting video.

---

## Glossary (EN ↔ EL)

This guide uses these terms with one meaning each.

| English | Ελληνικά | Meaning |
|---|---|---|
| job | εργασία | One link or file that the service processes into one MXF file. |
| video | βίντεο | The clip that a job downloads, encodes and delivers. |
| mail | μήνυμα (email) | One email in the ingest mailbox. |
| mailbox | γραμματοκιβώτιο | The Microsoft 365 mailbox that the service reads. |
| mail check | έλεγχος αλληλογραφίας | One read of the mailbox. |
| watchfolder | watchfolder | The Dalet folder that receives the MXF files. |
| share | κοινόχρηστος φάκελος | A network folder (`\\server\share`). |
| deliver, delivery | παραδίδω, παράδοση | The atomic copy of the MXF file into the watchfolder. |
| desk (MCR desk) | πάγκος MCR | The page `/mcr` that MCR uses. |
| MCR | MCR | The operators of the master control room. |
| queue | ουρά | The jobs that wait to start. |
| review | έλεγχος («Χρειάζεται έλεγχο») | The status of a job that waits for a person to decide. |
| held, held video | σε αναμονή έγκρισης («Για έγκριση») | A repaired video that waits for MCR approval. |
| approval | έγκριση | The MCR decision that lets a held video go to Dalet. |
| manual download | χειροκίνητη λήψη | A job that a person must download (`MANUAL_DOWNLOAD`). |
| locker (file locker) | υπηρεσία μεταφοράς αρχείων | A file-transfer site (WeTransfer and similar). |
| late strip | λωρίδα «Καθυστερούν» | The desk area for late jobs. |
| second chance | δεύτερη ευκαιρία | The automatic return of a job in review to the queue. |
| second route | δεύτερη διαδρομή | The automatic second try after a probe, encode, wrap or compliance failure. |
| repair route | διαδρομή επιδιόρθωσης | The self-healing extraction of §5.5. |
| recipe | συνταγή | A learned extraction method for a site. |
| service | υπηρεσία | The Windows service **OmniIngestService** (`omni-ingest.exe`). |
| service account | λογαριασμός της υπηρεσίας | The Windows account that the service runs as. |
| Setup | Setup (πρόγραμμα εγκατάστασης) | `OmniIngest-Setup.exe`. |
| setup wizard | οδηγός ρύθμισης | The first-setup screens on `/admin`. |
| installation folder | φάκελος εγκατάστασης | The folder of `omni-ingest.exe` (default `C:\OmniIngest`). |
| answer file | αρχείο απαντήσεων | `omni-answers.json`. |
| health line | γραμμή υγείας | One line of the health check (green, amber, red). |
| amber | πορτοκαλί | Degraded. |
| graceful stop | ομαλή διακοπή | A stop that lets deliveries finish first. |
| restart | επανεκκίνηση | A stop and a new start of the service. |
| secret store | αποθήκη μυστικών | `data\secrets.bin`. |
| last good copy | τελευταίο καλό αντίγραφο | `data\backups\config\config.json.last-good`. |
| log | αρχείο καταγραφής | The files in `logs\`. |
| audit log | ημερολόγιο ελέγχου | The record of who did what. |
| Event Log | Event Log | The Windows Application log. |
| archive | αρχείο πηγών | The downloaded sources in `archive\`. |
| roster | κατάλογος | The list of journalists («Newsroom taxonomy»). |
| browser | φυλλομετρητής | Edge or Chrome. |
| pinned build | κλειδωμένη έκδοση | The exact tool build, checked by SHA-256. |
| cookie jar | cookie jar | The stored cookies of one site. |
| vacuum | συμπίεση (vacuum) | The compaction of the database. |
| scheduled task | εργασία συντήρησης | One nightly task of §7 (not a download job). |
| staging file | αρχείο προετοιμασίας | The hidden `.<name>.mxf.tmp` file that the service writes before the final rename. |
| loudness measurement | μέτρηση έντασης ήχου | The first pass of the EBU R128 loudness correction. |
| twin | δίδυμη εργασία | A different job with the same link. |
| tray icon | εικονίδιο ειδοποιήσεων | The icon of the service in the notification area of the server (§2.6). |
| day folder | υποφάκελος ημέρας | The subfolder `<JOURNALIST>_<YYYY-MM-DD>` in the watchfolder (§2.1a). |
| mail folder | υποφάκελος email | The subfolder `<NN>_<SUBJECT>` of one mail in a day folder (§2.1a). |
| ignore rule | κανόνας αγνόησης | A rule that stops a mail before it makes jobs. The mail goes to «Αγνοημένα» (§6.4). |
| egress proxy | proxy εξόδου | The local proxy that checks each connection of a job to a mailed link (§5.1). |
