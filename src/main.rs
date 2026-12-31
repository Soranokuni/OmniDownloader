use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Semaphore};
use tracing::{error, info, warn};

use omni_broadcast::pipeline::BroadcastEngine;
use omni_browser::sniffer::StreamSniffer;
use omni_core::config::AppConfig;
use omni_core::paths::AppPaths;
use omni_core::dependencies::DependencyManager;
use omni_core::models::{JobStage, JobStatus};
use omni_core::repository::Repository;
use omni_core::secrets::SecretStore;
use omni_core::health::HealthState;
use omni_core::logging::{LogGuard, Redactions};
use omni_core::task_faults::{guarded, TaskFaults};
use omni_core::update_gate::UpdateGate;
use omni_email::watcher::EmailWatcher;
use omni_web::server::WebServer;
use omni_web::state::AppState;

mod alerts;
mod benchmark;
mod canary;
mod cookies_cli;
#[cfg(debug_assertions)]
mod dev_seed_load;
mod early_update;
mod egress;
mod nightly_rung;
mod panics;
mod repair;
mod report_cli;
mod selfcheck;
mod site_memory;
mod social;
mod tool_heal;
mod tray;
mod worker;

use selfcheck::UpdateVerdict;
#[cfg(debug_assertions)]
use worker::finish_held;
use worker::{run_job, wait_for_deliveries, LEASE_REAP_INTERVAL, LEASE_SECS, SHUTDOWN_DELIVERY_BUDGET};

// A panic in a job is caught and the job's lease released (P11.8); with
// `panic = "abort"` it would end the whole service instead (P14.4).
#[cfg(panic = "abort")]
compile_error!("omni-ingest must be built with panic = \"unwind\" (see [profile.release] in Cargo.toml)");

#[derive(Parser)]
#[command(name = "omni-ingest")]
#[command(author = "Alex Fountas")]
// "omni-ingest 1.0.0 (abc1234)": the crate version and the commit (P14.4);
// scripts\package.ps1 reads the version from this line.
#[command(version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("OMNI_GIT_SHA"), ")"))]
#[command(about = "Unified Broadcast-Grade Media Ingest Engine & Windows Service")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(short, long, default_value = "config.json", global = true)]
    config: String,

    /// Install directory to resolve relative paths against.
    ///
    /// Defaults to the directory holding omni-ingest.exe (or `$OMNI_ROOT`).
    /// Never the process working directory: under the Windows SCM that is
    /// `C:\Windows\System32` (plan P0.1, defect W-10).
    #[arg(long, global = true)]
    root: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the ingest daemon in console/interactive mode
    Run,
    /// Run as Windows Service entry point (invoked by Windows SCM)
    RunService,
    /// Apply an answer file (Admin → Setup → Download answer file) to this
    /// installation's config.json. The interactive setup is the wizard on /admin.
    Setup {
        /// The answer file (omni-answers.json)
        #[arg(long)]
        answer: std::path::PathBuf,
        /// Apply it although the service is running (it must then be restarted at once)
        #[arg(long)]
        force: bool,
    },
    /// Install (or upgrade) from this release folder: copy to the install
    /// directory, register and start the Windows service, check it answers
    Install {
        /// Install directory
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// Dalet watchfolder (asked on a new installation when not given)
        #[arg(long)]
        watchfolder: Option<String>,
        /// Web panel port
        #[arg(long)]
        port: Option<u16>,
        /// Run the service as this account (a domain account for a network
        /// watchfolder); `NT SERVICE\OmniIngestService` when not given,
        /// `LocalSystem` to opt out. An upgrade keeps the installed account
        #[arg(long)]
        account: Option<String>,
        /// Ask nothing; take the defaults
        #[arg(long)]
        yes: bool,
        /// Leave the Windows firewall alone
        #[arg(long)]
        no_firewall: bool,
        /// Bring the configuration, database, secrets and seeds of an older
        /// installation (or a dev checkout) on this PC into the new one
        #[arg(long)]
        import: Option<std::path::PathBuf>,
    },
    /// Remove the Windows service and its firewall rule; files stay
    Uninstall {
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// The notification-area icon: shows the service's state, starts, stops
    /// and restarts it (Setup starts it at every sign-in; no admin rights)
    Tray,
    /// Manage the Windows Service (install, uninstall, start, stop, status)
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Check the browser and every self-check link now, and print the
    /// results (the same check that runs every morning; nothing is downloaded)
    Selfcheck,
    /// Run the stored 65-link benchmark, list its runs, or print a report
    Benchmark {
        #[command(subcommand)]
        action: benchmark::BenchAction,
    },
    /// Cookie jars for login-walled sites: sign in at this PC's desktop
    /// (YouTube, X, Facebook, Instagram), or list the stored jars
    Cookies {
        #[command(subcommand)]
        action: cookies_cli::CookiesAction,
    },
    /// Test headless browser stream sniffing on a target URL
    BrowserTest {
        /// URL to navigate and extract video stream from
        url: String,
    },
    /// Manage and update HaGeZi & Greek adblock filter lists
    Adblock {
        #[command(subcommand)]
        action: AdblockAction,
    },
    /// Show what the parser would do with recent mail, without queueing
    /// anything or touching the mailbox (read-only)
    MailPreview {
        /// How many of the most recently changed Inbox messages to show
        #[arg(long, default_value_t = 10)]
        last: usize,
        /// Look this many hours back
        #[arg(long, default_value_t = 72)]
        hours: i64,
        /// Parse these .eml files instead of reading the mailbox
        #[arg(long)]
        eml: Vec<std::path::PathBuf>,
        /// Also ask the LLM assist, as the daemon would
        #[arg(long)]
        llm: bool,
    },
    /// Queue saved .eml files as if they had arrived in the mailbox: parsed,
    /// queued, attachments saved, the mail kept for the MCR mail view. A file
    /// already handled is skipped. The running daemon downloads the jobs.
    MailIngest {
        /// The .eml files
        #[arg(long, required = true)]
        eml: Vec<std::path::PathBuf>,
    },
    /// Reports from the database the daemon writes (read only; safe while it runs)
    Report {
        #[command(subcommand)]
        what: report_cli::ReportKind,
    },
    /// The mail the daemon has handled, newest first
    MailHistory {
        #[arg(long, default_value_t = 20)]
        last: i64,
    },
    /// Have the running daemon read a handled mail again on its next poll;
    /// name it by Message-ID or by a part of its subject
    MailReprocess {
        #[arg(long)]
        message_id: Option<String>,
        #[arg(long)]
        subject: Option<String>,
    },
    /// Account recovery on this machine: list accounts, reset a password
    Admin {
        #[command(subcommand)]
        action: AdminAction,
    },
    /// Manage credentials in the encrypted secret store
    Secrets {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Development only (debug builds): make a real held video from a local
    /// file, so the MCR desk's «Για έγκριση» can be seen. Use a dev config.
    #[cfg(debug_assertions)]
    DevHold {
        /// The video (or audio) file to hold; it is copied, never moved
        #[arg(long)]
        file: std::path::PathBuf,
        /// File name without `.mxf` (default `1_{JOURNALIST}_DEVHOLD`)
        #[arg(long)]
        slug: Option<String>,
        /// Journalist surname for the job
        #[arg(long)]
        journalist: Option<String>,
        /// A picture to show as the article's image on the card, next to the
        /// closest frame of the preview (also records a held repair attempt)
        #[arg(long)]
        article_image: Option<std::path::PathBuf>,
        /// Record a held repair attempt with a fixed, invented checklist and two
        /// more verified candidates (the card then offers «Επόμενη επιλογή (2)»)
        #[arg(long)]
        checks: bool,
    },
    /// Development only (debug builds): add one invented overnight self-heal
    /// report, so the desk's morning line and the admin «Self-heal» card can be
    /// seen. Use a dev config.
    #[cfg(debug_assertions)]
    DevSelfhealReport {
        /// The site (default `news.dev-selfheal.example`)
        #[arg(long, default_value = "news.dev-selfheal.example")]
        domain: String,
        /// found | nothing | skipped | outage
        #[arg(long, default_value = "found")]
        outcome: String,
        /// shipped | admin | llm
        #[arg(long, default_value = "admin")]
        origin: String,
        /// Canary pages the recipe worked on
        #[arg(long, default_value_t = 2)]
        pages: usize,
        /// Hours ago the run happened
        #[arg(long, default_value_t = 1)]
        hours_ago: i64,
    },
    /// Debug builds only: invented sites, canaries, recipes and repair attempts,
    /// so the admin's Sites, Recipes and Repair-report cards can be seen. Use a
    /// dev config (refused on the install's own config and database).
    #[cfg(debug_assertions)]
    DevSeedRepair,
    /// Debug builds only: fill a throwaway database with production-sized mail
    /// and jobs, then time the desk's queries. Refused on the install's own
    /// config and database.
    #[cfg(debug_assertions)]
    DevSeedLoad {
        /// Mail rate: 45 mails a day times this
        #[arg(long, default_value_t = 1)]
        scale: u32,
        /// Days of mail and jobs
        #[arg(long, default_value_t = 90)]
        days: u32,
        /// Only print the report of the database as it is
        #[arg(long)]
        report_only: bool,
    },
}

#[derive(Subcommand)]
enum AdminAction {
    /// List every account's sign-in address, role and whether it is active
    ListUsers,
    /// Set a new password for an account (prompted, never on the command
    /// line) and end all of its sessions
    ResetPassword { email: String },
    /// Create an administrator when none can sign in (the password is prompted
    /// twice, never on the command line). Refused while an active administrator
    /// exists, unless --force
    CreateAdmin {
        username: String,
        #[arg(long)]
        force: bool,
    },
    /// Sign an account out and refuse its sign-in until reactivated
    Deactivate { email: String },
    /// Let a deactivated account sign in again
    Activate { email: String },
}

#[derive(Subcommand)]
enum SecretAction {
    /// Show which secrets are set (values are never printed)
    List,
    /// Set a secret; the value is prompted for, never taken from the command
    /// line, so it cannot leak through shell history or the process list
    Set { key: String },
    /// Remove a secret
    Clear { key: String },
    /// Set aside a secret store that cannot be opened (renamed beside it, never
    /// deleted), so the secrets can be entered again. Stop the service first
    Reset,
}

#[derive(Subcommand)]
enum AdblockAction {
    /// Update HaGeZi and Greek AdBlock filter lists from upstream repositories
    Update,
    /// Display current active rules and domain statistics
    Status,
}

#[derive(Subcommand)]
enum ServiceAction {
    Install {
        /// Account the service runs as, e.g. `DOMAIN\svc_omni` (the password is
        /// prompted for). Omit for the virtual account `NT SERVICE\OmniIngestService`;
        /// `LocalSystem` to opt out. Both authenticate to an SMB share as the
        /// computer account (defect W-13): the installer warns when the
        /// watchfolder is one.
        #[arg(long)]
        account: Option<String>,
    },
    Uninstall,
    Start,
    Stop,
    Status,
    /// Started by the service itself for the admin panel's restart (P13.2): wait
    /// until the service has stopped, then start it again.
    #[command(hide = true)]
    RestartSelf,
}

/// The admin panel's service restart (P13.2): a detached `service restart-self`
/// helper (the one process not started through `process::run`, see
/// `omni_core::process::spawn_detached`), then a stop through the SCM, which
/// runs the graceful stop of P2.15.
struct ServiceRestart {
    exe: PathBuf,
}

impl omni_web::admin_delivery::ServiceRestarter for ServiceRestart {
    fn begin(&self) -> std::result::Result<(), String> {
        omni_core::process::spawn_detached(&self.exe, &RESTART_SELF_ARGS).map(|_| ()).map_err(|e| format!("{e:#}"))
    }
    fn stop(&self) -> std::result::Result<(), String> {
        omni_service::stop_service().map_err(|e| format!("{e:#}"))
    }
}

/// The helper's command line after the executable.
const RESTART_SELF_ARGS: [&str; 2] = ["service", "restart-self"];

/// How long `service restart-self` waits for the service to stop (P13.2). The
/// stop waits for deliveries already copying (P2.15), which are short.
const RESTART_SELF_WAIT: Duration = Duration::from_secs(180);

/// `omni-ingest service restart-self` (P13.2): start the service again once it
/// has stopped. A failure goes to the Event Log and the audit log, where an
/// administrator looks when the panel does not come back.
fn restart_self(paths: &AppPaths) -> Result<()> {
    let Err(e) = omni_service::start_service_after_stop(RESTART_SELF_WAIT) else {
        return Ok(());
    };
    let line = format!("The restart asked for in the admin panel did not start the service again: {e:#}. Start it with `omni-ingest service start` or in Services.");
    omni_service::eventlog::report(omni_service::eventlog::EventLevel::Error, &line);
    if let Ok(config) = AppConfig::load_from_file(&paths.config) {
        if let Ok(repo) = Repository::new(paths.resolve(&config.database_path)) {
            let _ = repo.log_audit("ERROR", "SYSTEM", &line);
        }
    }
    Err(e)
}

/// Set up logging for whichever subcommand is running.
///
/// The daemon writes rotated files; `run` additionally writes the console,
/// because a human is watching it. `run-service` does not, because the SCM
/// discards stdout — which is exactly how the previous build managed to throw
/// away every diagnostic it produced in the newsroom.
///
/// The short-lived subcommands get console-only logging: they should not open,
/// rotate or prune the file the running service owns.
fn init_logging(cli: &Cli, paths: &AppPaths) -> Result<Option<LogGuard>> {
    let daemon_mode = matches!(
        cli.command,
        None | Some(Commands::Run) | Some(Commands::RunService)
    );
    if !daemon_mode {
        omni_core::logging::init_console_only("info,chromiumoxide=off");
        return Ok(None);
    }

    // Read the log settings straight from the file: this runs before the
    // daemon's own config load, and a config that fails to parse should still
    // produce a log saying so.
    let config = AppConfig::load_from_file(&paths.config).unwrap_or_default();
    let console = !matches!(cli.command, Some(Commands::RunService));

    // Seed the redaction set from the secret store before the first line is
    // written, so nothing can be logged in the window before it is populated.
    let store = SecretStore::new(paths.resolve("data/secrets.bin"));
    let mut values = store.all_values();
    // A secret supplied through the environment (plan P4.9) is redacted too.
    values.extend(
        omni_core::config::env_vars::SECRETS
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
    );
    let redactions = Redactions::new(values);

    let guard = omni_core::logging::init(&paths.logs, &config.log, console, redactions)?;
    // RUST_LOG replaces the configured filter, chromiumoxide=off included (P17.25).
    if let Some(note) = omni_core::logging::env_filter_note(std::env::var("RUST_LOG").ok().as_deref(), &config.log.filter) {
        tracing::warn!("{note}");
    }
    Ok(Some(guard))
}

/// `omni-ingest mail-preview` (plan P4.16): parse recent mail, or .eml
/// files, and print what would be queued. Reads the mailbox, the roster and
/// `processed_mail`; writes nothing, marks nothing.
async fn mail_preview(
    paths: &AppPaths,
    last: usize,
    hours: i64,
    eml: Vec<std::path::PathBuf>,
    llm: bool,
) -> Result<()> {
    use omni_email::source::MailSource;

    let mut config = AppConfig::load_from_file(&paths.config)
        .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
    config.adopt_secrets(&SecretStore::new(paths.resolve("data/secrets.bin")))?;
    config.apply_env_overrides(|name| std::env::var(name).ok());
    let repo = Repository::new(paths.resolve(&config.database_path))?;
    let roster = repo.list_journalists()?;
    let groups = repo.list_groups()?;
    if roster.is_empty() {
        println!("! The journalist roster is empty: every mail will resolve to MCR.");
    }

    let mails: Vec<omni_email::InboundMail> = if !eml.is_empty() {
        let mut v = Vec::new();
        for path in &eml {
            let raw = std::fs::read(path).with_context(|| format!("Cannot read {path:?}"))?;
            v.push(omni_email::InboundMail::from_rfc822(&path.display().to_string(), &raw)?);
        }
        v
    } else {
        let source = omni_email::graph::GraphMailSource::new(config.graph.clone());
        if !source.is_configured() {
            anyhow::bail!("The Graph mailbox is not configured (tenant id, client id, mailbox, client secret).");
        }
        let since = chrono::Utc::now() - chrono::Duration::hours(hours.max(1));
        let mut headers = source.list_changed(since, 5000).await?;
        headers.sort_by_key(|h| std::cmp::Reverse(h.modified_at));
        headers.truncate(last.max(1));
        println!(
            "{} message(s) changed in the last {hours} h in {}; showing the newest {}.",
            headers.len(),
            config.graph.mailbox,
            headers.len()
        );
        let mut v = Vec::new();
        for h in headers {
            match source.fetch_mail(&h.id).await {
                Ok(m) => v.push(m),
                Err(e) => println!("! '{}': could not be read: {e:#}", h.subject),
            }
        }
        v
    };

    let assist = llm.then(|| {
        omni_email::assist::Assist::new(&config.llm.endpoint, &config.llm.model, config.llm.clone())
    });
    for mail in &mails {
        let parsed = omni_email::assist::interpret(mail, &roster, &groups, &config.parser, assist.as_ref()).await;
        let seen = repo
            .get_processed_mail(&omni_email::watcher::mail_key(mail))?
            .map(|p| p.outcome);
        print!("{}", omni_email::preview::render(mail, &parsed, seen.as_deref()));
    }
    println!("
Nothing was queued and the mailbox was not changed.");
    Ok(())
}

/// `omni-ingest mail-ingest --eml …` (plan P7.9): saved mail through the
/// watcher's own path into the configured database. Reads no mailbox.
/// `dev-hold` makes jobs and files: it must never touch the live installation.
/// Refused unless `--config` was given and neither the config nor the database
/// is the install root's own.
#[cfg(debug_assertions)]
fn dev_hold_guard(paths: &AppPaths, config_given: bool, db: &std::path::Path) -> Result<()> {
    let same = |a: &std::path::Path, b: &std::path::Path| {
        let key = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
        key(a) == key(b)
    };
    anyhow::ensure!(config_given, "dev-hold needs an explicit --config pointing at a throwaway dev config");
    anyhow::ensure!(
        !same(&paths.config, &paths.root.join("config.json")),
        "dev-hold refuses the install's own config.json; use a dev config"
    );
    anyhow::ensure!(
        !same(db, &paths.root.join("data").join("omni.db")),
        "dev-hold refuses the install's own database (data/omni.db); use a dev config"
    );
    Ok(())
}

/// Debug builds only: a real held video from a local file, made the way the
/// worker makes one (copy as an attachment source, lease, transcode, gate,
/// hold, preview, park). Stop the daemon on that config first, so no worker
/// leases the job (or another one) before this does.
#[cfg(debug_assertions)]
async fn dev_hold(
    paths: &AppPaths,
    file: &std::path::Path,
    slug: Option<String>,
    journalist: Option<String>,
    article_image: Option<std::path::PathBuf>,
    checks: bool,
) -> Result<()> {
    use omni_broadcast::pipeline::{DeliveryMode, RunOutcome};

    anyhow::ensure!(file.is_file(), "{file:?} is not a file");
    let config_given = std::env::args().any(|a| a == "-c" || a == "--config" || a.starts_with("--config="));
    let config = AppConfig::load_from_file(&paths.config)
        .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
    let db_path = paths.resolve(&config.database_path);
    dev_hold_guard(paths, config_given, &db_path)?;
    let repo = Repository::new(&db_path)?;
    let temp_path = paths.resolve(&config.temp_path);
    let watchfolder_path = paths.resolve(&config.watchfolder_path);
    let deps = DependencyManager::new(paths.resolve(&config.bin_dir));
    let tool = |configured: &Option<String>, name: &str| {
        configured
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| deps.find_binary(name))
            .unwrap_or_else(|| deps.unresolved_path(name))
    };
    let ffmpeg = tool(&config.ffmpeg_path, "ffmpeg");
    let engine = BroadcastEngine::new(
        repo.clone(),
        tool(&config.ytdl_path, "yt-dlp"),
        ffmpeg.clone(),
        tool(&config.ffprobe_path, "ffprobe"),
        tool(&config.bmxtranswrap_path, "bmxtranswrap"),
        temp_path.clone(),
        watchfolder_path,
    );
    if let Some(img) = &article_image {
        anyhow::ensure!(img.is_file(), "{img:?} is not a file");
    }

    let journalist = journalist.unwrap_or_else(|| "DEVTEST".to_string()).to_uppercase();
    let slug = slug.unwrap_or_else(|| omni_core::slug::compose("1", &journalist, "DEVHOLD"));
    // Unique, so the dedup window never folds two runs into one job.
    let nonce = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let mut new = omni_core::models::NewJob::new(format!("attachment://dev-hold/{nonce}"), slug, journalist);
    new.keyword = "DEVHOLD".into();
    new.status = JobStatus::ManualDownload;
    new.extraction_method = Some("attachment".into());
    let id = repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();

    let dir = temp_path.join("attachments").join(id.to_string());
    std::fs::create_dir_all(&dir)?;
    let source = dir.join(file.file_name().context("the file has no name")?);
    std::fs::copy(file, &source).with_context(|| format!("Could not copy {file:?} to {source:?}"))?;
    anyhow::ensure!(repo.attach_source(id, &source.to_string_lossy())?, "job #{id} could not take its source");

    let owner = format!("{}:dev-hold", hostname_for_lease());
    // Exactly our job, never the next one in the queue. A daemon on this dev
    // database could take it first; then it is cancelled, not left to run.
    if !repo.lease_job_by_id(id, &owner, 3600)? {
        let _ = repo.cancel_job(id);
        anyhow::bail!("job #{id} could not be leased (a daemon on this dev database took it?); it was cancelled");
    }
    let job = repo.get_job(id)?.context("the job vanished")?;
    let mode = DeliveryMode::Hold {
        hold_hours: config.repair.hold_hours,
        held_max_bytes: config.repair.held_max_gb.saturating_mul(1024 * 1024 * 1024),
    };
    match engine.process_job_mode(job, &owner, None, None, None, None, mode).await? {
        RunOutcome::Held => {
            if article_image.is_some() || checks {
                dev_hold_card(&repo, id, &owner, &ffmpeg, article_image.as_deref(), checks).await?;
            }
            anyhow::ensure!(finish_held(&repo, id, &owner)?, "job #{id} is no longer ours");
            println!("Held job #{id}");
        }
        RunOutcome::Delivered => anyhow::bail!("job #{id} was delivered instead of held"),
        RunOutcome::ClipWait(_) => anyhow::bail!("job #{id} waits for a choice instead of being held"),
    }
    Ok(())
}

/// Invented sites, canaries, recipes and repair attempts for the admin cards
/// (P10.15a). Every name is `*.dev-seed.example`; running it again adds more
/// attempts and merges the recipes.
#[cfg(debug_assertions)]
fn dev_seed_repair(repo: &Repository) -> Result<()> {
    use omni_core::recipe_score::{Event, InsertOutcome, NewRecipe, Origin, ScopeKind};
    use omni_core::site_health::{SiteOutcome, SiteState};

    let now = chrono::Utc::now();
    let hours = chrono::Duration::hours;
    let days = chrono::Duration::days;

    // Sites: one broken with a canary that fails, one degraded, one healthy.
    for (domain, fails, state) in [
        ("broken.dev-seed.example", 4, Some(SiteState::Broken)),
        ("slow.dev-seed.example", 2, Some(SiteState::Degraded)),
        ("calm.dev-seed.example", 0, None),
    ] {
        for _ in 0..3 {
            repo.record_site_outcome(domain, SiteOutcome::Success)?;
        }
        for _ in 0..fails {
            repo.record_site_outcome(domain, SiteOutcome::SiteFailure("NO_VIDEO_FOUND".into()))?;
        }
        if let Some(s) = state {
            repo.set_site_state(domain, s)?;
        }
        for i in 0..3 {
            let page = format!("https://{domain}/story/{}", i + 1);
            repo.add_canary(domain, &page, None, now - days(i as i64 + 1))?;
        }
        let ids: Vec<i64> = repo.list_canaries_for(domain)?.into_iter().map(|c| c.id).collect();
        for (id, ok) in ids.into_iter().zip([fails == 0, false, false]) {
            repo.record_canary_result(id, ok, if ok { "ok" } else { "no video found on the page" })?;
        }
    }

    // Recipes: an admin one with approvals, a model one still untried, a player one.
    let make = |scope: ScopeKind, key: &str, family: Option<&str>, json: &str, origin: Origin| -> Result<NewRecipe> {
        let r = omni_browser::recipe::Recipe::from_json(json).map_err(|e| anyhow::anyhow!("seed recipe: {e}"))?;
        Ok(NewRecipe {
            scope_kind: scope,
            scope_key: key.to_string(),
            family: family.map(str::to_string),
            hash: omni_browser::recipe::scope_hash(scope.as_str(), key, &r),
            steps_hash: omni_browser::recipe::steps_hash(&r),
            recipe_json: r.canonical_json(),
            dsl_version: r.dsl_version,
            origin,
        })
    };
    let attr = r#"{"dsl_version":1,"steps":[{"op":"attr","css":"video","attr":"data-src"},{"op":"abs","from":0},{"op":"media","from":1,"referer":"page"}]}"#;
    let other = r#"{"dsl_version":1,"steps":[{"op":"attr","css":"div.player","attr":"data-video"},{"op":"abs","from":0},{"op":"media","from":1,"referer":"page"}]}"#;
    let mut ids = Vec::new();
    for new in [
        make(ScopeKind::Site, "broken.dev-seed.example", Some("jwplayer"), attr, Origin::Admin)?,
        make(ScopeKind::Site, "slow.dev-seed.example", None, other, Origin::Llm)?,
        make(ScopeKind::Player, "jwplayer", Some("jwplayer"), attr, Origin::Admin)?,
    ] {
        match repo.insert_recipe(&new, now)? {
            InsertOutcome::Inserted(id) | InsertOutcome::Merged(id) | InsertOutcome::Revived(id) => ids.push(id),
            other => println!("A seed recipe was not stored: {other:?}"),
        }
    }
    if let [first, second, ..] = ids[..] {
        repo.recipe_event(first, "broken.dev-seed.example", Event::Approval, now - days(5))?;
        repo.recipe_event(first, "broken.dev-seed.example", Event::Approval, now - days(2))?;
        repo.recipe_event(first, "calm.dev-seed.example", Event::AutoDelivered, now - days(1))?;
        repo.recipe_event(second, "slow.dev-seed.example", Event::CanaryFail, now - days(1))?;
    }

    // Repair attempts (hold and shadow) on the broken site and the slow one.
    let candidates = |url: &str, length_ok: bool| {
        serde_json::json!([{
            "url": url, "origin": "recipe:attr", "duration_secs": 62.0,
            "checks": [
                {"name": "probe", "ok": true, "detail": "62 δλ, 720p (cdn.dev-seed.example)"},
                {"name": "length", "ok": length_ok, "detail": "x"},
            ],
        }])
        .to_string()
    };
    let nonce = now.timestamp_nanos_opt().unwrap_or_default();
    // (domain, mode, outcome, decision, image distance, length ok, expected secs, ms, hours ago)
    type Run<'a> = (&'a str, &'a str, &'a str, Option<&'a str>, Option<i64>, bool, Option<f64>, i64, i64);
    let runs: [Run; 7] = [
        ("broken.dev-seed.example", "hold", "held", Some("approved"), Some(3), true, Some(62.0), 41_000, 30),
        ("broken.dev-seed.example", "hold", "held", Some("rejected"), Some(31), false, Some(180.0), 52_000, 72),
        ("broken.dev-seed.example", "hold", "held", None, Some(8), true, Some(61.0), 38_000, 2),
        ("broken.dev-seed.example", "hold", "nothing_verified", None, None, false, None, 90_000, 120),
        ("slow.dev-seed.example", "shadow", "shadow_found", None, None, true, Some(62.0), 33_000, 48),
        ("slow.dev-seed.example", "hold", "held", Some("expired"), None, false, None, 47_000, 200),
        ("calm.dev-seed.example", "hold", "exhausted", None, None, false, None, 120_000, 400),
    ];
    for (i, (domain, mode, outcome, decision, distance, length_ok, expected, ms, ago)) in runs.into_iter().enumerate() {
        let mut new = omni_core::models::NewJob::new(format!("attachment://dev-seed/{nonce}/{i}"), format!("{}_DEVSEED_TEST", i + 1), "DEVSEED".to_string());
        new.keyword = "DEVSEED".into();
        new.status = JobStatus::ManualDownload;
        let job = repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        let at = now - hours(ago);
        let attempt = repo.start_attempt(job, mode, at)?;
        let url = format!("https://cdn.dev-seed.example/v/{i}.mp4");
        let found = outcome == "held" || outcome == "shadow_found";
        let end = omni_core::repository::AttemptEnd {
            rung: Some("recipes".into()),
            outcome: Some(outcome.into()),
            domain: Some(domain.into()),
            candidates_json: found.then(|| candidates(&url, length_ok)),
            held_url: (outcome == "held").then(|| url.clone()),
            expected_secs: expected,
            duration_ms: Some(ms),
            llm_calls: i64::from(i % 3 == 0),
            tokens_in: if i % 3 == 0 { 1800 } else { 0 },
            tokens_out: if i % 3 == 0 { 120 } else { 0 },
            ..Default::default()
        };
        repo.finish_attempt(attempt, &end, at + chrono::Duration::milliseconds(ms))?;
        repo.dev_decide_attempt(attempt, decision, distance)?;
    }
    repo.record_selfheal("broken.dev-seed.example", "nothing", None, None, 2, None, now - hours(20))?;
    repo.record_selfheal("broken.dev-seed.example", "found", Some("0123456789abcdef0123456789abcdef"), Some("llm"), 2, None, now - hours(44))?;
    Ok(())
}

/// What a repaired hold would have recorded, so the card can be seen on a dev
/// instance: an invented checklist and a held attempt on an invented host, and
/// the same card evidence step the ladder runs (a local picture instead of a fetch).
#[cfg(debug_assertions)]
async fn dev_hold_card(
    repo: &Repository,
    id: i64,
    owner: &str,
    ffmpeg: &std::path::Path,
    article_image: Option<&std::path::Path>,
    checks: bool,
) -> Result<()> {
    use omni_core::recipe_score::{Event, InsertOutcome, NewRecipe, Origin, ScopeKind};

    let held = repo.waiting_held(id)?.context("no held row to describe")?;
    let dir = std::path::Path::new(&held.path).parent().context("the held file has no directory")?.to_path_buf();
    let duration = held.duration.unwrap_or(0.0);
    let now = chrono::Utc::now();
    let list = if checks {
        // Two more verified candidates after the held one: the card offers «Επόμενη επιλογή (2)».
        let more = |name: &str| {
            serde_json::json!({
                "url": format!("https://cdn.dev-hold.example/video/{name}.mp4"),
                "referer": "https://news.dev-hold.example/story/1",
                "origin": "recipe:dev0hold",
                "duration_secs": duration,
                "score": 5,
                "checks": [{"name": "probe", "ok": true, "detail": format!("{duration:.0} δλ, 720p (cdn.dev-hold.example)")}],
            })
        };
        let mut list = serde_json::json!([{
            "url": "https://cdn.dev-hold.example/video/clip.mp4",
            "referer": "https://news.dev-hold.example/story/1",
            "origin": "recipe:dev0hold",
            "duration_secs": duration,
            "score": 10,
            "checks": [
                {"name": "egress", "ok": true, "detail": "Δημόσιος κόμβος cdn.dev-hold.example της σελίδας"},
                {"name": "ad", "ok": true, "detail": "Δεν είναι διαφήμιση"},
                {"name": "probe", "ok": true, "detail": format!("{duration:.0} δλ, 720p (cdn.dev-hold.example)")},
                {"name": "length", "ok": true, "detail": format!("Ταιριάζει με τα {:.0} δλ της σελίδας", duration + 2.0)},
            ],
        }]);
        if let Some(a) = list.as_array_mut() {
            a.push(more("clip2"));
            a.push(more("clip3"));
        }
        list
    } else {
        serde_json::json!([])
    };
    // A recipe MCR already approved twice on this invented domain.
    let recipe = NewRecipe {
        scope_kind: ScopeKind::Site,
        scope_key: "dev-hold.example".into(),
        family: None,
        recipe_json: "{}".into(),
        hash: "dev-hold-recipe".into(),
        steps_hash: "dev-hold-steps".into(),
        dsl_version: 1,
        origin: Origin::Admin,
    };
    let recipe_id = match repo.insert_recipe(&recipe, now)? {
        InsertOutcome::Inserted(r) | InsertOutcome::Merged(r) => Some(r),
        _ => None,
    };
    if let Some(r) = recipe_id {
        if repo.recipe_site_approvals(r, "dev-hold.example")? == 0 {
            repo.recipe_event(r, "dev-hold.example", Event::Approval, now)?;
            repo.recipe_event(r, "dev-hold.example", Event::Approval, now)?;
        }
    }
    let attempt = repo.start_attempt(id, "hold", now)?;
    let end = omni_core::repository::AttemptEnd {
        rung: Some("recipes".into()),
        outcome: Some("held".into()),
        recipe_id,
        recipe_hash: Some("dev-hold-recipe".into()),
        domain: Some("dev-hold.example".into()),
        candidates_json: Some(list.to_string()),
        duration_ms: Some(0),
        held_url: Some("https://cdn.dev-hold.example/video/clip.mp4".into()),
        next_index: 0,
        expected_secs: Some(duration + 2.0),
        ..Default::default()
    };
    repo.finish_attempt(attempt, &end, now)?;
    if let Some(img) = article_image {
        let t = std::time::Instant::now();
        let done = omni_broadcast::card::card_from_file(ffmpeg, &dir, img, duration).await;
        println!("Card evidence took {} ms", t.elapsed().as_millis());
        match done {
            Some((distance, frame_secs)) => {
                anyhow::ensure!(
                    repo.record_card_evidence(attempt, id, owner, distance.map(i64::from), frame_secs, Some("img.dev-hold.example"))?,
                    "job #{id} is no longer ours"
                );
                println!("Article image: distance {distance:?}, closest frame at {frame_secs:?} s");
            }
            None => println!("The article image could not be decoded; the card has none."),
        }
    }
    Ok(())
}

async fn mail_ingest(paths: &AppPaths, files: &[std::path::PathBuf]) -> Result<()> {
    use omni_email::watcher::Ingested;

    let mut config = AppConfig::load_from_file(&paths.config)
        .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
    config.adopt_secrets(&SecretStore::new(paths.resolve("data/secrets.bin")))?;
    let repo = Repository::new(paths.resolve(&config.database_path))?;
    let source = std::sync::Arc::new(omni_email::eml::EmlSource::from_files(files)?);
    let watcher = omni_email::EmailWatcher::with_source(config, repo.clone(), source.clone());

    for id in source.ids() {
        let mail = omni_email::source::MailSource::fetch_mail(source.as_ref(), &id).await?;
        let key = omni_email::watcher::mail_key(&mail);
        match watcher.ingest(&mail).await {
            Ok(Ingested::AlreadyHandled) => println!("{id}: already handled ({key}); skipped"),
            Ok(Ingested::Processed) => {
                let row = repo.get_processed_mail(&key)?;
                let queued: Vec<omni_email::watcher::QueuedFromMail> = row
                    .as_ref()
                    .and_then(|r| serde_json::from_str(&r.jobs_json).ok())
                    .unwrap_or_default();
                println!(
                    "{id}: {} — {} job(s){}",
                    row.map(|r| r.outcome).unwrap_or_default(),
                    queued.len(),
                    queued.iter().map(|q| format!("\n    {}  {}", q.slug, q.url)).collect::<String>()
                );
            }
            Err(e) => println!("{id}: not queued: {e:#}"),
        }
    }
    println!("\nThe running daemon downloads what was queued; the MCR desk shows it under Email.");
    Ok(())
}

/// Every subcommand runs on this runtime, whose exit waits for blocking tasks
/// for at most [`RUNTIME_SHUTDOWN_BUDGET`] (P17.20); the service builds its own.
fn main() -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to build the Tokio runtime")?;
    let result = rt.block_on(cli_main());
    // A blocking task still waiting on a share that hangs must not hold the exit (P17.20).
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_BUDGET);
    result
}

async fn cli_main() -> Result<()> {
    let cli = Cli::parse();
    // The tray icon (P18.1) runs as any signed-in user: it creates no folder
    // and opens no log (the service owns both), so it goes before all of that.
    if matches!(cli.command, Some(Commands::Tray)) {
        let paths = match &cli.root {
            Some(root) => AppPaths::with_root(root, &cli.config),
            None => AppPaths::discover(&cli.config),
        };
        return tokio::task::spawn_blocking(move || tray::run(&paths)).await.context("The tray icon stopped")?;
    }
    // One browser identity (P17.51): crates without omni-browser read it from omni-core.
    omni_core::net::set_browser_user_agent(omni_browser::browser::current_user_agent());

    // The installer runs from a release folder, which is not an install:
    // nothing is created or logged next to it (plan P9).
    match &cli.command {
        Some(Commands::Install { dir, watchfolder, port, account, yes, no_firewall, import }) => {
            return omni_cli::install::install(omni_cli::install::InstallOptions {
                dir: dir.clone(),
                watchfolder: watchfolder.clone(),
                port: *port,
                account: account.clone(),
                yes: *yes,
                no_firewall: *no_firewall,
                import: import.clone(),
                base_config: None,
                // `--account` names an account knowingly: as before (P13.1c).
                confirm_share_for_passwordless: false,
            })
            .await;
        }
        Some(Commands::Uninstall { dir }) => return omni_cli::install::uninstall(dir.clone()).await,
        _ => {}
    }

    // Anchor every relative path to the install directory exactly once, before
    // anything can accidentally resolve one against the CWD (plan P0.1).
    let paths = match &cli.root {
        Some(root) => AppPaths::with_root(root, &cli.config),
        None => AppPaths::discover(&cli.config),
    };
    if let Err(e) = paths.ensure_dirs() {
        // A locked `data\` in a PowerShell that is not elevated (P18.4): say
        // what to do instead of "already exists" (os error 183).
        let (dir, exists) = denied_folder(&paths);
        if let Some(hint) = run_as_admin_hint(&e, &dir, exists, process_is_elevated()) {
            eprintln!("{hint}");
            std::process::exit(1);
        }
        return Err(anyhow::Error::new(e).context(format!("Failed creating the directory tree under {:?}", paths.root)));
    }

    // Logging is set up *after* paths, because the log directory is one of
    // them, and only the long-running commands write files: a `secrets list`
    // must not rotate or prune the log the running service is writing to
    // (plan P6.1, defect W-11).
    let _log_guard = init_logging(&cli, &paths)?;
    // The log's redaction set, so cookie jars (P3.5) can join it once the database is open.
    let log_redactions = _log_guard.as_ref().map(|g| g.redactions());
    // Every panic in the daemon leaves a line in the log; under the service, the Event Log too (P17.3).
    if matches!(cli.command, None | Some(Commands::Run) | Some(Commands::RunService)) {
        panics::install(matches!(cli.command, Some(Commands::RunService)), log_redactions.clone());
    }
    info!("Install root: {:?}", paths.root);

    // The adblock cache must be absolute before any sniff can run.
    omni_browser::UnifiedAdBlocker::init(paths.data.join("adblock"));
    // The internal networks the egress proxy of every sniff, yt-dlp and ffprobe
    // run admits (P18.9), for every command; the daemon sets its own config's.
    // An unreadable config.json admits none, the strictest rule.
    if let Ok(config) = AppConfig::load_from_file(&paths.config) {
        omni_core::egress_proxy::set_allow(config.security.egress_allow_networks());
    }

    match cli.command {
        None | Some(Commands::Run) => {
            run_daemon(&paths, None, log_redactions).await?;
        }
        Some(Commands::RunService) => {
            let paths = paths.clone();
            // The Event Log line of a failure passes the log's secret set too (P17.2).
            let failure_redactions = log_redactions.clone();
            omni_service::run_service(move |shutdown_rx| {
                // Setup is replacing this installation (P17.2b): a start Windows
                // fired from its restart actions ends at once, as declined, so
                // Windows keeps trying (a Setup that dies leaves no stopped
                // service behind); Setup starts the service when done. The
                // service writes the Event Log line.
                if setup_holds_the_service(|| omni_core::setup_mark::look(&paths.root), || std::thread::sleep(Duration::from_secs(1))) {
                    info!("Setup is working on this installation; the service does not start now");
                    return Err(anyhow::Error::new(omni_service::StartDeclined));
                }
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("Failed to build Tokio runtime for Windows Service");
                let daemon = rt.block_on(async {
                    let daemon = run_daemon(&paths, Some(shutdown_rx), log_redactions).await;
                    if let Err(e) = &daemon {
                        error!("Daemon error inside Windows Service: {:?}", e);
                    }
                    daemon
                });
                // Dropping the runtime waits without limit for blocking tasks
                // (a stuck mail fetch); SCM must hear SERVICE_STOPPED within
                // the wait hint the stop reported (P2.15).
                rt.shutdown_timeout(RUNTIME_SHUTDOWN_BUDGET);
                // A failure reaches the service so Windows starts it again (P17.2).
                daemon.map_err(|e| anyhow::anyhow!(service_failure_text(&e, failure_redactions.as_ref())))
            })?;
        }
        Some(Commands::Setup { answer, force }) => {
            for line in omni_cli::apply_answer_file(&paths, &answer, force)? {
                println!("{line}");
            }
        }
        Some(Commands::Install { .. } | Commands::Uninstall { .. } | Commands::Tray) => unreachable!("handled before paths"),
        Some(Commands::Service { action: ServiceAction::RestartSelf }) => restart_self(&paths)?,
        Some(Commands::Service { action }) => {
            let sub = match action {
                ServiceAction::RestartSelf => unreachable!("handled above"),
                ServiceAction::Install { account } => {
                    // The config gives the watchfolder (can the account reach
                    // it?) and the folders that need rights.
                    let config = AppConfig::load_from_file(&paths.config).ok();
                    omni_cli::ServiceSubcommand::Install {
                        account,
                        paths: paths.clone(),
                        config,
                    }
                }
                ServiceAction::Uninstall => omni_cli::ServiceSubcommand::Uninstall,
                ServiceAction::Start => omni_cli::ServiceSubcommand::Start,
                ServiceAction::Stop => omni_cli::ServiceSubcommand::Stop,
                ServiceAction::Status => omni_cli::ServiceSubcommand::Status,
            };
            omni_cli::handle_service_command(sub).await?;
        }
        Some(Commands::Selfcheck) => {
            let config = AppConfig::load_from_file(&paths.config)
                .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
            let repo = Repository::new(paths.resolve(&config.database_path))?;
            let health = HealthState::new();
            let ytdl = DependencyManager::new(&paths.bin).ytdl_live();
            let ffmpeg = resolve_ffmpeg(&config, &DependencyManager::new(paths.resolve(&config.bin_dir)));
            let deps = DependencyManager::new(&paths.bin);
            if !ensure_deno(&deps, &health, config.ytdl_auto_update_nightly).await {
                println!("  ✗ Deno: {}", health.get(omni_core::health::checks::DENO).and_then(|c| c.detail).unwrap_or_default());
            } else {
                println!("  ✓ Deno {} (for YouTube)", deps.deno_version().await.unwrap_or_default());
            }
            println!("Checking the browser…");
            selfcheck::check_browser(&health).await;
            if let Some(c) = health.get(omni_core::health::checks::BROWSER) {
                println!("  {} {}", if c.state == omni_core::health::Health::Ok { "✓" } else { "✗" }, c.detail.unwrap_or_default());
            }
            let links = repo.list_selfcheck_links()?;
            println!("Checking {} link(s); each takes a few seconds…", links.len());
            let (mut working, mut unchecked) = (0, 0);
            for (link, outcome) in selfcheck::check_and_record(&repo, &ytdl, Some(&ffmpeg), &omni_broadcast::pacing::HostPacer::default(), &links).await {
                working += usize::from(outcome.ok);
                unchecked += usize::from(outcome.inconclusive);
                // Inconclusive: the site was limiting requests (P11.4); not counted either way.
                let mark = if outcome.ok { "✓" } else if outcome.inconclusive { "–" } else { "✗" };
                println!("  {mark} {:<32} {}", link.label, outcome.detail);
            }
            println!("{working} of {} links work; {unchecked} not checked this time.", links.len());
        }
        Some(Commands::Cookies { action }) => cookies_cli::run(&paths, action).await?,
        Some(Commands::Benchmark { action }) => {
            // Exit code 2: the run finished but a threshold failed.
            if !benchmark::cli(&paths, action).await? {
                std::process::exit(2);
            }
        }
        Some(Commands::BrowserTest { url }) => {
            println!("Testing stream sniffer on URL: {}", url);
            match StreamSniffer::extract_media_bundle(&url, 25).await {
                Ok(bundle) => {
                    println!("\n✓ Successfully sniffed video stream!");
                    println!("Primary Stream: {}", bundle.primary_stream);
                    if bundle.all_streams.len() > 1 {
                        println!("\nTotal Discovered Media Streams ({}):", bundle.all_streams.len());
                        for (i, s) in bundle.all_streams.iter().enumerate() {
                            println!("  [{}] {}", i + 1, s);
                        }
                    }
                    println!("\nSession Context:");
                    println!("  User-Agent: {}", bundle.user_agent);
                    println!("  Referer:    {}", bundle.referer);
                    if let Some(c) = bundle.cookies {
                        println!("  Cookies:    {} chars", c.len());
                    }
                    println!();
                }
                Err(e) => {
                    eprintln!("\n✗ Stream sniffing failed: {}", e);
                }
            }
        }
        Some(Commands::MailPreview { last, hours, eml, llm }) => {
            mail_preview(&paths, last, hours, eml, llm).await?;
        }
        Some(Commands::MailIngest { eml }) => {
            mail_ingest(&paths, &eml).await?;
        }
        #[cfg(debug_assertions)]
        Some(Commands::DevHold { file, slug, journalist, article_image, checks }) => {
            dev_hold(&paths, &file, slug, journalist, article_image, checks).await?;
        }
        #[cfg(debug_assertions)]
        Some(Commands::DevSelfhealReport { domain, outcome, origin, pages, hours_ago }) => {
            let config_given = std::env::args().any(|a| a == "-c" || a == "--config" || a.starts_with("--config="));
            let config = AppConfig::load_from_file(&paths.config)
                .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
            let db_path = paths.resolve(&config.database_path);
            dev_hold_guard(&paths, config_given, &db_path)?;
            let repo = Repository::new(&db_path)?;
            let found = outcome == "found";
            repo.record_selfheal(
                &domain,
                &outcome,
                found.then_some("0123456789abcdef0123456789abcdef"),
                found.then_some(origin.as_str()),
                if found { pages } else { 0 },
                None,
                chrono::Utc::now() - chrono::Duration::hours(hours_ago),
            )?;
            println!("Added a {outcome} self-heal report for {domain}.");
        }
        #[cfg(debug_assertions)]
        Some(Commands::DevSeedRepair) => {
            let config_given = std::env::args().any(|a| a == "-c" || a == "--config" || a.starts_with("--config="));
            let config = AppConfig::load_from_file(&paths.config)
                .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
            let db_path = paths.resolve(&config.database_path);
            dev_hold_guard(&paths, config_given, &db_path)?;
            dev_seed_repair(&Repository::new(&db_path)?)?;
            println!("Seeded invented sites, recipes and repair attempts.");
        }
        #[cfg(debug_assertions)]
        Some(Commands::DevSeedLoad { scale, days, report_only }) => {
            let config_given = std::env::args().any(|a| a == "-c" || a == "--config" || a.starts_with("--config="));
            let config = AppConfig::load_from_file(&paths.config)
                .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
            let db_path = paths.resolve(&config.database_path);
            dev_hold_guard(&paths, config_given, &db_path)?;
            let repo = Repository::new(&db_path)?;
            let per_day = dev_seed_load::MAILS_PER_DAY * scale.max(1);
            dev_seed_load::run(config, &repo, &db_path, per_day, days, report_only).await?;
        }
        Some(Commands::Report { what }) => report_cli::run(&paths, what)?,
        Some(Commands::MailHistory { last }) => {
            let config = AppConfig::load_from_file(&paths.config)
                .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
            let repo = Repository::new(paths.resolve(&config.database_path))?;
            let rows = repo.list_processed_mail(last)?;
            if rows.is_empty() {
                println!("\nNo mail handled yet.");
            }
            let pending: Vec<String> = repo.pending_mail_reprocess()?.into_iter().map(|(k, _, _)| k).collect();
            for m in rows {
                let jobs = serde_json::from_str::<Vec<serde_json::Value>>(&m.jobs_json).map(|v| v.len()).unwrap_or(0);
                println!(
                    "{}  {:<12} {:>2} job(s)  {}{}\n    {}",
                    m.processed_at.map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default(),
                    m.outcome,
                    jobs,
                    m.subject.unwrap_or_default(),
                    if pending.contains(&m.internet_message_id) { "   [reprocess pending]" } else { "" },
                    m.internet_message_id
                );
            }
        }
        Some(Commands::MailReprocess { message_id, subject }) => {
            let config = AppConfig::load_from_file(&paths.config)
                .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
            let repo = Repository::new(paths.resolve(&config.database_path))?;
            let key = match (message_id, subject) {
                (Some(id), _) => id.trim().to_string(),
                (None, Some(part)) => {
                    let wanted = part.trim().to_lowercase();
                    let hits: Vec<_> = repo
                        .list_processed_mail(500)?
                        .into_iter()
                        .filter(|m| m.subject.as_deref().unwrap_or("").to_lowercase().contains(&wanted))
                        .collect();
                    match hits.len() {
                        0 => anyhow::bail!("No handled mail has `{}` in its subject. See `omni-ingest mail-history`.", part.trim()),
                        1 => hits[0].internet_message_id.clone(),
                        n => {
                            println!("{n} handled mails match; name one with --message-id:");
                            for m in hits {
                                println!("  {}  {}", m.internet_message_id, m.subject.unwrap_or_default());
                            }
                            return Ok(());
                        }
                    }
                }
                (None, None) => anyhow::bail!("Name the mail: --message-id <id> or --subject <part of it>."),
            };
            let m = repo.request_mail_reprocess(&key, "command line")?;
            let _ = repo.log_audit("INFO", "EMAIL", &format!("Reprocess of '{}' requested from the command line", m.subject.clone().unwrap_or_default()));
            println!(
                "✓ '{}' will be read again on the daemon's next poll (it must be running). Jobs it already has are not queued twice.",
                m.subject.unwrap_or_default()
            );
        }
        Some(Commands::Admin { action }) => {
            let config = AppConfig::load_from_file(&paths.config)
                .with_context(|| format!("Failed loading configuration from {:?}", paths.config))?;
            let repo = Repository::new(paths.resolve(&config.database_path))?;
            let sub = match action {
                AdminAction::ListUsers => omni_cli::AdminSubcommand::ListUsers,
                AdminAction::ResetPassword { email } => omni_cli::AdminSubcommand::ResetPassword { email },
                AdminAction::CreateAdmin { username, force } => omni_cli::AdminSubcommand::CreateAdmin { username, force },
                AdminAction::Deactivate { email } => omni_cli::AdminSubcommand::SetActive { email, active: false },
                AdminAction::Activate { email } => omni_cli::AdminSubcommand::SetActive { email, active: true },
            };
            omni_cli::handle_admin_command(&repo, sub)?;
        }
        Some(Commands::Secrets { action }) => {
            let store = SecretStore::new(paths.resolve("data/secrets.bin"));
            let sub = match action {
                SecretAction::List => omni_cli::SecretSubcommand::List,
                SecretAction::Set { key } => omni_cli::SecretSubcommand::Set { key },
                SecretAction::Clear { key } => omni_cli::SecretSubcommand::Clear { key },
                SecretAction::Reset => omni_cli::SecretSubcommand::Reset,
            };
            omni_cli::handle_secrets_command(&store, sub)?;
        }
        Some(Commands::Adblock { action }) => match action {
            AdblockAction::Update => {
                println!("Synchronizing HaGeZi & Greek AdBlock filter lists...");
                let blocker = omni_browser::UnifiedAdBlocker::global();
                match blocker.update_blocklists().await {
                    Ok(stats) => {
                        println!("\n✓ AdBlock lists updated successfully!");
                        println!("  Total Unique Blocked Domains: {}", stats.total_domains);
                        println!("  HaGeZi Rules Parsed:          {}", stats.hagezi_count);
                        println!("  Greek Rules Parsed:           {}", stats.greek_count);
                        println!();
                    }
                    Err(e) => eprintln!("\n✗ Failed updating blocklists: {}", e),
                }
            }
            AdblockAction::Status => {
                let blocker = omni_browser::UnifiedAdBlocker::global();
                let stats = blocker.stats();
                println!("\nUnified AdBlock Engine Status:");
                println!("  Active Blocked Domains: {}", stats.total_domains);
                println!("  HaGeZi Source:          https://raw.githubusercontent.com/hagezi/dns-blocklists/main/adblock/light.txt");
                println!("  Greek Source:           https://www.void.gr/kargig/void-gr-filters.txt\n");
            }
        },
    }

    Ok(())
}

/// Whether the service may start, by Setup's mark (P17.2b): not while Setup
/// holds it; a mark nobody holds (a killed Setup, a power cut) never stops it.
fn service_may_start(mark: omni_core::setup_mark::Mark) -> bool {
    !matches!(mark, omni_core::setup_mark::Mark::Held)
}

/// Whether the service declines to start because Setup holds its mark
/// (P17.2b). Declining is a clean exit Windows does not follow with a restart,
/// so a mark seen held is looked at again after `pause`: a scanner or backup
/// agent opening a leftover file for an instant must not keep ingest down.
fn setup_holds_the_service(mut look: impl FnMut() -> omni_core::setup_mark::Mark, mut pause: impl FnMut()) -> bool {
    if service_may_start(look()) {
        return false;
    }
    pause();
    !service_may_start(look())
}

/// The longest daemon error the Event Log is given, in characters (P17.2).
const SERVICE_FAILURE_MAX_CHARS: usize = 600;

/// A daemon error as the service's Event Log line takes it (P17.2): the whole
/// chain on one line, without any secret the log knows, and short enough that
/// the line stays readable in Event Viewer.
fn service_failure_text(e: &anyhow::Error, redactions: Option<&Redactions>) -> String {
    one_safe_line(&format!("{e:#}"), redactions)
}

/// `text` as an Event Log line takes it: on one line, without any secret the
/// log knows, at most [`SERVICE_FAILURE_MAX_CHARS`] characters (P17.2, P17.3).
fn one_safe_line(text: &str, redactions: Option<&Redactions>) -> String {
    let one_line = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let clean = match redactions {
        Some(r) => r.apply(&one_line),
        None => one_line,
    };
    clean.chars().take(SERVICE_FAILURE_MAX_CHARS).collect()
}

/// ERROR_ACCESS_DENIED and ERROR_ALREADY_EXISTS.
const OS_ACCESS_DENIED: i32 = 5;
const OS_ALREADY_EXISTS: i32 = 183;

/// What to tell a person whose command could not create the install's
/// folders (P18.4). On an installed system `data\` is open only to the service
/// account and Administrators: in a PowerShell that is not elevated,
/// `create_dir_all` cannot read the folder and answers "already exists" (183),
/// or access denied (5). Then the hint, English first, then Greek. An elevated
/// process, or any other error, keeps the error as it is (`None`).
fn run_as_admin_hint(err: &std::io::Error, dir: &std::path::Path, dir_exists: bool, elevated: bool) -> Option<String> {
    if elevated {
        return None;
    }
    let raw = err.raw_os_error();
    let denied = raw == Some(OS_ACCESS_DENIED) || err.kind() == std::io::ErrorKind::PermissionDenied;
    let exists_unreadable = (raw == Some(OS_ALREADY_EXISTS) || err.kind() == std::io::ErrorKind::AlreadyExists) && dir_exists;
    if !denied && !exists_unreadable {
        return None;
    }
    let dir = dir.display();
    Some(format!(
        "Access to {dir} is denied. Run this command in PowerShell opened with 'Run as administrator'.\n\
         Δεν επιτρέπεται η πρόσβαση στο {dir}. Τρέξτε την εντολή σε PowerShell που ανοίξατε με \"Εκτέλεση ως διαχειριστής\"."
    ))
}

/// The first install folder that is there but cannot be read, and whether it
/// is there; else the install root. Whether it is there is read from its
/// parent's listing, since the folder itself cannot be read.
fn denied_folder(paths: &AppPaths) -> (PathBuf, bool) {
    let listed = |p: &std::path::Path| {
        let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
            return false;
        };
        let name = name.to_string_lossy();
        std::fs::read_dir(parent)
            .map(|entries| entries.flatten().any(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(&name)))
            .unwrap_or(false)
    };
    for dir in [&paths.data, &paths.temp, &paths.logs, &paths.archive] {
        if std::fs::read_dir(dir).is_err() && listed(dir) {
            return (dir.clone(), true);
        }
    }
    (paths.root.clone(), paths.root.exists())
}

/// Whether this process runs elevated (its token's TokenElevation). `false`
/// when it cannot be told, so the hint is shown rather than hidden.
#[cfg(windows)]
fn process_is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle of this process; `token` is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of exactly the size passed.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut std::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    // SAFETY: opened above, closed once.
    let _ = unsafe { CloseHandle(token) };
    read.is_ok() && elevation.TokenIsElevated != 0
}

#[cfg(not(windows))]
fn process_is_elevated() -> bool {
    false
}

/// The folders the daemon works in (P17.2). Temp and bin are its own and must
/// exist: a failure is fatal and names the folder. The watchfolder is usually
/// a share on another machine; one that is down at start-up must not keep the
/// queue from starting: the watchfolder check reports it and finished videos
/// wait for it.
async fn prepare_folders(temp: &std::path::Path, watchfolder: &std::path::Path, bin: &std::path::Path) -> Result<()> {
    tokio::fs::create_dir_all(temp)
        .await
        .with_context(|| format!("Failed creating the temp folder {temp:?}"))?;
    // A scratch cookie jar left by a crash (P3.5): nothing is using one yet.
    omni_broadcast::cookie_file::sweep_scratch(temp);
    // On the blocking pool for at most 15 s: a share that hangs must not hold start-up (P17.20).
    let wf = watchfolder.to_path_buf();
    match omni_core::selftest::on_blocking_thread(omni_core::selftest::WATCHFOLDER_PROBE_TIMEOUT, move || std::fs::create_dir_all(&wf)).await {
        Some(Ok(())) => {}
        Some(Err(e)) => warn!(
            "The watchfolder {watchfolder:?} could not be created at start-up ({e}); the queue starts anyway and the watchfolder health line says when it is back"
        ),
        None => warn!(
            "The watchfolder {watchfolder:?} could not be created at start-up (it did not answer within 15 s); the queue starts anyway and the watchfolder health line says when it is back"
        ),
    }
    tokio::fs::create_dir_all(bin)
        .await
        .with_context(|| format!("Failed creating the tools folder (bin) {bin:?}"))?;
    Ok(())
}

/// The `config` health line, the log and the Event Log when the daemon runs on
/// the last good copy of config.json (P17.9a).
/// A missing config.json is copied back: under the service account a panel
/// save cannot create it.
fn last_good_note(used: &omni_core::config::LastGoodUsed, config_path: &std::path::Path) -> String {
    if used.missing {
        format!(
            "config.json is missing; the service runs on its last good copy, {}. Copy that file to {} and restart the service.",
            used.copy.display(),
            config_path.display()
        )
    } else {
        format!(
            "config.json could not be used ({}); the service runs on its last good copy, {}. Correct config.json and restart the service; a save from the admin panel replaces config.json with the settings now in use.",
            used.error,
            used.copy.display()
        )
    }
}

/// The `config` health line when the last good copy could not be written at start (P17.9a).
fn last_good_not_written_note(error: &std::io::Error) -> String {
    format!("The last good copy of config.json could not be written ({error}); a config.json that cannot be used would then stop the service.")
}

async fn run_daemon(
    paths: &AppPaths,
    mut service_shutdown_rx: Option<tokio::sync::mpsc::Receiver<()>>,
    log_redactions: Option<Redactions>,
) -> Result<()> {
    // The receiver itself is taken by the run's one stop (`stop_asked`, P17.20).
    let service_mode = service_shutdown_rx.is_some();
    // Every process this daemon starts, the browser's own children included,
    // ends with it, also after a crash or a forced stop (P17.18).
    match omni_core::process::contain_children() {
        Ok(c) => info!("Child processes end with this process ({c:?})"),
        Err(e) => warn!("Child processes could not be tied to this process ({e:#}); a browser may outlive a crash"),
    }

    info!("============================================================");
    info!("   OMNIDOWNLOADER BROADCAST INGEST ENGINE v{:<17}", env!("CARGO_PKG_VERSION"));
    info!("   Sony XDCAM HD422 PAL 1080i50 + RDD9 OP1a broadcast ingest   ");
    info!("============================================================");

    let config_path = paths.config.clone();
    // Config v2 (P13.7): the flat v1 keys move into their sections, once, with a
    // copy of the old file (secrets blanked) kept beside it.
    match omni_core::config_v2::upgrade_file(&config_path, &paths.data.join("backups").join("config")) {
        Ok(Some(up)) => {
            info!("config.json upgraded to the v2 layout; the old file is kept as {:?}", up.backup);
            if up.backup.parent() != config_path.parent() {
                info!("The folder of config.json does not accept new files from this account, so the copy is in {:?} instead", up.backup.parent().unwrap_or(&up.backup));
            }
            for m in &up.moved {
                info!("config.json: {m}");
            }
        }
        Ok(None) => {}
        Err(e) => warn!("config.json was not upgraded to the v2 layout ({e:#}); its v1 keys are still read"),
    }
    // A config.json that cannot be used (missing, not valid, or with a value the
    // service cannot start with) runs on its last good copy, and says so (P17.9a).
    // One another program holds open is not replaced: its read error stops the start.
    let loaded = omni_core::config::load_or_last_good(&config_path)
        .with_context(|| format!("Failed loading configuration from {:?}", config_path))?;
    let mut config = loaded.config;
    let last_good = loaded.last_good;
    let fatal = omni_core::config_v2::fatal(&config);
    if !fatal.is_empty() {
        let lines: Vec<String> = fatal.iter().map(|p| p.to_string()).collect();
        anyhow::bail!("config.json cannot be used: {}", lines.join(" "));
    }
    // What is ignored or read differently: logged now, and the `config` health line (P13.4b).
    let mut config_notes: Vec<String> = Vec::new();
    if let Some(used) = &last_good {
        let note = last_good_note(used, &config_path);
        // One line in the file log (alerts::write), and the Event Log's copy on one line, cleaned.
        let message = alerts::mask_addresses(&one_safe_line(&note, log_redactions.as_ref()));
        alerts::write(
            &alerts::Alert { level: omni_service::eventlog::EventLevel::Warning, message },
            service_mode,
        );
        config_notes.push(note);
    }
    for p in omni_core::config_v2::problems(&config) {
        warn!("config.json: {p}");
        config_notes.push(p.to_string());
    }
    let read_from = last_good.as_ref().map_or(config_path.as_path(), |used| used.copy.as_path());
    for u in omni_core::config_v2::unknown_keys_in_file(read_from) {
        warn!("config.json: {u}");
        config_notes.push(u.to_string());
    }

    // Secrets live in an encrypted store, not in config.json (plan P2.6).
    // If this deployment still has a plaintext mailbox password in the config,
    // it is moved now and the config rewritten without it — otherwise the
    // password stays readable to anyone who can read the install directory.
    let secret_store = SecretStore::new(paths.resolve("data/secrets.bin"));
    if config
        .adopt_secrets(&secret_store)
        .context("Failed initialising the secret store")?
    {
        config
            .save_to_file(&config_path)
            .context("Failed rewriting config.json without the plaintext secret")?;
        info!("Rewrote {:?} without the plaintext mailbox password", config_path);
    }
    // The last good copy holds the configuration of this start (P17.9a), before
    // the environment's values are applied, so none of them is written.
    if last_good.is_none() {
        if let Err(e) = config.refresh_last_good(&config_path) {
            warn!("The last good copy of config.json was not written: {e}");
            config_notes.push(last_good_not_written_note(&e));
        }
    }
    // Console / development runs may take the Graph settings from the
    // environment (plan P4.9). Names only in the log, never values.
    let from_env = config.apply_env_overrides(|name| std::env::var(name).ok());
    if !from_env.is_empty() {
        info!("Graph settings taken from the environment: {}", from_env.join(", "));
    }
    let config = config;
    // At most this many headless browsers at once, whoever asks (P17.18).
    let browsers = omni_browser::browser::browser_limit_for(config.max_concurrent_downloads);
    info!("At most {:?} browsers run at once", omni_browser::browser::set_browser_limit(browsers));

    // Every one of these is absolute: relative entries resolve against the
    // install root, absolute and UNC entries (a playout share) pass through.
    let db_path = paths.resolve(&config.database_path);
    let temp_path = paths.resolve(&config.temp_path);
    let watchfolder_path = paths.resolve(&config.watchfolder_path);
    let bin_dir = paths.resolve(&config.bin_dir);

    prepare_folders(&temp_path, &watchfolder_path, &bin_dir).await?;

    info!("Initializing SQLite database at: {:?}", db_path);
    // One live-update bus: the repository announces job changes on it, the web server streams it (P1.10).
    let events = omni_core::events::EventBus::new();
    let mut repo = Repository::new(&db_path)?
        .with_events(events.clone())
        .with_second_chance_window(&config.retry)
        .with_retry_max_age(&config.retry);
    // Cookie jars are logins (P3.5): their values join the log redactor before anything uses them,
    // and every later read of a jar registers its values again (a jar the sign-in command stored).
    if let Some(r) = &log_redactions {
        repo = repo.with_cookie_redactions(r.clone());
        r.extend(repo.cookie_values());
    }
    // A brand-new installation starts with Admin / Admin (owner's decision,
    // 2026-10-08). First, before anything writes to the audit log, which
    // is how a used database is told apart from a new one.
    let brand_new = match repo.ensure_default_admin() {
        Ok(true) => {
            warn!(
                "New installation: log in as Admin / Admin at http://127.0.0.1:{}/admin, create your own administrator and deactivate Admin.",
                config.web_port
            );
            true
        }
        Ok(false) => false,
        Err(e) => {
            warn!("Could not create the first-run administrator: {e:#}");
            false
        }
    };
    // A new installation starts with setup pending, whatever config.json says (P13.5b).
    let mut config = config;
    match config.settle_new_installation(&config_path, brand_new) {
        Ok(true) => info!("New installation: setup is pending until the wizard's test download is delivered or skipped"),
        Ok(false) => {}
        Err(e) => warn!("Could not mark setup as pending in config.json ({e:#}); the wizard still opens for this run"),
    }
    let config = config;

    // The generic recipes that ship with this build (P10.10). A failure here
    // costs the shipped recipes, never the daemon.
    match repo.sync_shipped(&omni_browser::recipe::shipped_for_store(), chrono::Utc::now()) {
        Ok((added, removed)) if added + removed > 0 => info!("Shipped recipes: +{added} -{removed}"),
        Ok(_) => {}
        Err(e) => warn!("Shipped recipes not synced: {e:#}"),
    }

    // Sessions that expired while the daemon was down are dead rows; clearing
    // them at start-up keeps the table from growing without bound on a machine
    // that is restarted far more often than it is logged into.
    match repo.purge_expired_sessions() {
        Ok(0) => {}
        Ok(n) => info!("Cleared {n} expired session(s)"),
        Err(e) => warn!("Could not clear expired sessions: {e:?}"),
    }
    if !repo.has_active_admin().unwrap_or(true) {
        warn!(
            "No active administrator account exists. See `omni-ingest admin list-users`, then \
             `omni-ingest admin activate <login>` and `omni-ingest admin reset-password <login>` \
             (or `omni-ingest admin create-admin <login>` when there is none), and sign in at http://127.0.0.1:{}/admin.",
            config.web_port
        );
    }

    // Dependency manager and tool paths
    let dep_mgr = DependencyManager::new(&bin_dir);
    // A swap that died part-way is finished forward when its staged files match the pin, else
    // discarded; a .prev is never put back (P9.3).
    dep_mgr.recover_interrupted_swaps();

    // Keeps the nightly tool update from swapping yt-dlp.exe out from under a
    // running download (plan P2.9, defect D-16).
    let update_gate = UpdateGate::new();
    // Shared with the admin panel's installs and the «pinned tools» health line.
    let tool_installer = omni_core::dependencies::ToolInstaller::new();

    // The run's one stop (P17.20): the service's Stop or Ctrl+C, heard by the
    // start-up tool install, by the whole start-up phase and by the final wait.
    let stop = stop_asked(service_shutdown_rx.as_mut());
    tokio::pin!(stop);

    // A pinned tool missing from bin/ is installed at its pinned SHA-256 now, or the queue is
    // held (the encoder self-test fails on the absent file): never whatever is on PATH (P9.6).
    // One 180 s budget for all (the upgrade installer's /api/health wait is 4 minutes), smallest
    // download first; each result is logged and audited as it arrives. A Stop during
    // this wait ends start-up at once.
    {
        let overrides: std::collections::HashMap<String, PathBuf> = [
            ("ffmpeg", &config.ffmpeg_path),
            ("ffprobe", &config.ffprobe_path),
            ("bmxtranswrap", &config.bmxtranswrap_path),
        ]
        .into_iter()
        .filter_map(|(n, p)| p.as_ref().map(|p| (n.to_string(), PathBuf::from(p))))
        .collect();
        let install = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
            for pin in dep_mgr.pending_pins(&overrides) {
                let tool = pin.tool;
                let attempt = tokio::time::timeout_at(
                    deadline,
                    dep_mgr.install_pinned(&pin, &omni_core::dependencies::HttpFetcher, &update_gate, Duration::from_secs(1), &tool_installer),
                )
                .await;
                match attempt {
                    Ok(Ok(out)) => {
                        info!("Start-up install of pinned {tool}: {}", out.message);
                        let _ = repo.log_audit("INFO", "TOOLS", &format!("Pinned {tool} was missing at start-up and was installed: {}", out.message));
                    }
                    Ok(Err(e)) => {
                        error!("Start-up install of pinned {tool} failed: {e:#}");
                        let _ = repo.log_audit("ERROR", "TOOLS", &format!("Pinned {tool} is missing and its install failed; the queue is held: {e:#}"));
                    }
                    Err(_) => {
                        error!("Start-up install of pinned {tool} did not finish in the 180 s budget");
                        let _ = repo.log_audit("ERROR", "TOOLS", &format!("Pinned {tool} is missing and its install did not finish in the 180 s start-up budget; the queue is held"));
                    }
                }
            }
        };
        tokio::select! {
            _ = install => {}
            _ = &mut stop => {
                info!("Windows Service Control Manager shutdown requested during the start-up tool install.");
                return Ok(());
            }
        }
    }

    let (shutdown_tx, _) = broadcast::channel::<()>(16);
    // Live subsystem health, shared with the web panels (plan P6.2, W-09).
    let health = HealthState::new();
    // Jobs a worker is still busy with: a retry from MCR waits for them.
    let busy_jobs = omni_core::busy::BusyJobs::new();

    // Only the Windows service locks its folders; a console run would lock the developer out.
    // Before the raced phase, never inside it: a Stop that dropped it would kill icacls
    // between `/inheritance:r` and the grants, and leave data\ with no usable entry for
    // the next start to open omni.db with (P17.20c).
    lock_down_install(service_mode, &[paths.data.clone(), temp_path.clone()], &health).await;

    // The start-up phase (P17.20), raced against the stop: a Stop or Ctrl+C
    // while a step waits (the self-tests, a share that hangs, start-up recovery)
    // ends the daemon at once. Nothing leases before recovery has run; a stop
    // before it leaves the rest to the next start. Boxed, so the service
    // thread's stack does not carry it.
    let started = unless_stopped(&mut stop, Box::pin(async {
        // A yt-dlp update the last run swapped in but stopped before judging (P11.7b).
        report_unverified(&repo, "yt-dlp", dep_mgr.recover_unverified_ytdl());
        report_unverified(&repo, "Deno", dep_mgr.recover_unverified_deno());
        let ffmpeg_path = resolve_ffmpeg(&config, &dep_mgr);
        let ffprobe_path = config
            .ffprobe_path
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| dep_mgr.find_binary("ffprobe"))
            .unwrap_or_else(|| dep_mgr.unresolved_path("ffprobe"));
        let bmxtranswrap_path = config
            .bmxtranswrap_path
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| dep_mgr.find_binary("bmxtranswrap"))
            .unwrap_or_else(|| dep_mgr.unresolved_path("bmxtranswrap"));
        let ytdl_path = config
            .ytdl_path
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| dep_mgr.find_binary("yt-dlp"))
            .unwrap_or_else(|| PathBuf::from("yt-dlp.exe"));
        // Tools that were not in bin/ now: the paths above are fixed for this run, so
        // an install from the admin panel is only used after a restart (P9.3).
        let tools_missing_at_start: Vec<String> = [
            ("ffmpeg", config.ffmpeg_path.is_none() && !bin_dir.join("ffmpeg.exe").is_file()),
            ("ffprobe", config.ffprobe_path.is_none() && !bin_dir.join("ffprobe.exe").is_file()),
            ("bmxtranswrap", config.bmxtranswrap_path.is_none() && !bin_dir.join("bmxtranswrap.exe").is_file()),
            ("yt-dlp", config.ytdl_path.is_none() && !dep_mgr.ytdl_live().is_file()),
        ]
        .into_iter()
        .filter(|(_, missing)| *missing)
        .map(|(name, _)| name.to_string())
        .collect();

        // The paths config.json sets: what the daemon runs, whatever bin/ holds.
        let tool_overrides: Vec<(String, PathBuf)> = [
            ("ffmpeg", &config.ffmpeg_path),
            ("ffprobe", &config.ffprobe_path),
            ("bmxtranswrap", &config.bmxtranswrap_path),
            ("yt-dlp", &config.ytdl_path),
        ]
        .into_iter()
        .filter_map(|(name, p)| p.as_ref().map(|p| (name.to_string(), PathBuf::from(p))))
        .collect();

        info!("Broadcast Toolchain:");
        {
            let arch = omni_core::toolpins::host_arch();
            info!("  host:         {} (tools pinned for {})", arch.label().to_lowercase(), arch.label().to_lowercase());
        }
        info!("  ffmpeg:       {:?}", ffmpeg_path);
        info!("  ffprobe:      {:?}", ffprobe_path);
        info!("  bmxtranswrap: {:?}", bmxtranswrap_path);
        info!("  yt-dlp:       {:?}", ytdl_path);
        match deno_banner_line(&dep_mgr).await {
            (true, line) => info!("{line}"),
            (false, line) => warn!("{line}"),
        }

        // The benchmark (P6.4) runs the same tools beside the workers, never through them.
        let bench_tools = benchmark::Tools {
            ytdl: ytdl_path.clone(),
            ffmpeg: ffmpeg_path.clone(),
            ffprobe: ffprobe_path.clone(),
            bmxtranswrap: bmxtranswrap_path.clone(),
        };
        benchmark::startup_sweep(&repo, paths);
        omni_broadcast::speed_test::startup_sweep(&temp_path);
        if let Err(e) = repo.seed_benchmark_targets() {
            warn!("Benchmark corpus not stored: {e:#}");
        }
        // Delivered sources kept for a while (P1.7); `None` when switched off.
        // On the blocking pool with no limit (P17.20): it looks at the watchfolder,
        // and only the true answer is safe for an overlap guard. A panic surfaces.
        let archive_settings = {
            let (cfg, paths, wf) = (config.archive.clone(), paths.clone(), watchfolder_path.clone());
            joined(tokio::task::spawn_blocking(move || omni_core::archive::ArchiveSettings::from_config(&cfg, &paths, &wf)).await)
                .context("the archive check was cancelled")?
        };
        if archive_settings.conflict {
            error!(
                "Archive: {:?} and the watchfolder {:?} contain one another; the archive is OFF and nothing in it is purged",
                archive_settings.root, watchfolder_path
            );
        }
        // Whether the archive has a volume of its own (neither temp's nor the
        // watchfolder's), and whether it shares temp's. On the blocking pool with no
        // limit, for the same reason as the overlap check (P17.20).
        let (archive_separate, archive_shares_temp) = {
            let (a, t, wf) = (archive_settings.root.clone(), temp_path.clone(), watchfolder_path.clone());
            joined(
                tokio::task::spawn_blocking(move || {
                    let shares_temp = omni_core::archive::same_volume(&a, &t);
                    (!shares_temp && !omni_core::archive::same_volume(&a, &wf), shares_temp)
                })
                .await,
            )
            .context("the archive volume check was cancelled")?
        };
        let repair_ffprobe = ffprobe_path.clone();
        let repair_ffmpeg = ffmpeg_path.clone();
        // Handed to the yt-dlp runs outside the engine: canaries, self-check, cookie tests (P11.4e).
        let ytdl_ffmpeg = ffmpeg_path.clone();
        let (st_ffmpeg, st_ffprobe, st_bmx) = (ffmpeg_path.clone(), ffprobe_path.clone(), bmxtranswrap_path.clone());
        // Whether the watchfolder answers (P11.2a): the start-up probe sets it, the
        // share watch and every delivery keep it current, the worker loop reads it.
        let watchfolder_state = omni_core::selftest::WatchfolderState::default();
        // The watchfolder and the archive, which the admin panel swaps between jobs (P13.2).
        let delivery_paths = omni_broadcast::pipeline::DeliveryPaths::new(watchfolder_path.clone(), Some(archive_settings.clone()));
        // Per-journalist day folders (P18.3); the settings panel changes it live.
        delivery_paths.set_per_journalist_day(config.watchfolder_per_journalist_day);
        // How much of the PC the encoder may use, which the panel and the speed test change live (P22.6).
        let live_performance = omni_core::config::LivePerformance::new(config.performance);
        // A longer video waits for the desk (P23.3); the panel changes the limit live.
        let live_clip = omni_core::config::LiveClip::new(config.clip);
        let broadcast_engine = Arc::new(BroadcastEngine::new(
            repo.clone(),
            ytdl_path.clone(),
            ffmpeg_path,
            ffprobe_path,
            bmxtranswrap_path,
            temp_path.clone(),
            watchfolder_path.clone(),
        )
        .with_encoder_slots(config.max_concurrent_transcodes.clamp(1, 8))
        .with_performance(live_performance.clone())
        .with_download_slots(config.max_concurrent_downloads.clamp(1, 10))
        .with_delivery_paths(delivery_paths.clone())
        // A file-locker share's download is bounded (P11.15a2).
        .with_locker_max_file_bytes(config.locker.max_file_bytes())
        // `locker.direct_shares`, and the headless browser for locker pages when
        // `locker.browser_capture` is on (P11.15b), under the job path's egress rule.
        .with_locker(omni_core::locker::LockerSettings {
            direct_shares: config.locker.direct_shares,
            capture: config.locker.browser_capture.then(|| {
                Arc::new(omni_browser::capture::BrowserCapture { allow: config.security.egress_allow_networks() })
                    as Arc<dyn omni_core::locker::LockerCapture>
            }),
        })
        .with_watchfolder_state(watchfolder_state.clone())
        .with_retry_max_age(config.retry.max_age_mins)
        // One pacer for every yt-dlp run of the daemon (P11.4): jobs, the repair ladder,
        // the canaries, the self-check and the benchmark take turns at a platform.
        .with_pacing(config.pacing.per_host_concurrency, config.pacing.min_gap_secs)
        // Jobs and the repair ladder take the live yt-dlp at each run, so the folder
        // build installed in the background and every nightly update reach them
        // without a restart (P17.20c). A `ytdl_path` in config.json stays fixed.
        .with_live_ytdl(config.ytdl_path.is_none().then(|| bin_dir.clone()))
        // A job yt-dlp could not read gets one try with the nightly build (P18.8),
        // unless automatic yt-dlp updates are off: then the operator wants a fixed yt-dlp.
        .with_nightly_ytdl_try(config.ytdl_auto_update_nightly)
        // A source that failed probe, encode, wrap or the gate gets one more way in (P11.6).
        .with_second_route(true)
        // Only the workers ask the desk about a long video (P23.3): the ladder below is a clone.
        .with_clip_gate(live_clip.clone())
        // What a finished download says of itself, for the desk (P23.2).
        .with_source_words(worker::source_words_note(repo.clone())));

        health.set(
            omni_core::health::checks::CONFIG,
            if config_notes.is_empty() {
                omni_core::health::Check::ok("every key in config.json is read as written")
            } else {
                omni_core::health::Check::degraded(config_notes.join(" "))
            },
        );
        // A secret store that cannot be opened is red until it is reset and a
        // secret saved again (P17.9b); the web handlers refresh it on each save.
        health.set(omni_core::health::checks::SECRETS, secret_store.check());
        // The background tasks' internal errors (P17.3): each loop's iteration runs
        // under `guarded`, which catches a panic, logs it and keeps the loop going.
        let faults = TaskFaults::new();
        health.set(omni_core::health::checks::TASKS, faults.check(chrono::Utc::now()));
        // The egress proxy every sniff and tool run goes through (P18.9): this
        // config's networks, and one trial start so a proxy that cannot start
        // is red before the first job needs it.
        omni_core::egress_proxy::set_allow(config.security.egress_allow_networks());
        drop(omni_core::egress_proxy::start_open(omni_core::egress_proxy::allow()).await);
        health.set(omni_core::health::checks::EGRESS, omni_core::egress_proxy::check(chrono::Utc::now()));
        // Before the first request, so the `accounts` line and the setup window are right.
        omni_core::selftest::check_default_admin(&repo, &health);
        // A copy into Dalet the last run was cut in the middle of (P27.1): settled before
        // the web server takes a press, so the next press asks the folder first.
        settle_interrupted_ingest_copies(&repo, Duration::from_secs(1)).await;

        // 1. Start Embedded Web Server
        // Before the self-tests (P18.25), so the desk is up while they run. Only the
        // server moves: the mail watcher, recovery and the workers still start after
        // them, and the admin panel's tool installs wait for them (`startup_hold`).
        // What a mail's links say about their videos (P23.2); a social site's post
        // through yt-dlp with the site's cookies.
        let link_titles = omni_email::link_titles::TitleSource::WebAndSocial(Arc::new(social::YtDlpPosts {
            engine: broadcast_engine.clone(),
            repo: repo.clone(),
            gate: update_gate.clone(),
            ytdl: ytdl_path.clone(),
            ffmpeg: ytdl_ffmpeg.clone(),
            temp: temp_path.clone(),
        }));
        // One LLM assist for the watcher, the admin panel and the health check;
        // the panel swaps it when the settings are saved (plan P4.22).
        let live_llm =
            omni_email::assist::LiveAssist::new(omni_email::assist::Assist::from_config(&config).with_titles_when_off().with_titles(link_titles));
        // The mailbox the watcher reads, which the admin panel swaps when the mail settings
        // are saved (P11.11c); a tool update asks it to read the failed mail again (P11.11b).
        let live_mail = omni_email::watcher::LiveMail::new(omni_email::watcher::MailSettings::graph(&config.graph));
        // Site canaries (plan P10.4): shared by the nightly check, the workers'
        // daytime trigger and the admin's «Run now», so only one runs at a time.
        let canary_env = Arc::new(
            canary::CanaryEnv::new(repo.clone(), health.clone(), bin_dir.clone(), config.ytdl_channel.clone())
                .with_scratch(temp_path.clone())
                .with_pacer(broadcast_engine.pacer())
                .with_ffmpeg(ytdl_ffmpeg.clone()),
        );
        // The workers ask the scheduler for an early yt-dlp update when a platform starts failing (P11.4d).
        let (early_ytdl, early_ytdl_rx) = early_update::EarlyYtdlUpdate::new(config.ytdl_auto_update_nightly);
        canary_env.set_early_ytdl(early_ytdl.clone());
        // The admin's Test URL: a dry run of the ladder; its world is set once the workers' exists.
        let url_tester = Arc::new(repair::AdminTester::new());
        omni_core::cookies::refresh_health(&repo, &health);
        // The Prometheus recorder (P6.5): installed once, and only when switched on.
        // Off, nothing is recorded and `/metrics` is a 404.
        let metrics_handle = if config.metrics.enabled { install_metrics_recorder() } else { None };
        if let Some(handle) = metrics_handle.clone() {
            // Histograms need their housekeeping now and then, or they grow without bound.
            let mut upkeep_rx = shutdown_tx.subscribe();
            let (upkeep_faults, upkeep_health) = (faults.clone(), health.clone());
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tokio::select! {
                        _ = upkeep_rx.recv() => break,
                        _ = tick.tick() => {
                            guarded(&upkeep_faults, &upkeep_health, "metrics upkeep", async { handle.run_upkeep() }).await;
                        }
                    }
                }
            });
        }
        // The repair mode the workers read per job and the panel's switch sets (P11.9).
        let repair_live_mode = omni_core::config::LiveRepairMode::new(config.repair.mode);
        // The MCR desks connected to the live stream, whose presence runs the approval clocks (P11.10).
        let desks = omni_core::held::DeskPresence::new();
        // The free space of temp, the watchfolder and the archive as the disk sampler
        // (6c) last read it (P17.12): the worker loop, the status route and `/metrics` read it.
        let disk_watch = omni_core::disk_watch::DiskWatch::new();
        // The speed test (P22.6): the admin's button, and once by itself on a quiet night.
        let speed_test = Arc::new(omni_broadcast::speed_test::SpeedTest::new(
            Arc::new(omni_broadcast::speed_bench::ToolBench::new(&st_ffmpeg, &st_ffprobe)),
            &temp_path,
            paths.data.join("performance.json"),
            broadcast_engine.encoder_slots_handle(),
        ));
        // The desk's look at a long video's source (P23.3); its ffmpeg ends with the daemon.
        let previews = omni_broadcast::source_preview::SourcePreviews::new(&st_ffmpeg, &st_ffprobe);
        {
            let (previews, mut stopped) = (previews.clone(), shutdown_tx.subscribe());
            tokio::spawn(async move {
                let _ = stopped.recv().await;
                previews.stop();
            });
        }
        let mut web_state = AppState::new(repo.clone(), config.clone(), config_path.to_path_buf())
            .with_performance(live_performance.clone(), speed_test)
            .with_repair_mode(repair_live_mode.clone())
            .with_clip(live_clip.clone())
            .with_previews(previews.clone())
            .with_disk_watch(disk_watch.clone())
            .with_desks(desks.clone())
            .with_url_tester(url_tester.clone())
            .with_cookie_tester(Arc::new(CookieJarTester {
                repo: repo.clone(),
                bin_dir: bin_dir.clone(),
                temp_path: temp_path.clone(),
                pacer: broadcast_engine.pacer(),
                ffmpeg: Some(ytdl_ffmpeg),
            }))
            .with_site_runner(Arc::new(canary::AdminRunner::new(canary_env.clone())))
            .with_benchmark_starter(Arc::new(benchmark::Starter::new(Arc::new(benchmark::Benchmark::new(
                repo.clone(),
                paths.clone(),
                Arc::new(benchmark::RealStages::new(repo.clone(), bench_tools, paths.benchmark_temp())
                    .with_pacer(broadcast_engine.pacer())
                    .with_performance(live_performance.clone())),
                "daemon",
            ).with_gate(update_gate.clone())))))
            .with_secret_store(secret_store.clone())
            .with_health(health.clone())
            .with_llm(live_llm.clone())
            .with_mail(live_mail.clone())
            .with_delivery(omni_web::admin_delivery::LiveDelivery::new(delivery_paths.clone(), paths.clone()))
            .with_busy_jobs(busy_jobs.clone())
            .with_update_gate(update_gate.clone())
            .with_tool_dirs(bin_dir.clone(), tools_missing_at_start)
            .with_tool_overrides(tool_overrides.clone())
            .with_tool_installer(tool_installer.clone())
            .with_canary_lock(canary_env.run_lock_handle())
            .with_temp_dir(temp_path.clone())
            .with_events(events.clone());
        if let Some(r) = &log_redactions {
            web_state = web_state.with_redactions(r.clone());
        }
        // «Επανεκκίνηση υπηρεσίας» (P13.2) only when this is the Windows service.
        if service_mode {
            match std::env::current_exe() {
                Ok(exe) => web_state = web_state.with_restarter(Arc::new(ServiceRestart { exe })),
                Err(e) => warn!("The admin panel's restart is off: this program's path is unknown ({e})"),
            }
        }
        if let Some(handle) = metrics_handle {
            web_state = web_state.with_metrics(
                handle,
                omni_web::state::MetricsSources {
                    workers_max: config.max_concurrent_downloads.clamp(1, 10) + config.max_concurrent_transcodes.clamp(1, 8),
                },
            );
        }
        web_state.end_default_admin_sessions();
        // The nightly speed test saves through the panel's own checks; the GPU's switch-off is logged (P22.6).
        let performance_state = web_state.clone();
        tokio::spawn(omni_web::admin_performance::watch_gpu(web_state.clone()));
        // The lines the self-tests below write are amber "checking…" until they
        // do (P18.25): never green before they ran, never red for a restart.
        health.mark_checking(&[
            omni_core::health::checks::TOOLS,
            omni_core::health::checks::WATCHFOLDER,
            omni_core::health::checks::DISK,
            omni_core::health::checks::ENCODER,
            omni_core::health::checks::PINNED_TOOLS,
        ]);
        // No tool install from the admin panel until the self-tests have run the tools.
        let startup_hold = tool_installer.hold_for_startup();
        let web_host = config.web_host.clone();
        let web_port = config.web_port;
        let web_rx = shutdown_tx.subscribe();
        // A server that cannot start (port taken, address not up yet, certificate
        // unreadable) is tried again; an outage of a minute goes to the Event Log (P17.4).
        let mut web_alerts = alerts::WebAlerts::default();
        let web_redactions = log_redactions.clone();
        let web_event_log = service_mode;

        tokio::spawn(async move {
            WebServer::run_until_stopped(web_state, &web_host, web_port, web_rx, omni_web::server::Retry::daemon(), |event| {
                if let Some(alert) = web_alerts.on(&event, web_redactions.as_ref()) {
                    alerts::write(&alert, web_event_log);
                }
            })
            .await;
        });

        // Everything the self-test finds used to surface as a *job* failure,
        // attributed to whatever link happened to be at the front of the queue —
        // a missing bmxtranswrap.exe reported as a problem with someone's YouTube
        // URL, once per job. It never blocks start-up: refusing to come up is the
        // one outcome an operator cannot diagnose from the MCR desk.
        omni_core::selftest::run(&health, &bin_dir, &watchfolder_path, &temp_path).await;
        watchfolder_state.set(
            health
                .get(omni_core::health::checks::WATCHFOLDER)
                .is_some_and(|c| c.state == omni_core::health::Health::Ok),
        );
        // The archive volume's free space, bounded like the watchfolder probe (P17.20): `None` is unknown.
        let archive_free = {
            let root = archive_settings.root.clone();
            omni_core::selftest::on_blocking_thread(omni_core::selftest::WATCHFOLDER_PROBE_TIMEOUT, move || {
                omni_core::selftest::disk_space(&root).map(|(free, _)| free)
            })
            .await
            .flatten()
        };
        omni_core::selftest::check_archive(&health, &archive_settings, archive_separate, archive_free);

        // Tools that start are not tools that make the file: an FFmpeg 9 build
        // answered `-version` and then rejected an output option, so every job
        // failed at transcode under a green "tools" check. One real 2 s job —
        // transcode, RDD9 rewrap, compliance gate — proves the chain.
        let encoder_ok = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match omni_broadcast::selftest::encoder_self_test(&st_ffmpeg, &st_ffprobe, &st_bmx, &temp_path).await {
            Ok(report) => {
                encoder_ok.store(true, std::sync::atomic::Ordering::SeqCst);
                // Which H.264 encoder MCR's preview of a held video will use (P10.6).
                let preview_encoder = broadcast_engine.preview_encoder().await;
                health.set(
                    omni_core::health::checks::ENCODER,
                    omni_core::health::Check::ok(format!(
                        "test clip transcoded, rewrapped and verified in {:.1} s; preview: {}",
                        report.elapsed.as_secs_f64(),
                        preview_encoder.label()
                    )),
                );
            }
            Err(e) => {
                error!("Encoder self-test failed: {e:#}. Jobs are held in the queue until this is fixed and the daemon restarted.");
                let _ = repo.log_audit("ERROR", "SELFTEST", &format!("Encoder self-test failed: {e}"));
                health.set(
                    omni_core::health::checks::ENCODER,
                    omni_core::health::Check::down(format!("{e} — jobs are held; fix the tool and restart")),
                );
            }
        }
        // The «pinned tools» health line; the panel's installs refresh it and share the hash cache.
        {
            let override_map: std::collections::HashMap<String, PathBuf> = tool_overrides.iter().cloned().collect();
            let (mgr, st) = (DependencyManager::new(&bin_dir), tool_installer.clone());
            let joined = tokio::task::spawn_blocking(move || mgr.pinned_tools_check(&st, &override_map)).await;
            health.set(omni_core::health::checks::PINNED_TOOLS, pinned_tools_line(joined));
        }
        // The self-tests are done with the tools: the admin panel may install again.
        drop(startup_hold);

        // Deno for YouTube (plan P6.8): reported now, and fetched in the
        // background when it is missing, so a fresh install or a deleted
        // bin/deno.exe repairs itself instead of failing YouTube jobs.
        {
            let (health, faults) = (health.clone(), faults.clone());
            let bin_dir = bin_dir.clone();
            let auto = config.ytdl_auto_update_nightly;
            tokio::spawn(async move {
                let done = guarded(&faults, &health, "Deno install", ensure_deno(&DependencyManager::new(&bin_dir), &health, auto)).await;
                if done.is_none() {
                    health.set(omni_core::health::checks::DENO, one_shot_failed());
                }
            });
        }

        // The yt-dlp folder build, in the background so the panel does not wait on
        // the download (P17.20). Jobs and the repair ladder take the live yt-dlp at
        // each run, so the next run after the install uses it (P17.20c).
        // First, a yt-dlp missing from bin\ is put back (P18.5 G1): the previous
        // build, else the latest release; then, until the stop, each repair a job
        // asks for when it finds yt-dlp missing (at most one per 10 minutes).
        let ytdl_healer = if config.ytdl_path.is_none() {
            let (healer, mut heal_rx) = tool_heal::YtdlHealer::new(bin_dir.clone());
            let (health, faults) = (health.clone(), faults.clone());
            let bin_dir = bin_dir.clone();
            let channel = config.ytdl_channel.clone();
            let auto = config.ytdl_auto_update_nightly;
            let gate = update_gate.clone();
            let (repo, start_healer) = (repo.clone(), healer.clone());
            let mut heal_stop = shutdown_tx.subscribe();
            tokio::spawn(async move {
                let store = tool_heal::BinYtdl { dep: DependencyManager::new(&bin_dir), channel: channel.clone() };
                guarded(&faults, &health, "yt-dlp repair", start_healer.at_start(&store, &gate, &repo, auto)).await;
                guarded(&faults, &health, "yt-dlp folder build", ensure_ytdl_folder_build(&store.dep, &channel, auto, &gate)).await;
                loop {
                    tokio::select! {
                        _ = heal_stop.recv() => break,
                        asked = heal_rx.recv() => {
                            if asked.is_none() {
                                break;
                            }
                            guarded(&faults, &health, "yt-dlp repair", start_healer.repair(&store, &gate, &repo, auto)).await;
                        }
                    }
                }
            });
            Some(healer)
        } else {
            None
        };

        // The self-check's last results, and a browser launch in the background:
        // a broken browser is reported now, not when the first article fails.
        selfcheck::refresh_health(&repo, &health, &bin_dir);
        omni_core::site_health::refresh_health(&repo, &health);
        {
            let (health, faults) = (health.clone(), faults.clone());
            tokio::spawn(async move {
                if guarded(&faults, &health, "browser check", selfcheck::check_browser(&health)).await.is_none() {
                    health.set(omni_core::health::checks::BROWSER, one_shot_failed());
                }
            });
        }

        match health.overall() {
            omni_core::health::Health::Ok => info!("Start-up self-test passed"),
            verdict => {
                for (name, check) in health.all() {
                    if check.state != omni_core::health::Health::Ok {
                        warn!(
                            "Self-test [{name}]: {} — {}",
                            check.state.as_str(),
                            check.detail.as_deref().unwrap_or("no detail")
                        );
                    }
                }
                warn!(
                    "Start-up self-test reports {}; the daemon is running and the panel shows detail",
                    verdict.as_str()
                );
            }
        }

        // 2. Start Email Monitoring Watchdog
        // The Office 365 mailbox through Microsoft Graph; see EmailWatcher::new. Started
        // even with no mailbox configured: saving the mail settings in the admin panel
        // swaps its source (P11.11c), and until then it reports "not configured".
        {
            if !config.graph.is_configured() {
                info!("Email monitoring waits for the mailbox settings (tenant id, client id, mailbox and client secret).");
                health.set(
                    omni_core::health::checks::MAIL,
                    omni_core::health::Check::disabled("Mailbox"),
                );
            }
            let email_watcher = Arc::new(
                EmailWatcher::new(config.clone(), repo.clone())
                    .with_live_mail(live_mail.clone())
                    .with_attachments_dir(temp_path.join("attachments"))
                    .with_health(health.clone())
                    .with_task_faults(faults.clone())
                    .with_live_assist(live_llm.clone()),
            );
            let email_rx = shutdown_tx.subscribe();
            tokio::spawn(async move {
                email_watcher.start_polling_loop(email_rx).await;
            });
        }

        // 2b. LLM reachability.
        //
        // Polled rather than probed on demand, so the panel can say when it last
        // worked. Degraded, never down: the parser is deterministic-first and the
        // newsroom keeps running with the model offline — which is the whole point
        // of that constraint, and the status must not imply otherwise.
        {
            let llm_health = health.clone();
            let llm_faults = faults.clone();
            let live = live_llm.clone();
            let mut llm_rx = shutdown_tx.subscribe();

            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tokio::select! {
                        _ = llm_rx.recv() => break,
                        _ = tick.tick() => {
                            guarded(&llm_faults, &llm_health, "model check", async {
                                // The current settings each time: the panel may
                                // have changed them since the last tick.
                                let assist = live.current();
                                let check = if assist.mode() == omni_core::config::LlmMode::Off {
                                    omni_core::health::Check::disabled("LLM assist")
                                } else if assist.client().ping().await {
                                    omni_core::health::Check::ok(assist.describe())
                                } else {
                                    omni_core::health::Check::degraded(format!(
                                        "{} unreachable or key refused; parsing continues without it",
                                        assist.describe()
                                    ))
                                };
                                llm_health.set_if_changed(omni_core::health::checks::LLM, check);
                            })
                            .await;
                        }
                    }
                }
            });
        }


        // 3. Alerts beyond the open tab (P11.14): a red health line, jobs waiting for a
        // person, a silent mailbox, written to the Event Log once per transition. A console
        // run writes them to the file log only.
        {
            let (repo_alerts, health_alerts, bin_alerts) = (repo.clone(), health.clone(), bin_dir.clone());
            let mut alerts_rx = shutdown_tx.subscribe();
            let event_log = service_mode;
            let mut alerter = alerts::Alerter::new(config.alerts.waiting_for_person_mins).with_redactions(log_redactions.clone());
            let alerts_faults = faults.clone();
            let adblock_auto = config.adblock_auto_update_nightly;
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tokio::select! {
                        _ = alerts_rx.recv() => break,
                        _ = tick.tick() => {
                            // Outside the guarded body, so faults age out even while it fails.
                            health_alerts.set_if_changed(omni_core::health::checks::TASKS, alerts_faults.check(chrono::Utc::now()));
                            health_alerts.set_if_changed(omni_core::health::checks::EGRESS, omni_core::egress_proxy::check(chrono::Utc::now()));
                            guarded(&alerts_faults, &health_alerts, "alerts", async {
                                // Here, not in the scheduler loop, so a stuck scheduler still turns an overdue task amber (P17.21).
                                omni_core::maintenance::refresh_health(&repo_alerts, &health_alerts, &bin_alerts);
                                // The blocklists' age (P18.6): two file dates, so a list that goes stale shows without a restart.
                                health_alerts.set_if_changed(
                                    omni_core::health::checks::ADBLOCK,
                                    adblock_line(&repo_alerts, adblock_auto, false),
                                );
                                let waiting = match repo_alerts.jobs_waiting_for_person() {
                                    Ok(w) => Some(w),
                                    Err(e) => {
                                        warn!("Alerts: could not read the jobs waiting for a person: {e:#}");
                                        None
                                    }
                                };
                                let checks = health_alerts.all();
                                let snapshot = alerts::Snapshot {
                                    now: chrono::Utc::now(),
                                    checks: &checks,
                                    last_mail_poll: health_alerts.last_mail_poll(),
                                    started_at: health_alerts.started_at(),
                                    waiting: waiting.as_deref(),
                                };
                                for alert in alerter.tick(&snapshot) {
                                    alerts::write(&alert, event_log);
                                }
                            })
                            .await;
                        }
                    }
                }
            });
        }

        // 4. Recover jobs this host was running when it last stopped.
        //
        // Must happen before any worker starts leasing (plan P1.1, defect D-02).
        // Without it a crash during a transcode strands the job in RUNNING forever:
        // no worker owns it and no lease anybody is watching will expire.
        // A Stop meanwhile ends start-up; the next start recovers the rest (P17.20).
        let hostname = hostname_for_lease();
        // On a blocking thread: recovery looks at the watchfolder, which may be a slow share.
        // A row that cannot be recovered is tried again before the workers start (P17.6).
        let recovery = recover_with_retries(
            || {
                let (repo, hostname) = (repo.clone(), hostname.clone());
                async move {
                    tokio::task::spawn_blocking(move || repo.recover_on_startup_report(&hostname))
                        .await
                        .map_err(|e| anyhow::anyhow!("orphan recovery did not finish: {e}"))?
                }
            },
            RECOVERY_TRIES,
            RECOVERY_PAUSE,
            RECOVERY_BUDGET,
        )
        .await;
        match recovery {
            Ok(r) => {
                if r.requeued + r.finished + r.reviewed + r.skipped == 0 && r.failed.is_empty() {
                    info!("No orphaned jobs to recover.");
                }
                if r.skipped > 0 {
                    info!("{} orphaned job(s) changed while they were being recovered (cancelled, or taken up again); left as they are.", r.skipped);
                }
                if r.requeued + r.finished + r.reviewed > 0 {
                    warn!(
                        "Recovered {} orphaned job(s) from a previous run: {} requeued, {} finished as delivered, {} sent to review.",
                        r.requeued + r.finished + r.reviewed,
                        r.requeued,
                        r.finished,
                        r.reviewed
                    );
                }
                if !r.failed.is_empty() {
                    let rows = r.failed.iter().map(|(id, reason)| format!("#{id}: {reason}")).collect::<Vec<_>>().join("; ");
                    error!(
                        "{} job(s) could not be recovered after the restart ({rows}); they stay RUNNING until the lease reaper takes them",
                        r.failed.len()
                    );
                }
            }
            Err(e) => error!("Orphan recovery failed: {e:?}"),
        }

        // 4b. Maintenance scheduler (plan P6.6).
        //
        // Replaces `if now.format("%H") == "03"` inside an hourly tick, which could
        // not express a time off the hour, could not notice a run missed while the
        // machine was off, and recorded nothing about whether last night worked.
        // After recovery, so a task due at start (a VACUUM) never holds the write
        // lock while recovery waits out its busy timeout (P17.21d).
        {
            let specs = omni_core::scheduler::default_tasks();
            repo.ensure_scheduled_tasks(&specs)
                .context("Failed registering the maintenance tasks")?;
            // The `maintenance` and `database` lines from what the tasks did before this start (P11.13).
            omni_core::maintenance::refresh_health(&repo, &health, &bin_dir);

            let repo_sched = repo.clone();
            let mut sched_rx = shutdown_tx.subscribe();
            let ctx = MaintenanceContext {
                bin_dir: bin_dir.clone(),
                temp_path: temp_path.clone(),
                paths: paths.clone(),
                db_path: db_path.clone(),
                ytdl_channel: config.ytdl_channel.clone(),
                ytdl_enabled: config.ytdl_auto_update_nightly,
                adblock_enabled: config.adblock_auto_update_nightly,
                gate: update_gate.clone(),
                retention_days: config.retention_days.max(1),
                archive: delivery_paths.clone(),
                mail_text_retention_days: config.mail_text_retention_days.max(1),
                health: health.clone(),
                canary: canary_env.clone(),
                evidence_days: config.repair.evidence_days.max(1),
                evidence_max_bytes: config.repair.evidence_max_mb.saturating_mul(1024 * 1024),
                log_max_total_mb: config.log.max_total_mb,
                early_ytdl: early_ytdl.clone(),
                mail: live_mail.clone(),
                performance: Some(performance_state),
            };
            let mut early_ytdl_rx = early_ytdl_rx;
            let sched_faults = faults.clone();

            tokio::spawn(async move {
                // A minute is fine: these tasks are nightly, and the cost of a tick
                // is one indexed query against four rows.
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                let mut jars_seen = None;
                loop {
                    tokio::select! {
                        _ = sched_rx.recv() => break,
                        _ = tick.tick() => {
                            guarded(&sched_faults, &ctx.health, "scheduler", async {
                                omni_core::cookies::refresh_health_if_changed(&repo_sched, &ctx.health, &mut jars_seen);
                                // Every tick, the first one at start (P17.21): this loop runs one task at a
                                // time, so no claim it made is still running when this looks.
                                rearm_cut_short_runs(&repo_sched, &specs);
                                run_due_tasks(&repo_sched, &specs, &ctx).await;
                            })
                            .await;
                        }
                        // In this loop, so never beside a nightly task; a request that waited
                        // for one is dropped by the 6-hour rule (P11.4d).
                        Some(platform) = early_ytdl_rx.recv() => {
                            guarded(
                                &sched_faults,
                                &ctx.health,
                                "scheduler",
                                ctx.early_ytdl
                                    .run_requested(&repo_sched, platform, chrono::Utc::now(), |drain| early_ytdl_update(&repo_sched, &ctx, drain)),
                            )
                            .await;
                        }
                    }
                }
            });
        }

        // 5. Sweep scratch directories left behind by jobs that are no longer
        // running. On a newsroom machine these are gigabytes of source media.
        // A finished video that waits for the watchfolder (P11.2a) is kept.
        match startup_sweep(&repo, &temp_path.join("jobs")).await {
            Ok(0) => {}
            Ok(removed) => info!("Swept {removed} orphaned job workspace(s) from temp/jobs."),
            Err(e) => warn!("Could not list running jobs for the temp sweep: {e:?}"),
        }
        // Long videos kept for the desk's choice, and source previews (P23.3).
        {
            let (repo, temp) = (repo.clone(), temp_path.clone());
            if let Ok(removed @ 1..) = tokio::task::spawn_blocking(move || omni_core::clip::sweep(&repo, &temp, std::time::SystemTime::now())).await {
                info!("Swept {removed} folder(s) of kept long videos and previews from temp.");
            }
        }

        // 5b. Leftover staging files of copies a crash interrupted, in the watchfolder
        // itself (top level, only our own `.name.mxf.tmp` and probe names, 10 minutes old).
        // Waited for at most 15 s (P17.20); one that runs longer finishes on the blocking pool.
        {
            let wf = watchfolder_path.clone();
            match omni_core::selftest::on_blocking_thread(omni_core::selftest::WATCHFOLDER_PROBE_TIMEOUT, move || {
                omni_broadcast::delivery::sweep_stale_staging(&wf)
            })
            .await
            {
                Some(0) => {}
                Some(n) => info!("Removed {n} stale staging file(s) from the watchfolder."),
                None => warn!("The watchfolder staging sweep did not finish within 15 s; it goes on in the background"),
            }
        }
        sweep_ingest_copy_folder(&config.experimental).await;

        // 6. Lease reaper: requeue jobs whose owner died without releasing them.
        {
            let repo_reaper = repo.clone();
            // The worker loop's own: a job a run here still works on is not given away (P25.8).
            let reaper_busy = busy_jobs.clone();
            let queue_health = health.clone();
            let reaper_temp = temp_path.clone();
            let reaper_desks = desks.clone();
            let mut reaper_rx = shutdown_tx.subscribe();
            let reaper_faults = faults.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(LEASE_REAP_INTERVAL);
                loop {
                    tokio::select! {
                        _ = reaper_rx.recv() => break,
                        _ = interval.tick() => {
                            guarded(&reaper_faults, &queue_health, "queue reaper", async {
                                // On a blocking thread: the reaper looks at the watchfolder for up to
                                // 15 s per delivery marker (P17.6). Awaited here, so ticks never overlap;
                                // a panic there is raised again here, for the guard to note.
                                let (reap_repo, reap_busy) = (repo_reaper.clone(), reaper_busy.clone());
                                match joined(tokio::task::spawn_blocking(move || reap_repo.reap_expired_leases_except(&reap_busy)).await) {
                                    Ok(Ok((0, 0))) => {}
                                    Ok(Ok((requeued, review))) => warn!(
                                        "Lease reaper: {requeued} job(s) requeued, {review} sent to review"
                                    ),
                                    Ok(Err(e)) => error!("Lease reaper failed: {e:?}"),
                                    Err(e) => error!("Lease reaper did not finish: {e:?}"),
                                }
                                // Before the held sweep, whose panic ends the tick (P17.6).
                                match repo_reaper.queue_watch(chrono::Utc::now()) {
                                    Ok(w) => {
                                        let was_degraded = queue_health
                                            .get(omni_core::health::checks::QUEUE)
                                            .is_some_and(|c| c.state == omni_core::health::Health::Degraded);
                                        queue_health.set_if_changed(
                                            omni_core::health::checks::QUEUE,
                                            queue_check(&w, was_degraded),
                                        );
                                    }
                                    Err(e) => warn!("Queue check could not read the queue: {e:?}"),
                                }
                                // Videos held for approval (P10.5): their clocks run only while an MCR
                                // desk has been connected (P11.10); then expire, supersede, tidy.
                                let (sweep_repo, sweep_temp, sweep_desks) = (repo_reaper.clone(), reaper_temp.clone(), reaper_desks.clone());
                                match joined(tokio::task::spawn_blocking(move || {
                                    // A failed accounting expires nothing this tick (P11.10b).
                                    omni_core::held::reaper_tick(&sweep_repo, &sweep_temp, &sweep_desks, chrono::Utc::now(), held_clock_max_gap())
                                })
                                .await)
                                {
                                    Ok(Ok(r)) if r.is_empty() => {}
                                    Ok(Ok(r)) => info!(
                                        "Held-video sweep: {} expired, {} superseded, {} forgotten, {} stray folder(s) removed",
                                        r.expired.len(), r.superseded.len(), r.forgotten.len(), r.dirs_removed
                                    ),
                                    Ok(Err(e)) => warn!("Held-video sweep failed: {e:?}"),
                                    Err(e) => warn!("Held-video sweep did not finish: {e:?}"),
                                }
                            })
                            .await;
                        }
                    }
                }
            });
        }

        // 6b. Share watch (P11.2a): the watchfolder is looked at every 30 s, so a
        // video that waits for it is delivered soon after it answers again, and the
        // `watchfolder` line says while it does not. While it answers the look is
        // read-only (nothing is written into the watchfolder); once it does not (a
        // failed look, a failed start-up probe, a delivery that found it
        // unreachable) the write probe runs, and only a passing one reopens it. A
        // look that does not answer in 15 s counts as not reachable; one still
        // hanging is not started twice.
        {
            // The folder in use at each look: a watchfolder changed from the panel (P13.2) is
            // the one watched from the next tick, and the old one is never looked at again.
            let (state, wf_health, wf_paths) = (watchfolder_state.clone(), health.clone(), delivery_paths.clone());
            let mut watch_rx = shutdown_tx.subscribe();
            let watch_faults = faults.clone();
            tokio::spawn(async move {
                use omni_core::selftest::ShareCheck;
                let mut tick = tokio::time::interval(omni_core::selftest::WATCHFOLDER_PROBE_EVERY);
                tick.tick().await; // the start-up self-test has just probed
                let mut probe: Option<(ShareCheck, tokio::task::JoinHandle<Result<(), String>>)> = None;
                loop {
                    tokio::select! {
                        _ = watch_rx.recv() => break,
                        _ = tick.tick() => {
                            guarded(&watch_faults, &wf_health, "share watch", async {
                                let wf = wf_paths.watchfolder();
                                let (check, mut running) = match probe.take() {
                                    Some((check, p)) if !p.is_finished() => (check, p),
                                    _ => {
                                        let (path, check) = (wf.clone(), ShareCheck::for_state(state.reachable()));
                                        (check, tokio::task::spawn_blocking(move || check.run(&path)))
                                    }
                                };
                                let answered = tokio::time::timeout(omni_core::selftest::WATCHFOLDER_PROBE_TIMEOUT, &mut running).await;
                                let result = match answered {
                                    Ok(Ok(r)) => Some(r),
                                    Ok(Err(e)) => Some(Err(format!("the check did not finish: {e}"))),
                                    Err(_) => {
                                        probe = Some((check, running));
                                        None
                                    }
                                };
                                let was = state.reachable();
                                let now = omni_core::selftest::record_watchfolder(&wf_health, &state, &wf, check, result.as_ref());
                                if was != now {
                                    if now {
                                        info!("The watchfolder answers again; videos waiting for it are delivered");
                                    } else {
                                        warn!("The watchfolder does not answer; finished videos wait for it");
                                    }
                                }
                            })
                            .await;
                        }
                    }
                }
            });
        }

        // 6c. Disk sampler (P17.12): the free space of temp, the watchfolder and the
        // archive is read every 15 s on the blocking pool, under a 15 s limit ("Blocking
        // work … goes through `spawn_blocking`; never `block_on` inside an async
        // context"), and every frequent reader takes its last figures, so a share that
        // hangs holds up no runtime thread. A volume that has not answered for a minute
        // is unknown, and unknown never stops a lease. It only reads: nothing is
        // written into the watchfolder. The paths in use at each tick: a watchfolder or
        // archive changed from the panel (P13.2) is sampled from the next one.
        {
            let (paths, temp, archive_at_start) = (delivery_paths.clone(), temp_path.clone(), archive_settings.clone());
            let volumes = move || {
                use omni_core::disk_watch::Volume;
                let now = paths.current();
                let mut v = vec![(Volume::Temp, temp.clone()), (Volume::Watchfolder, now.watchfolder)];
                let archive = now.archive.unwrap_or_else(|| archive_at_start.clone());
                // An archive in conflict with the watchfolder is never purged, so its volume is not read.
                if archive.purges() {
                    v.push((Volume::Archive, archive.root));
                }
                v
            };
            let mut sampler = omni_core::disk_watch::DiskSampler::new(disk_watch.clone());
            // Once before the worker loop, so its first pass has figures; longer only on a share that hangs.
            sampler.sample(&volumes()).await;
            let mut disk_rx = shutdown_tx.subscribe();
            let (disk_faults, disk_health) = (faults.clone(), health.clone());
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(omni_core::disk_watch::SAMPLE_EVERY);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await; // just sampled
                loop {
                    tokio::select! {
                        _ = disk_rx.recv() => break,
                        _ = tick.tick() => {
                            guarded(&disk_faults, &disk_health, "disk watch", sampler.sample(&volumes())).await;
                        }
                    }
                }
            });
        }

        // 7. Worker pool.
        //
        // Capacity is acquired *before* leasing (plan P1.1, defect D-01). The old
        // loop leased first and then waited on the semaphore, so with two workers
        // and twenty pending jobs, eighteen sat in DOWNLOADING with nobody working
        // on them -- and the MCR panel showed eighteen phantom downloads while the
        // operator waited for files that were not being made.
        //
        // Two limits (plan P1.13): `max_concurrent_downloads` jobs fetching
        // their source, and the engine's encoder slots. A job hands its download
        // slot back once its source is on disk, so the next download starts
        // while it waits for an encoder. Jobs in flight are capped at downloads
        // + encoders, so downloads run ahead of the encoders by a bounded amount.
        // The download slots are the engine's: its second route's download
        // takes from the same ones (P17.38).
        let max_concurrency = config.max_concurrent_downloads.clamp(1, 10);
        let max_encoders = config.max_concurrent_transcodes.clamp(1, 8);
        let semaphore = broadcast_engine.download_permits();
        let in_flight = Arc::new(Semaphore::new(max_concurrency + max_encoders));
        let mut worker_rx = shutdown_tx.subscribe();
        let repo_worker = repo.clone();
        let busy_worker = busy_jobs.clone();
        let engine_worker = broadcast_engine.clone();
        let worker_hostname = hostname.clone();
        let worker_gate = update_gate.clone();
        let worker_encoder_ok = encoder_ok.clone();
        let worker_health = health.clone();
        // Read again for every lease: the panel may have changed them (P13.2).
        let worker_delivery = delivery_paths.clone();
        let worker_watchfolder_state = watchfolder_state.clone();
        let worker_temp = temp_path.clone();
        let worker_archive_at_start = archive_settings.clone();
        let worker_disks = disk_watch.clone();
        // The LLM rung of the repair ladder (P10.12): both the switch and a model name,
        // never the mail model. Endpoint, key and auth are the `llm` section's.
        let repair_llm_cfg = repair::LlmCfg {
            enabled: config.repair.llm_enabled,
            model: config.repair.llm_model.clone().map(|m| m.trim().to_string()).filter(|m| !m.is_empty()),
            timeout: Duration::from_secs(config.repair.llm_timeout_secs.clamp(5, 600)),
            max_calls_per_day: config.repair.llm_max_calls_per_day,
        };
        if config.repair.llm_enabled && repair_llm_cfg.model.is_none() {
            warn!("repair.llm_enabled is on but repair.llm_model is not set: the repair model rung stays off");
        }
        // The ladder's candidates do not take the second route (P11.6): the ladder has its own
        // budget and its own next candidate. A clone shares every slot, the pacer and the stop flag.
        let ladder_engine = Arc::new((*broadcast_engine).clone().with_second_route(false));
        let mut repair_env = repair::RealEnv::new(ladder_engine, repair_ffprobe.clone(), ytdl_path.clone(), repair_ffmpeg.clone()).with_source_titles();
        if let (true, Some(model)) = (repair_llm_cfg.active(), repair_llm_cfg.model.as_deref()) {
            let client_cfg = omni_core::config::LlmConfig { timeout_secs: repair_llm_cfg.timeout.as_secs(), ..config.llm.clone() };
            let client = omni_email::llm::LlmClient::from_settings(&config.llm.endpoint, model, &client_cfg)
                .with_reasoning_effort(config.repair.llm_reasoning_effort.clone());
            info!("Repair model rung on: model {model}, at most {} call(s) a day", repair_llm_cfg.max_calls_per_day);
            repair_env = repair_env.with_model(repair::LlmModel::new(client, config.repair.llm_max_tokens));
        }
        let worker_repair = Arc::new(repair::RepairCtx {
            repo: repo.clone(),
            cfg: repair::RepairCfg {
                mode: config.repair.mode,
                // Shared with the panel, whose switch to `hold` takes effect at the next job (P11.9).
                live: Some(repair_live_mode.clone()),
                budget: Duration::from_secs(config.repair.budget_secs),
                hold_hours: config.repair.hold_hours,
                held_max_bytes: config.repair.held_max_gb.saturating_mul(1024 * 1024 * 1024),
                auto_deliver_after_approvals: config.repair.auto_deliver_after_approvals.max(0),
                auto_approve: config.repair.auto_approve,
                llm: repair_llm_cfg,
                egress_allow: config.security.egress_allow_networks(),
            },
            env: Arc::new(repair_env),
        });
        // The overnight self-heal (P10.14) probes with the same ladder world as the workers.
        canary_env.set_heal(worker_repair.clone());
        url_tester.set_ctx(worker_repair.clone());
        let worker_canary = canary_env.clone();
        // The job runs (P11.8): lease heartbeat, release on every exit, and the
        // `workers` line for runs that hit an internal error.
        let worker_ctx = worker::JobRunCtx::new(repo_worker.clone(), engine_worker.clone(), worker_health.clone());
        worker_health.set(omni_core::health::checks::WORKERS, omni_core::health::Check::ok("running"));

        // Not under `guarded` (it holds permits across awaits): its handle is kept,
        // and a loop that ends without a stop request ends the daemon (P17.3).
        let worker_loop = tokio::spawn(async move {
            info!("Queue worker pool active ({max_concurrency} downloads, {max_encoders} encoders)");
            let mut worker_seq: u64 = 0;

            loop {
                // Capacity first. This await is where an idle daemon sits.
                let mut permit = tokio::select! {
                    _ = worker_rx.recv() => {
                        info!("Worker pool shutting down.");
                        break;
                    }
                    p = async {
                        let job_slot = in_flight.clone().acquire_owned().await?;
                        // A download slot only if one is free right now: an
                        // approved held video is delivered without downloading
                        // and must not queue behind other people's downloads.
                        let download_slot = semaphore.clone().try_acquire_owned().ok();
                        Ok::<_, tokio::sync::AcquireError>((job_slot, download_slot))
                    } => match p {
                        Ok(p) => p,
                        Err(_) => break,
                    },
                };

                worker_seq += 1;

                // The start-up test could not make a compliant file with these
                // tools. Leasing now would only turn every waiting job into a
                // transcode failure for MCR to retry one by one; they wait instead.
                if !worker_encoder_ok.load(std::sync::atomic::Ordering::SeqCst) {
                    drop(permit);
                    tokio::select! {
                        _ = worker_rx.recv() => break,
                        _ = tokio::time::sleep(Duration::from_secs(10)) => continue,
                    }
                }

                // Under STOP_DISK_GB free, no new job starts (plan P1.4): the
                // `disk` check goes red and the queue waits until there is room
                // again, rather than every job failing in turn mid-encode.
                // Short of room on the archive's own volume, or on temp's when they
                // are the same, the oldest archived days go first (P1.7): a kept
                // source must never be the reason a newsroom job waits. Runs with
                // the archive switched off too, so old archives still give way.
                // The figures are the disk sampler's (6c, P17.12): this pass asks no
                // volume. The relief starts only when they say it is low (unknown:
                // not low), and then reads the space live as it frees it.
                use omni_core::disk_watch::Volume;
                let worker_archive = worker_delivery.current().archive.unwrap_or_else(|| worker_archive_at_start.clone());
                let low = (omni_core::selftest::LOW_DISK_GB * 1024.0 * 1024.0 * 1024.0) as u64;
                let is_low = |v: Volume| worker_disks.free(v).is_some_and(|free| free < low);
                if worker_archive.purges() && (is_low(Volume::Archive) || (archive_shares_temp && is_low(Volume::Temp))) {
                    let (a, temp) = (worker_archive.clone(), worker_temp.clone());
                    let shares = archive_shares_temp;
                    let _ = tokio::task::spawn_blocking(move || {
                        let temp_free = || omni_core::selftest::disk_space(&temp).map(|(free, _)| free);
                        omni_core::archive::relieve_low_disk(
                            &a.root,
                            low,
                            || omni_core::selftest::disk_space(&a.root).map(|(free, _)| free),
                            shares.then_some(&temp_free as &dyn Fn() -> Option<u64>),
                        )
                    })
                    .await;
                }
                omni_core::selftest::check_archive(
                    &worker_health,
                    &worker_archive,
                    archive_separate,
                    worker_disks.free(Volume::Archive),
                );
                // A video that waits for the watchfolder (P11.2a) still goes then: it
                // needs no temp space, and delivering it is what frees some.
                let disk_ok = omni_core::selftest::record_disks(
                    &worker_health,
                    worker_disks.free(Volume::Temp),
                    worker_disks.free(Volume::Watchfolder),
                );

                // A tool swap is pending: hold off rather than lease a job whose
                // downloader is about to be replaced underneath it. The pass is
                // taken *before* leasing, so there is no window where a job is
                // owned but uncounted.
                let Some(gate_pass) = worker_gate.try_enter() else {
                    drop(permit);
                    tokio::select! {
                        _ = worker_rx.recv() => break,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                    }
                };

                let owner = format!("{worker_hostname}:{}:{worker_seq}", std::process::id());
                // A video that waits for the watchfolder is leased only while it answers (P11.2a).
                let deliver_ok = worker_watchfolder_state.reachable();

                let leased = match lease_now(&repo_worker, &engine_worker.pacer(), &owner, disk_ok, permit.1.is_some(), deliver_ok) {
                    // Every download slot is busy and nothing deliver-only is ready:
                    // anything else waits briefly for a slot.
                    Ok(None) if disk_ok && permit.1.is_none() => {
                        match tokio::time::timeout(Duration::from_secs(1), semaphore.clone().acquire_owned()).await {
                            Ok(Ok(slot)) => {
                                permit.1 = Some(slot);
                                lease_now(&repo_worker, &engine_worker.pacer(), &owner, true, true, worker_watchfolder_state.reachable())
                            }
                            Ok(Err(_)) => break,
                            Err(_) => {
                                drop(permit);
                                continue;
                            }
                        }
                    }
                    other => other,
                };
                let job = match leased {
                    Ok(Some(job)) => job,
                    Ok(None) if !disk_ok => {
                        // Under STOP_DISK_GB and no waiting delivery: wait for room, as before.
                        drop(permit);
                        tokio::select! {
                            _ = worker_rx.recv() => break,
                            _ = tokio::time::sleep(Duration::from_secs(30)) => continue,
                        }
                    }
                    Ok(None) => {
                        // Nothing ready. Release the permit and idle with jitter so
                        // several workers do not wake in lockstep and hammer SQLite.
                        drop(permit);
                        // An internal error ages out of the `workers` line on a quiet day too.
                        worker_ctx.refresh_health();
                        let jitter = Duration::from_millis(1000 + (worker_seq % 5) * 100);
                        tokio::select! {
                            _ = worker_rx.recv() => break,
                            _ = tokio::time::sleep(jitter) => continue,
                        }
                    }
                    Err(e) => {
                        error!("Failed leasing a job: {e:?}");
                        drop(permit);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                };

                worker_ctx.refresh_health();
                let ctx = worker_ctx.clone();
                let eng = engine_worker.clone();
                let rep = repo_worker.clone();
                let evidence_dir = worker_temp.join("evidence");
                let job_health = worker_health.clone();
                let job_canary = worker_canary.clone();
                let job_repair = worker_repair.clone();
                let job_healer = ytdl_healer.clone();
                let (job_slot, download_slot) = permit;
                let leased = worker::LeasedJob {
                    job_id: job.id,
                    owner: owner.clone(),
                    busy: busy_worker.guard(job.id, &owner),
                    gate_pass,
                    job_slot,
                    download_slot,
                };

                tokio::spawn(async move {
                    worker::run_leased_job(&ctx, leased, move |cancel| async move {
                        run_job(&rep, &eng, &owner, job, cancel, &evidence_dir, &job_repair, &job_health, &job_canary).await
                    })
                    .await;
                    // A job that ran with yt-dlp gone from bin\ asks for it back (P18.5 G1).
                    if let Some(healer) = &job_healer {
                        healer.after_job();
                    }
                });
            }
        });
        Ok::<_, anyhow::Error>((worker_loop, broadcast_engine))
    }))
    .await;
    let (mut worker_loop, broadcast_engine) = match started {
        Some(started) => started?,
        None => {
            info!("Stop asked during start-up: the daemon stops before any job is leased; start-up recovery runs at the next start if it did not finish");
            let _ = shutdown_tx.send(());
            return Ok(());
        }
    };

    info!("OmniDownloader daemon running. Press Ctrl+C to terminate.");

    // Wait for shutdown signal, or for the queue worker loop to stop by itself (P17.3).
    let worker_loop_failure = match wait_for_stop(&mut stop, &mut worker_loop).await {
        DaemonStop::Requested => None,
        DaemonStop::WorkerLoop(reason) => {
            // Without it no job is leased again: stop, so Windows starts the
            // service again and start-up recovery judges the jobs that were running.
            error!("The queue worker loop stopped: {reason}. The daemon stops so that it is started again.");
            health.set(
                omni_core::health::checks::WORKERS,
                omni_core::health::Check::down(format!("the queue worker loop stopped: {reason}")),
            );
            Some(reason)
        }
    };

    // First, so no job still encoding starts a copy the stop below would cut.
    broadcast_engine.stop_new_deliveries();
    let _ = shutdown_tx.send(());
    tokio::time::sleep(Duration::from_millis(800)).await;
    // A job already delivering is let finish: dropped mid-copy it leaves its
    // `.slug.mxf.tmp`, which takes the slug from its own re-run (`_2`), and
    // dropped after the rename it is requeued and delivered twice (P2.15).
    // A database error counts as delivering: one failed read must not end the wait.
    let stuck = wait_for_deliveries(&busy_jobs, |id| match repo.get_job(id) {
        Ok(row) => row.map(|j| (j.status, j.stage)),
        Err(_) => Some((JobStatus::Running, JobStage::Deliver)),
    }, SHUTDOWN_DELIVERY_BUDGET).await;
    if stuck > 0 {
        warn!("{stuck} job(s) still delivering after {} s; stopping anyway", SHUTDOWN_DELIVERY_BUDGET.as_secs());
    }
    // The rest stay RUNNING under this host's lease: their tools die with the
    // process (job object) and the next start's recovery requeues them.
    let left = busy_jobs.len();
    if left > 0 {
        info!("{left} job(s) in flight are left to start-up recovery");
    }
    if let Some(reason) = worker_loop_failure {
        // Under the service this ends as a failure (exit code 1), and Windows starts it again (P17.2).
        return Err(anyhow::anyhow!("the queue worker loop stopped: {reason}"));
    }
    info!("OmniDownloader shutdown complete. Goodbye!");

    Ok(())
}

/// Why `run_daemon`'s wait ended (P17.3).
#[derive(Debug, PartialEq, Eq)]
enum DaemonStop {
    /// Ctrl+C or the service's stop.
    Requested,
    /// The queue worker loop ended by itself, and why.
    WorkerLoop(String),
}

/// Wait for `stop`, or for the queue worker loop to end. A stop that is ready
/// wins over a loop that ended at the same moment (`biased`): a normal stop
/// must never be reported as a failure.
async fn wait_for_stop(stop: impl std::future::Future<Output = ()>, workers: &mut tokio::task::JoinHandle<()>) -> DaemonStop {
    tokio::select! {
        biased;
        _ = stop => DaemonStop::Requested,
        joined = workers => DaemonStop::WorkerLoop(worker_loop_stop_reason(joined)),
    }
}

/// The run's one stop (P17.20): Ctrl+C, or under the service its Stop. A
/// closed channel counts as a stop, as before. `recv` and `ctrl_c` are
/// cancel-safe, so one pinned future serves every wait of the run in turn.
async fn stop_asked(service: Option<&mut tokio::sync::mpsc::Receiver<()>>) {
    match service {
        Some(rx) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("Ctrl+C received. Initiating graceful shutdown...");
                }
                _ = rx.recv() => {
                    info!("Windows Service Control Manager shutdown requested.");
                }
            }
        }
        None => {
            let _ = tokio::signal::ctrl_c().await;
            info!("Ctrl+C received. Initiating graceful shutdown...");
        }
    }
}

/// `Some` of the phase's result, or `None` once `stop` is ready first (P17.20);
/// a stop that is ready wins (`biased`). The phase is dropped where it waits; a
/// blocking task it started runs on to its end.
async fn unless_stopped<T>(stop: impl std::future::Future<Output = ()>, phase: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        _ = stop => None,
        done = phase => Some(done),
    }
}

/// What ended the queue worker loop, for the log, the `workers` line and the error.
fn worker_loop_stop_reason(joined: Result<(), tokio::task::JoinError>) -> String {
    match joined {
        Ok(()) => "it returned without a stop being asked for".to_string(),
        Err(e) if e.is_panic() => format!("internal error (panic): {}", omni_core::task_faults::panic_text(e.into_panic().as_ref())),
        Err(_) => "it was cancelled".to_string(),
    }
}

/// How many times start-up recovery is tried while a row cannot be recovered (P17.6).
const RECOVERY_TRIES: u32 = 6;
/// The pause between two tries of start-up recovery.
const RECOVERY_PAUSE: Duration = Duration::from_secs(10);
/// No try of start-up recovery starts after this: the workers and the reaper do not run while it lasts; a stop is heard (P17.20).
const RECOVERY_BUDGET: Duration = Duration::from_secs(60);
/// How long the service's runtime waits for its tasks after the daemon has
/// returned (P2.15); part of the stop `omni_service::PRESHUTDOWN_TIMEOUT` covers.
pub(crate) const RUNTIME_SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);

/// A blocking task's join result with its panic raised again on this task, so
/// the `guarded(…)` around it notes it (P17.6); a cancelled join stays an `Err`.
fn joined<T>(r: Result<T, tokio::task::JoinError>) -> Result<T, tokio::task::JoinError> {
    match r {
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        other => other,
    }
}

/// Start-up recovery, tried again while it fails or leaves a row unrecovered
/// (P17.6), at most `tries` times with `pause` between, and no try starts once
/// `budget` has passed since the first one started (a pause that would end after
/// it is not taken). A later try sees only the rows still RUNNING, so trying
/// again is safe. `requeued`, `finished`, `reviewed` and `skipped` are summed over the tries,
/// `found` is the first report's, `failed` the last try's; after the last try its
/// result is returned as it is.
async fn recover_with_retries<F, Fut>(
    mut attempt: F,
    tries: u32,
    pause: Duration,
    budget: Duration,
) -> Result<omni_core::repository::Recovery>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<omni_core::repository::Recovery>>,
{
    let tries = tries.max(1);
    let started = tokio::time::Instant::now();
    let (mut requeued, mut finished, mut reviewed, mut skipped, mut found) = (0usize, 0usize, 0usize, 0usize, None);
    let mut tried = 0u32;
    loop {
        tried += 1;
        let result = attempt().await.map(|r| {
            requeued += r.requeued;
            finished += r.finished;
            reviewed += r.reviewed;
            skipped += r.skipped;
            let found = *found.get_or_insert(r.found);
            omni_core::repository::Recovery { found, requeued, finished, reviewed, skipped, failed: r.failed }
        });
        match &result {
            Ok(r) if r.failed.is_empty() => return result,
            Ok(r) => warn!(
                "Orphan recovery, try {tried} of {tries}: {} job(s) could not be recovered: {}",
                r.failed.len(),
                r.failed.iter().map(|(id, reason)| format!("#{id}: {reason}")).collect::<Vec<_>>().join("; ")
            ),
            Err(e) => warn!("Orphan recovery, try {tried} of {tries}, failed: {e:#}"),
        }
        if tried >= tries || started.elapsed() + pause > budget {
            return result;
        }
        tokio::time::sleep(pause).await;
    }
}

/// A one-shot start-up check whose run hit an internal error (P17.3): its line
/// must not stay on its start-up placeholder.
fn one_shot_failed() -> omni_core::health::Check {
    omni_core::health::Check::degraded("could not be checked: internal error, see the log")
}

/// The «pinned tools» line from its blocking check (P18.25): a check that
/// panicked is amber, never the "checking…" placeholder left for ever.
fn pinned_tools_line(joined: Result<omni_core::health::Check, tokio::task::JoinError>) -> omni_core::health::Check {
    joined.unwrap_or_else(|e| {
        error!("The pinned-tools check could not run: {e}");
        one_shot_failed()
    })
}

/// A ready video waiting, or one step running, longer than this is a warning.
const QUEUE_SLOW_SECS: i64 = 30 * 60;

/// Once degraded, the check recovers only when both measures are under this,
/// so a backlog hovering near 30 min does not alarm on every edge.
const QUEUE_RECOVER_SECS: i64 = 25 * 60;

/// Install the global metrics recorder for `GET /metrics` (P6.5). A failure is
/// logged and leaves the route a 404: the daemon runs the same without metrics.
fn install_metrics_recorder() -> Option<metrics_exporter_prometheus::PrometheusHandle> {
    use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
    let builder = match PrometheusBuilder::new().set_buckets_for_metric(
        Matcher::Full("omni_stage_duration_seconds".to_string()),
        &[1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0],
    ) {
        Ok(b) => b,
        Err(e) => {
            warn!("Metrics: bad histogram buckets, /metrics stays off: {e}");
            return None;
        }
    };
    match builder.install_recorder() {
        Ok(handle) => {
            info!("Metrics: GET /metrics is on");
            Some(handle)
        }
        Err(e) => {
            warn!("Metrics: could not start the recorder, /metrics stays off: {e}");
            None
        }
    }
}

/// The `queue` health check (plan P7.19). Never `down`: a slow queue is a warning.
/// The longest time between two reaper ticks that still counts against a held
/// video's approval clock (P11.10): three ticks. A longer gap (the daemon was
/// stopped, the machine slept) is time no desk could have seen it.
fn held_clock_max_gap() -> chrono::Duration {
    chrono::Duration::from_std(worker::LEASE_REAP_INTERVAL * 3).unwrap_or_else(|_| chrono::Duration::minutes(3))
}

fn queue_check(w: &omni_core::models::QueueWatch, was_degraded: bool) -> omni_core::health::Check {
    use omni_core::health::Check;
    let limit = if was_degraded { QUEUE_RECOVER_SECS } else { QUEUE_SLOW_SECS };
    let counts = format!("{} waiting, {} running", w.waiting, w.running);
    let mut problems = Vec::new();
    if let Some(secs) = w.oldest_ready_wait_secs.filter(|s| *s > limit) {
        problems.push(format!("a video has waited {} min", secs / 60));
    }
    if let Some((id, stage, secs)) = w.longest_step.as_ref().filter(|(_, _, s)| *s > limit) {
        problems.push(format!("job #{id} has been in {stage} for {} min", secs / 60));
    }
    if problems.is_empty() {
        Check::ok(counts)
    } else {
        Check::degraded(format!("{}; {counts}", problems.join("; ")))
    }
}

/// Host component of a lease owner string.
///
/// Recovery only requeues jobs whose owner starts with this host, so two
/// daemons sharing a database never steal each other's work.
fn hostname_for_lease() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-host".to_string())
}

/// The ffmpeg the daemon runs: `config.json`'s path, else `bin/`'s. Every
/// yt-dlp run is handed the same one for its merge (P11.4e).
pub(crate) fn resolve_ffmpeg(config: &AppConfig, dep_mgr: &DependencyManager) -> PathBuf {
    config
        .ffmpeg_path
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| dep_mgr.find_binary("ffmpeg"))
        .unwrap_or_else(|| dep_mgr.unresolved_path("ffmpeg"))
}

/// One nightly yt-dlp update: verify, wait for the pool, swap (plan P2.9).
///
/// Every step can decline without consequence. A checksum mismatch, a pool that
/// will not drain, a failed rename — each leaves the working binary in place
/// and tries again the following night. Late is fine; a half-installed
/// downloader in the middle of a news cycle is not.
async fn nightly_ytdl_update(
    dep_mgr: &DependencyManager,
    channel: &str,
    gate: &UpdateGate,
    repo: &Repository,
    pacer: &omni_broadcast::pacing::HostPacer,
    ffmpeg: Option<&std::path::Path>,
    drain: Duration,
) -> early_update::UpdateRun {
    use early_update::UpdateRun;
    use omni_core::scheduler::TaskOutcome;

    info!("Running scheduled nightly yt-dlp update check...");

    // The one swapper at a time (the admin's Install, the legacy routes, Deno): staging
    // shares `yt-dlp.staged`, and the gate has one flag.
    let mut swap = gate.lock_swaps().await;
    let staged = match dep_mgr.stage_ytdl(channel).await {
        Ok(s) => s,
        Err(e) => {
            // Includes a checksum mismatch, which is the case the old code
            // would have installed silently.
            warn!("Nightly yt-dlp update not installed: {e:#}");
            let _ = repo.log_audit("WARN", "SYSTEM", &format!("yt-dlp update skipped: {e}"));
            // A build that was fetched and does not start (P18.5 G3) is not
            // fetched again 2 h later; a download that failed is (G5).
            return if e.downcast_ref::<omni_core::dependencies::StagedBuildRejected>().is_some() {
                UpdateRun::failed("the new build does not start", early_update::UpdateFailure::Rejected)
            } else {
                UpdateRun::failed("not downloaded or not verified", early_update::UpdateFailure::Download)
            };
        }
    };

    // A build the self-check already rolled back is not tried again every
    // night; the next release is.
    let rejected_marker = dep_mgr.get_bin_dir().join(omni_core::dependencies::YTDL_REJECTED_MARKER);
    let rejected = std::fs::read_to_string(&rejected_marker).unwrap_or_default();
    if rejected.trim() == staged.sha256 {
        dep_mgr.discard_staged_ytdl();
        info!("yt-dlp update skipped: this build was rolled back before");
        return UpdateRun::new(TaskOutcome::Skipped, "rolled back before");
    }
    // Live and also the release: nothing to do. (The download is still made,
    // to know; it is a few seconds at 03:00.) Unless that live build still waits
    // for its verdict (a start-up rollback of it failed, P11.7b2): then it is
    // verified now, as if just swapped in.
    let release = staged_release_action(
        dep_mgr.ytdl_live_sha256().as_deref(),
        &staged.sha256,
        dep_mgr.ytdl_verifying_sha256().as_deref(),
    );
    let reverify = release == StagedRelease::Reverify;
    if release == StagedRelease::AlreadyLatest {
        dep_mgr.discard_staged_ytdl();
        info!("yt-dlp is already the latest release");
        // No update is waiting any more (P11.4).
        selfcheck::note_postponed(dep_mgr.get_bin_dir(), false);
        return UpdateRun::new(TaskOutcome::Ok, "already the latest");
    }
    if reverify {
        dep_mgr.discard_staged_ytdl();
        warn!("yt-dlp: the live build was never verified; checking it now");
    }

    // At night up to ten minutes for in-flight downloads: longer than any sane
    // clip and shorter than the gap to the next bulletin. An early (daytime)
    // run waits far less, since intake is paused meanwhile (P11.4d).
    if !swap.drain(drain).await {
        warn!(
            "yt-dlp update postponed: {} download(s) still running after {} s. The \
             verified build stays staged and will be applied on the next attempt.",
            swap.active(),
            drain.as_secs()
        );
        // Skipped, not failed: nothing is wrong, the pipeline was simply busy,
        // and an operator reading the maintenance panel should not be sent
        // looking for a fault that does not exist.
        return UpdateRun::drain_postponed();
    }

    let installed = if reverify {
        // Already live, its marker already written.
        dep_mgr.ytdl_live()
    } else {
        // Until its verdict, the swapped build is unverified: a stop or crash before
        // then rolls it back at the next start (P11.7b). No marker, no swap.
        if let Err(e) = dep_mgr.mark_ytdl_verifying(&staged.sha256) {
            warn!("yt-dlp update postponed: the pending verdict could not be recorded: {e:#}");
            return UpdateRun::new(TaskOutcome::Failed, "install failed");
        }
        match dep_mgr.apply_staged_ytdl() {
            Ok(path) => path,
            Err(e) => {
                // Nothing was swapped in. The marker goes only while a build is still live:
                // with none (both renames failed) the start-up repair needs it (P11.7b3).
                if let Err(c) = dep_mgr.clear_ytdl_verifying_if_live() {
                    warn!("{c:#}");
                }
                warn!("Nightly yt-dlp update failed to install: {e:#}");
                let _ = repo.log_audit("ERROR", "SYSTEM", &format!("yt-dlp update failed: {e}"));
                return UpdateRun::new(TaskOutcome::Failed, "install failed");
            }
        }
    };

    // Is the new build at least as good as the old one (plan P6.7)? The
    // links that worked before the update are checked again, with downloads
    // still paused. A link the new build fails and the old one passes means
    // the release broke it: the old build goes back and this one is marked
    // rejected. A link both fail is the site, not the update.
    let verdict = verify_ytdl_update(dep_mgr, &installed, repo, pacer, ffmpeg).await;
    // The verdict is in (kept, rolled back, postponed, or unverified by a failed swap),
    // recorded while the swap lock is still held (P11.7b). A marker that stays would
    // have the next start roll this build back as unverified (P11.7b2): said loudly.
    // With no build left live (a swap back that failed), it stays for the start-up
    // repair to put the old build back (P11.7d).
    match dep_mgr.clear_ytdl_verifying_if_live() {
        Ok(true) => {}
        Ok(false) => warn!("yt-dlp update: no build is live after the verdict; the next start puts the previous one back"),
        Err(e) => {
            error!("yt-dlp update: the verdict was reached but its marker could not be removed: {e:#}");
            let _ = repo.log_audit(
                "ERROR",
                "SYSTEM",
                &format!("yt-dlp update: the verdict marker could not be removed ({e}); remove bin\\yt-dlp.exe.verifying by hand, or the next start rolls the build back"),
            );
        }
    }
    drop(swap);
    let act = ytdl_verdict_action(&verdict, channel, &staged.sha256[..16]);
    if act.reject {
        let _ = std::fs::write(&rejected_marker, &staged.sha256);
    }
    if act.level == "INFO" {
        info!("Nightly yt-dlp update: {}", act.audit);
    } else {
        warn!("Nightly yt-dlp update: {}", act.audit);
    }
    let _ = repo.log_audit(act.level, "SYSTEM", &act.audit);
    if act.close_breakers {
        // A new downloader may resolve what the model once could not be asked about.
        if let Err(e) = repo.close_all_llm_breakers() {
            warn!("The repair model breakers could not be closed after the update: {e:#}");
        }
    }
    if let Some(postponed) = act.postponed_night {
        selfcheck::note_postponed(dep_mgr.get_bin_dir(), postponed);
    }
    ytdl_second_chance(repo, &act);
    match verdict {
        // The previous build is back and works: amber, never a red streak (P18.5 G5).
        UpdateVerdict::RolledBack { .. } => UpdateRun::failed(verdict_reason(&verdict), early_update::UpdateFailure::RolledBack),
        _ => UpdateRun::new(act.outcome, verdict_reason(&verdict)),
    }
}

/// What the yt-dlp update does with the release it staged (P11.7b2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagedRelease {
    /// The live build is the release and was judged: nothing to do.
    AlreadyLatest,
    /// The live build is the release but still waits for its verdict (its
    /// start-up rollback failed): verify it as it stands.
    Reverify,
    /// Swap the release in and verify it.
    Install,
}

/// [`StagedRelease`] for a live build with hash `live`, the staged release
/// `staged`, and the pending-verdict marker's hash `verifying`.
fn staged_release_action(live: Option<&str>, staged: &str, verifying: Option<&str>) -> StagedRelease {
    match (live == Some(staged), awaits_verdict(live, verifying)) {
        (true, true) => StagedRelease::Reverify,
        (true, false) => StagedRelease::AlreadyLatest,
        (false, _) => StagedRelease::Install,
    }
}

/// Whether the live build (hash `live`) still waits for its verdict: the
/// pending-verdict marker (hash `verifying`) names it (P11.7b2, P11.7c).
fn awaits_verdict(live: Option<&str>, verifying: Option<&str>) -> bool {
    live.is_some() && live == verifying
}

/// The few words the maintenance panel shows for an early run's `verdict` (P11.4d).
fn verdict_reason(verdict: &UpdateVerdict) -> &'static str {
    match verdict {
        UpdateVerdict::Kept { .. } => "kept",
        UpdateVerdict::RolledBack { .. } => "rolled back",
        UpdateVerdict::Postponed { .. } => "postponed by the self-check",
        UpdateVerdict::Unverified { .. } => "unverified",
    }
}

/// The second chance a kept yt-dlp build gives (P11.5): the jobs in review for
/// an extraction failure go back to the queue, once per build. Never fails the
/// task. Returns how many moved.
fn ytdl_second_chance(repo: &Repository, act: &VerdictAction) -> usize {
    act.second_chance.as_deref().map_or(0, |build| omni_core::second_chance::after_ytdlp_update(repo, build))
}

/// What the nightly yt-dlp task does with a verdict (P11.4).
#[derive(Debug, PartialEq)]
struct VerdictAction {
    /// Write `yt-dlp.exe.rejected`: this build is never tried again.
    reject: bool,
    /// The audit row's level and text.
    level: &'static str,
    audit: String,
    outcome: omni_core::scheduler::TaskOutcome,
    /// A new downloader is live: the repair model's breakers close.
    close_breakers: bool,
    /// One more postponed night (`Some(true)`), the run of them ends
    /// (`Some(false)`), or unchanged (`None`).
    postponed_night: Option<bool>,
    /// A kept build: the jobs in review for an extraction failure get a second
    /// chance with this build's id (P11.5, `ytdlp:<id>`).
    second_chance: Option<String>,
}

/// [`VerdictAction`] for `verdict` on a build of `channel` whose hash begins `sha16`.
fn ytdl_verdict_action(verdict: &UpdateVerdict, channel: &str, sha16: &str) -> VerdictAction {
    use omni_core::scheduler::TaskOutcome;
    match verdict {
        UpdateVerdict::Kept { checked } => VerdictAction {
            reject: false,
            level: "INFO",
            audit: format!(
                "yt-dlp updated ({channel} channel, sha256 {sha16}); {checked} self-check link(s) still work; previous build kept for rollback"
            ),
            outcome: TaskOutcome::Ok,
            close_breakers: true,
            postponed_night: Some(false),
            second_chance: Some(sha16.to_string()),
        },
        UpdateVerdict::RolledBack { broken } => VerdictAction {
            reject: true,
            level: "ERROR",
            audit: format!(
                "yt-dlp update rolled back automatically: the new build could not get {} while the previous one could. The previous build is in use; the next release will be tried.",
                broken.join(", ")
            ),
            outcome: TaskOutcome::Failed,
            close_breakers: false,
            postponed_night: Some(false),
            second_chance: None,
        },
        // Not judged: the previous build is live, this one is not marked
        // rejected and is tried again the next night.
        UpdateVerdict::Postponed { why } => VerdictAction {
            reject: false,
            level: "WARN",
            audit: format!("yt-dlp update ({channel} channel, sha256 {sha16}) postponed to the next night: {why}. The previous build is in use."),
            outcome: TaskOutcome::Skipped,
            close_breakers: false,
            postponed_night: Some(true),
            second_chance: None,
        },
        // The new build is live but nobody could tell whether it works.
        UpdateVerdict::Unverified { why } => VerdictAction {
            reject: false,
            level: "WARN",
            audit: format!(
                "yt-dlp ({channel} channel, sha256 {sha16}) is live but could not be verified: {why}. Check Administration → Download engine and roll back if downloads fail."
            ),
            outcome: TaskOutcome::Failed,
            close_breakers: false,
            postponed_night: None,
            second_chance: None,
        },
    }
}

/// Report Deno's state, and install it when it is missing and automatic
/// updates are on. Returns whether a working Deno is in place.
/// The banner's Deno line (P6.8b): yt-dlp needs Deno for YouTube, and a banner
/// without it made a present `bin/deno.exe` look missing. `true` = found.
async fn deno_banner_line(dep_mgr: &DependencyManager) -> (bool, String) {
    match dep_mgr.deno_version().await {
        Some(v) => (true, format!("  deno:         {:?} ({v})", dep_mgr.deno_live())),
        None => (false, format!("  deno:         missing from {:?}: YouTube downloads fail", dep_mgr.get_bin_dir())),
    }
}

async fn ensure_deno(dep_mgr: &DependencyManager, health: &HealthState, auto: bool) -> bool {
    use omni_core::health::{checks, Check};
    if let Some(v) = dep_mgr.deno_version().await {
        health.set(checks::DENO, Check::ok(format!("Deno {v}")));
        return true;
    }
    if !auto {
        health.set(
            checks::DENO,
            Check::down(
                "deno.exe is missing from bin/: YouTube downloads fail. Automatic updates are off; put deno.exe in bin/ or turn them on",
            ),
        );
        return false;
    }
    health.set(checks::DENO, Check::down("deno.exe is missing: downloading it now; YouTube downloads may fail until it is in place"));
    match dep_mgr.install_deno().await {
        Ok(v) => {
            info!("Deno {v} installed for yt-dlp's YouTube support");
            health.set(checks::DENO, Check::ok(format!("Deno {v}")));
            true
        }
        Err(e) => {
            warn!("Deno could not be installed: {e:#}");
            health.set(
                checks::DENO,
                Check::down(format!("deno.exe is missing and could not be downloaded ({e:#}): YouTube downloads fail; it is tried again tonight")),
            );
            false
        }
    }
}

/// The nightly Deno step (plan P6.8): install it if missing; take a newer
/// release only if every self-check link that worked still works, else put
/// the previous one back.
async fn nightly_deno_update(
    dep_mgr: &DependencyManager,
    gate: &UpdateGate,
    repo: &Repository,
    health: &HealthState,
    pacer: &omni_broadcast::pacing::HostPacer,
    ffmpeg: Option<&std::path::Path>,
    mail: &omni_email::watcher::LiveMail,
) -> omni_core::scheduler::TaskOutcome {
    use omni_core::scheduler::TaskOutcome;
    let Some(installed) = dep_mgr.deno_version().await else {
        let _swap = gate.lock_swaps().await;
        return if ensure_deno(dep_mgr, health, true).await { TaskOutcome::Ok } else { TaskOutcome::Failed };
    };
    // The live Deno still waits for its verdict (its start-up rollback failed,
    // P11.7c): it is verified now, as if just swapped in, instead of looking for
    // a newer one.
    let reverify = awaits_verdict(dep_mgr.deno_live_sha256().as_deref(), dep_mgr.deno_verifying_sha256().as_deref());
    if !reverify {
        let latest = match dep_mgr.latest_deno_tag().await {
            Ok(t) => t,
            Err(e) => {
                warn!("Deno update check failed: {e:#}");
                return TaskOutcome::Skipped;
            }
        };
        if latest.trim_start_matches('v') == installed {
            return TaskOutcome::Ok;
        }
    } else {
        warn!("Deno {installed} was never verified; checking it now");
    }
    // Download first; pause only around the rename.
    let mut swap = gate.lock_swaps().await;
    let new_version = if reverify {
        installed.clone()
    } else {
        match dep_mgr.stage_deno().await {
            Ok(v) => v,
            Err(e) => {
                warn!("Deno update not installed: {e:#}");
                let _ = repo.log_audit("WARN", "SYSTEM", &format!("Deno update skipped: {e}"));
                return TaskOutcome::Failed;
            }
        }
    };
    // What the messages call the Deno a rollback puts back.
    let installed = if reverify { "the previous Deno".to_string() } else { installed };
    if !swap.drain(Duration::from_secs(600)).await {
        if !reverify {
            dep_mgr.discard_staged_deno();
        }
        return TaskOutcome::Skipped;
    }
    let result = if reverify {
        // Already live, its marker already written.
        Ok(())
    } else {
        // Until its verdict, the swapped Deno is unverified: a stop or crash before
        // then rolls it back at the next start (P11.7c). No marker, no swap.
        let marked = dep_mgr
            .deno_staged_sha256()
            .ok_or_else(|| anyhow::anyhow!("the staged Deno could not be read"))
            .and_then(|sha| dep_mgr.mark_deno_verifying(&sha));
        match marked {
            Err(e) => Err(e.context("the pending verdict could not be recorded")),
            Ok(()) => dep_mgr.apply_staged_deno(&new_version).inspect_err(|_| {
                // Nothing was swapped in. The marker goes only while a Deno is still live (P11.7b3).
                if let Err(c) = dep_mgr.clear_deno_verifying_if_live() {
                    warn!("{c:#}");
                }
            }),
        }
    };
    let outcome = match result {
        Err(e) => {
            dep_mgr.discard_staged_deno();
            warn!("Deno update not installed: {e:#}");
            let _ = repo.log_audit("WARN", "SYSTEM", &format!("Deno update skipped: {e}"));
            TaskOutcome::Failed
        }
        Ok(()) => {
            let worked: Vec<omni_core::models::SelfcheckLink> = repo
                .list_selfcheck_links()
                .unwrap_or_default()
                .into_iter()
                .filter(|l| l.last_ok == Some(true))
                .collect();
            let ytdl = dep_mgr.ytdl_live();
            let results = selfcheck::check_and_record(repo, &ytdl, ffmpeg, pacer, &worked).await;
            // A rollback that fails leaves the new Deno live and unverified (P11.4).
            let verdict = match selfcheck::judge_deno(&results) {
                UpdateVerdict::RolledBack { broken } if dep_mgr.rollback_deno().is_err() => UpdateVerdict::Unverified {
                    why: format!("{} stopped working with it, and Deno {installed} could not be put back", broken.join(", ")),
                },
                UpdateVerdict::Postponed { why } if dep_mgr.rollback_deno().is_err() => {
                    UpdateVerdict::Unverified { why: format!("{why}, and Deno {installed} could not be put back") }
                }
                v => v,
            };
            // The verdict is in, under the swap lock (P11.7c). A marker that stays would
            // have the next start roll this Deno back as unverified: said loudly. With no
            // Deno left live, it stays for the start-up repair (P11.7d).
            match dep_mgr.clear_deno_verifying_if_live() {
                Ok(true) => {}
                Ok(false) => warn!("Deno update: no Deno is live after the verdict; the next start puts the previous one back"),
                Err(e) => {
                    error!("Deno update: the verdict was reached but its marker could not be removed: {e:#}");
                    let _ = repo.log_audit(
                        "ERROR",
                        "SYSTEM",
                        &format!("Deno update: the verdict marker could not be removed ({e}); remove bin\\deno.exe.verifying by hand, or the next start rolls Deno back"),
                    );
                }
            }
            match verdict {
                UpdateVerdict::Kept { .. } => {
                    // A re-check of a Deno an interrupted update left live is not an update (P11.7d).
                    let audit = if reverify {
                        format!("Deno {new_version} verified after an interrupted update")
                    } else {
                        format!("Deno updated {installed} → {new_version}")
                    };
                    let _ = repo.log_audit("INFO", "SYSTEM", &audit);
                    // yt-dlp reads YouTube through Deno: a second chance for extraction failures (P11.5).
                    omni_core::second_chance::after_deno_update(repo, &new_version);
                    mail.arm_failed_retry(omni_email::watcher::RETRY_AFTER_TOOL_UPDATE);
                    TaskOutcome::Ok
                }
                UpdateVerdict::RolledBack { broken } => {
                    let _ = repo.log_audit(
                        "ERROR",
                        "SYSTEM",
                        &format!("Deno {new_version} rolled back to {installed}: {} stopped working with it", broken.join(", ")),
                    );
                    TaskOutcome::Failed
                }
                UpdateVerdict::Postponed { why } => {
                    // Not judged (P11.4): the previous Deno is back, and the new one is tried again the next night.
                    warn!("Deno update postponed: {why}");
                    let _ = repo.log_audit("WARN", "SYSTEM", &format!("Deno {new_version} postponed to the next night: {why}. Deno {installed} is in use."));
                    TaskOutcome::Skipped
                }
                UpdateVerdict::Unverified { why } => {
                    warn!("Deno {new_version} is live but could not be verified: {why}");
                    let _ = repo.log_audit("WARN", "SYSTEM", &format!("Deno {new_version} is live but could not be verified: {why}"));
                    TaskOutcome::Failed
                }
            }
        }
    };
    drop(swap);
    if let Some(v) = dep_mgr.deno_version().await {
        health.set(omni_core::health::checks::DENO, omni_core::health::Check::ok(format!("Deno {v}")));
    }
    outcome
}

/// The new yt-dlp against the links that worked before it ([`selfcheck::verify_update`]):
/// each round is a self-check of those links, and the swap is `rollback_ytdl`
/// (it puts whichever build is not live back).
async fn verify_ytdl_update(
    dep_mgr: &DependencyManager,
    live: &std::path::Path,
    repo: &Repository,
    pacer: &omni_broadcast::pacing::HostPacer,
    ffmpeg: Option<&std::path::Path>,
) -> UpdateVerdict {
    let worked: Vec<omni_core::models::SelfcheckLink> = repo
        .list_selfcheck_links()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.last_ok == Some(true))
        .collect();
    selfcheck::verify_update(
        &worked,
        |links| async move { selfcheck::check_and_record(repo, live, ffmpeg, pacer, &links).await },
        || match dep_mgr.rollback_ytdl() {
            Ok(_) => true,
            Err(e) => {
                warn!("yt-dlp verification: could not swap the builds: {e:#}");
                false
            }
        },
        |links, why| selfcheck::withdraw_results(repo, links, why),
    )
    .await
}

/// The log and audit lines of the start-up check for an unjudged `tool` update (P11.7b, P11.7c).
fn report_unverified(repo: &Repository, tool: &str, found: omni_core::dependencies::UnverifiedUpdate) {
    use omni_core::dependencies::UnverifiedUpdate;
    match found {
        UnverifiedUpdate::None | UnverifiedUpdate::NotLive => {}
        UnverifiedUpdate::RolledBack(sha) => {
            let msg = format!(
                "{tool} update (sha256 {}) was stopped before its self-check finished; the previous build is back, and the next update run checks the release again",
                &sha[..sha.len().min(16)]
            );
            warn!("{msg}");
            let _ = repo.log_audit("WARN", "SYSTEM", &msg);
        }
        UnverifiedUpdate::SwapRepaired => {
            let msg = format!("{tool} update was stopped in the middle of swapping builds; the previous build is back, and the next update run tries the release again");
            warn!("{msg}");
            let _ = repo.log_audit("WARN", "SYSTEM", &msg);
        }
        UnverifiedUpdate::SetAside(sha) => {
            let msg = format!(
                "{tool} update (sha256 {}) was stopped before its self-check finished; it stays set aside and the one-file build is in use, and the next update run checks the release again",
                &sha[..sha.len().min(16)]
            );
            warn!("{msg}");
            let _ = repo.log_audit("WARN", "SYSTEM", &msg);
        }
        UnverifiedUpdate::RollbackFailed(why) => {
            let msg = format!("{tool} update was stopped before its self-check finished, and the previous build could not be put back: {why}");
            error!("{msg}");
            let _ = repo.log_audit("ERROR", "SYSTEM", &msg);
        }
    }
}

/// Replace a one-file yt-dlp with the folder build of the *same release*
/// (plan P2.10): same extractors, ~3-17 s less per yt-dlp start. A newer
/// release still only arrives through the nightly update and its
/// self-check. Any failure leaves the one-file exe in use, and a dated marker
/// that skips the next starts' attempts for a day (P17.20).
///
/// Runs in the background beside the daemon. Jobs and the repair ladder take
/// the live yt-dlp at each run (P17.20c), so the next run uses the folder build.
async fn ensure_ytdl_folder_build(dep_mgr: &DependencyManager, channel: &str, auto: bool, gate: &UpdateGate) {
    if !auto || dep_mgr.ytdl_is_folder_build() || !dep_mgr.ytdl_legacy().is_file() {
        return;
    }
    let bin = dep_mgr.get_bin_dir();
    if !folder_build_due(bin, chrono::Utc::now()) {
        info!("yt-dlp folder build: the last attempt failed less than a day ago; the nightly update installs it");
        return;
    }
    let failed = || note_folder_build(bin, false, chrono::Utc::now());
    let legacy = dep_mgr.ytdl_legacy();
    let version = match omni_core::process::run_capture(&legacy, ["--version"], Duration::from_secs(60)).await {
        Ok(o) if o.success => o.stdout.lines().next().unwrap_or("").trim().to_string(),
        _ => String::new(),
    };
    if version.is_empty() || !version.chars().all(|c| c.is_ascii_digit() || c == '.') {
        warn!("yt-dlp folder build not installed: could not read the version of {legacy:?}");
        failed();
        return;
    }
    // The one swapper at a time: the nightly update and the admin's Install
    // stage into the same `yt-dlp.staged`. No drain: the apply creates
    // bin\yt-dlp\ in one rename and never touches the one-file exe, so a run
    // already started keeps its build and the next one starts the complete
    // folder build of the same release.
    let _swap = gate.lock_swaps().await;
    if dep_mgr.ytdl_is_folder_build() {
        return;
    }
    info!("Installing the folder build of yt-dlp {version} (starts in ~1 s instead of 4-18 s)");
    let staged = tokio::time::timeout(Duration::from_secs(120), dep_mgr.stage_ytdl_release(channel, Some(&version))).await;
    match staged {
        Ok(Ok(_)) => match dep_mgr.apply_staged_ytdl() {
            Ok(p) => {
                note_folder_build(bin, true, chrono::Utc::now());
                info!("yt-dlp {version} now runs from {p:?}; {legacy:?} is kept as the fallback");
            }
            Err(e) => {
                dep_mgr.discard_staged_ytdl();
                warn!("yt-dlp folder build not installed: {e:#}");
                failed();
            }
        },
        Ok(Err(e)) => {
            warn!("yt-dlp folder build not installed: {e:#}");
            failed();
        }
        Err(_) => {
            dep_mgr.discard_staged_ytdl();
            warn!("yt-dlp folder build not installed: download took over 2 minutes");
            failed();
        }
    }
}

/// In `bin\`: the RFC 3339 UTC time of the last failed folder-build attempt (P17.20).
const FOLDER_BUILD_MARKER: &str = "yt-dlp.folder-build-failed";

/// Whether a start-up folder-build attempt is due: no marker, an unreadable
/// or unparsable one, or one 24 h old or more.
fn folder_build_due(bin_dir: &std::path::Path, now: chrono::DateTime<chrono::Utc>) -> bool {
    let Ok(text) = std::fs::read_to_string(bin_dir.join(FOLDER_BUILD_MARKER)) else {
        return true;
    };    match chrono::DateTime::parse_from_rfc3339(text.trim()) {
        // A marker dated ahead of `now` (a clock that was wrong once, or a `bin\`
        // copied from another machine) would block the install until that date.
        Ok(at) => {
            let age = now.signed_duration_since(at.with_timezone(&chrono::Utc));
            age < chrono::Duration::zero() || age >= chrono::Duration::hours(24)
        }
        Err(_) => true,
    }
}

/// Clear the marker after an install, or date it after a failed attempt.
fn note_folder_build(bin_dir: &std::path::Path, installed: bool, now: chrono::DateTime<chrono::Utc>) {
    let marker = bin_dir.join(FOLDER_BUILD_MARKER);
    if installed {
        if let Err(e) = std::fs::remove_file(&marker) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!("Could not remove {marker:?}: {e}");
            }
        }
    } else if let Err(e) = std::fs::write(&marker, now.to_rfc3339()) {
        warn!("Could not write {marker:?}: {e}");
    }
}

/// Restrict `dirs` to SYSTEM, Administrators and the service account (P3.5).
/// Does nothing unless `service_mode`. A failure is a warning and an amber
/// health line; it never stops the service.
async fn lock_down_install(service_mode: bool, dirs: &[PathBuf], health: &HealthState) {
    use omni_core::health::{checks, Check};
    if !service_mode {
        return;
    }
    // LocalSystem re-applies the restriction. A named service account has Modify, which
    // cannot change an ACL, so there the start only checks what install set.
    use omni_core::lockdown::{action_for, Action};
    let sid = omni_core::lockdown::current_sid().await;
    let result = match action_for(sid.as_deref()) {
        Action::Apply => omni_core::lockdown::apply(dirs, omni_core::lockdown::Account::System).await,
        Action::Verify => omni_core::lockdown::verify(dirs).await,
    };
    match result {
        Ok(()) => health.set(checks::LOCKDOWN, Check::ok("data and temp folders are restricted")),
        Err(e) => {
            warn!("Folder permissions not restricted: {e:#}");
            health.set(checks::LOCKDOWN, Check::degraded(format!("data and temp folders are not restricted: {e:#}")));
        }
    }
}

/// The Cookies card's «Test» (P3.5): yt-dlp with the site's jar on a sample link.
struct CookieJarTester {
    repo: Repository,
    bin_dir: PathBuf,
    temp_path: PathBuf,
    /// The daemon's pacer (P11.4): the test takes its turn at the platform like everything else.
    pacer: omni_broadcast::pacing::HostPacer,
    /// The daemon's ffmpeg, handed to yt-dlp (P11.4e).
    ffmpeg: Option<PathBuf>,
}

impl omni_web::state::CookieTester for CookieJarTester {
    fn test<'a>(&'a self, domain: &'a str, url: &'a str) -> omni_web::state::CookieTestFuture<'a> {
        Box::pin(async move {
            let ytdl = DependencyManager::new(&self.bin_dir).ytdl_live();
            let t = omni_broadcast::cookie_file::test_jar(&ytdl, self.ffmpeg.as_deref(), &self.temp_path, &self.repo, domain, url, &self.pacer).await?;
            // The site was limiting requests: nothing was learnt or stored; the admin is told to try later.
            if t.inconclusive {
                return Err(t.detail);
            }
            Ok((t.ok, t.detail))
        })
    }
}

/// Everything the maintenance tasks need, gathered once at start-up.
struct MaintenanceContext {
    bin_dir: PathBuf,
    temp_path: PathBuf,
    paths: AppPaths,
    /// `omni.db`, whose size the nightly backup needs room for (P11.13).
    db_path: PathBuf,
    ytdl_channel: String,
    ytdl_enabled: bool,
    adblock_enabled: bool,
    gate: UpdateGate,
    retention_days: i64,
    /// The archive's settings now (P13.2: the panel changes them without a restart).
    archive: omni_broadcast::pipeline::DeliveryPaths,
    mail_text_retention_days: i64,
    evidence_days: i64,
    evidence_max_bytes: u64,
    /// `log.max_total_mb`, read at start like `retention_days` (P17.25).
    log_max_total_mb: u64,
    health: HealthState,
    canary: Arc<canary::CanaryEnv>,
    /// The early yt-dlp update (P11.4d); the nightly run holds its running lock.
    early_ytdl: Arc<early_update::EarlyYtdlUpdate>,
    /// The mail watcher's settings: a kept tool update asks it to read the failed mail again (P11.11b).
    mail: omni_email::watcher::LiveMail,
    /// What the nightly speed test runs and saves with (P22.6); `None` in tests that have none.
    performance: Option<AppState>,
}

/// How the blocklists are updated, for the `adblock` line (P18.6): off when
/// `adblock_auto_update_nightly` (`enabled`) is off or the task is disabled
/// (never stuck amber or red then); otherwise whether an update has been tried,
/// this run (`ran_now`) included. Before the first one a fresh install's line is amber, not red.
fn adblock_updates(tasks: &[omni_core::scheduler::TaskStatus], enabled: bool, ran_now: bool) -> omni_browser::adblock::ListUpdates {
    use omni_browser::adblock::ListUpdates;
    let task = tasks.iter().find(|t| t.name == "adblock_update");
    if !enabled || task.is_some_and(|t| !t.enabled) {
        ListUpdates::Off
    } else if ran_now || task.is_some_and(|t| t.last_run.is_some()) {
        ListUpdates::Ran
    } else {
        ListUpdates::NotYetRun
    }
}

/// The `adblock` line now, the task read from the database (unreadable: as not yet run).
fn adblock_line(repo: &Repository, enabled: bool, ran_now: bool) -> omni_core::health::Check {
    let tasks = repo.list_scheduled_tasks(&omni_core::scheduler::default_tasks()).unwrap_or_default();
    omni_browser::UnifiedAdBlocker::global().health_check(std::time::SystemTime::now(), adblock_updates(&tasks, enabled, ran_now))
}

/// A new yt-dlp build was kept: a tool update, for the failed mail's one more reading (P11.11b).
fn ytdl_kept(run: &early_update::UpdateRun) -> bool {
    run.reason == verdict_reason(&UpdateVerdict::Kept { checked: 0 })
}

/// The early yt-dlp update (P11.4d): the nightly task's own update, under the
/// same canary lock and gate, without the Deno update that follows it at night.
async fn early_ytdl_update(repo: &Repository, ctx: &MaintenanceContext, drain: Duration) -> early_update::UpdateRun {
    let dep_mgr = DependencyManager::new(&ctx.bin_dir);
    let run = canary::with_canary_lock(&ctx.canary, async {
        let ffmpeg = ctx.canary.ffmpeg();
        nightly_ytdl_update(&dep_mgr, &ctx.ytdl_channel, &ctx.gate, repo, &ctx.canary.pacer(), ffmpeg.as_deref(), drain).await
    })
    .await;
    // A run the busy pool postponed swapped nothing and is not counted (P18.5 G5).
    if !run.drain_postponed {
        tool_heal::after_ytdl_run(repo, &ctx.bin_dir, &run, chrono::Utc::now());
        omni_core::maintenance::refresh_health(repo, &ctx.health, &ctx.bin_dir);
    }
    selfcheck::refresh_health(repo, &ctx.health, &ctx.bin_dir);
    if ytdl_kept(&run) {
        ctx.mail.arm_failed_retry(omni_email::watcher::RETRY_AFTER_TOOL_UPDATE);
    }
    run
}

/// Make a run a stop cut short (claimed, never recorded) due again while that
/// is still useful (P17.21). Only from the scheduler loop, between its tasks.
fn rearm_cut_short_runs(repo: &Repository, specs: &[omni_core::scheduler::TaskSpec]) {
    match repo.rearm_lost_runs(specs, chrono::Utc::now()) {
        Ok(names) => {
            for n in names {
                info!("Maintenance [{n}]: its last run was cut short by a stop; it runs again now");
            }
        }
        Err(e) => warn!("Could not check the maintenance schedule for runs cut short: {e:#}"),
    }
}

/// Run whatever is due, recording the outcome of each (plan P6.6).
async fn run_due_tasks(
    repo: &Repository,
    specs: &[omni_core::scheduler::TaskSpec],
    ctx: &MaintenanceContext,
) {
    use omni_core::scheduler::TaskOutcome;

    let due = match repo.due_tasks() {
        Ok(d) => d,
        Err(e) => {
            error!("Could not read the maintenance schedule: {e:?}");
            return;
        }
    };

    for name in due {
        let Some(spec) = specs.iter().find(|s| s.name == name) else {
            // A row for a task this build no longer has. Left alone rather
            // than deleted: a downgrade should not lose its history.
            continue;
        };

        // Claim before working. `next_run` moves forward first, so a task that
        // outlasts the tick interval is not started again on the next tick.
        let next = spec.cadence.next_after(chrono::Utc::now());
        match repo.claim_task(&name, next) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                error!("Could not claim maintenance task {name}: {e:?}");
                continue;
            }
        }

        // Jitter applies to the tasks that hit a shared external service, so a
        // fleet of installs does not arrive at the same endpoint together.
        let delay = omni_core::scheduler::jitter(spec.jitter);
        if !delay.is_zero() {
            info!("Maintenance [{name}] starting in {}s (jitter)", delay.as_secs());
            tokio::time::sleep(delay).await;
        }

        info!("Maintenance [{name}] running: {}", spec.description);
        let started = std::time::Instant::now();
        let result = run_one_task(&name, repo, ctx).await;
        let elapsed_ms = started.elapsed().as_millis() as i64;

        match &result {
            Ok(TaskOutcome::Ok) => info!("Maintenance [{name}] ok in {elapsed_ms} ms"),
            Ok(TaskOutcome::Skipped) => info!("Maintenance [{name}] skipped"),
            Ok(TaskOutcome::Failed) | Err(_) => {}
        }

        let (outcome, error) = match result {
            Ok(o) => (o, None),
            Err(e) => {
                warn!("Maintenance [{name}] failed: {e:#}");
                (TaskOutcome::Failed, Some(format!("{e:#}")))
            }
        };
        let _ = repo.record_task_run(&name, outcome, error.as_deref(), elapsed_ms);
        // A failed task turns the `maintenance` line amber and names it; the next good run clears it (P11.13).
        omni_core::maintenance::refresh_health(repo, &ctx.health, &ctx.bin_dir);
    }
}

async fn run_one_task(
    name: &str,
    repo: &Repository,
    ctx: &MaintenanceContext,
) -> Result<omni_core::scheduler::TaskOutcome> {
    use omni_core::scheduler::TaskOutcome;

    match name {
        "ytdl_update" => {
            if !ctx.ytdl_enabled {
                return Ok(TaskOutcome::Skipped);
            }
            let dep_mgr = DependencyManager::new(&ctx.bin_dir);
            // An early run (P11.4d) finding this held is dropped.
            let _running = ctx.early_ytdl.lock_running().await;
            // No canary run (its yt-dlp starts without a gate pass) overlaps the swap.
            let (ytdl, deno) = canary::with_canary_lock(&ctx.canary, async {
                let ffmpeg = ctx.canary.ffmpeg();
                let ytdl = nightly_ytdl_update(&dep_mgr, &ctx.ytdl_channel, &ctx.gate, repo, &ctx.canary.pacer(), ffmpeg.as_deref(), early_update::NIGHTLY_DRAIN)
                    .await;
                if ytdl_kept(&ytdl) {
                    ctx.mail.arm_failed_retry(omni_email::watcher::RETRY_AFTER_TOOL_UPDATE);
                }
                let deno = nightly_deno_update(&dep_mgr, &ctx.gate, repo, &ctx.health, &ctx.canary.pacer(), ffmpeg.as_deref(), &ctx.mail).await;
                (ytdl, deno)
            })
            .await;
            // The run of failures for the `maintenance` line, and a failed download tried again in 2 h (P18.5 G5).
            tool_heal::after_ytdl_run(repo, &ctx.bin_dir, &ytdl, chrono::Utc::now());
            let ytdl = ytdl.outcome;
            selfcheck::refresh_health(repo, &ctx.health, &ctx.bin_dir);
            // The worse of the two is what the maintenance panel shows.
            Ok(match (ytdl, deno) {
                (TaskOutcome::Failed, _) | (_, TaskOutcome::Failed) => TaskOutcome::Failed,
                (TaskOutcome::Ok, _) | (_, TaskOutcome::Ok) => TaskOutcome::Ok,
                _ => TaskOutcome::Skipped,
            })
        }

        "selfcheck" => {
            let ytdl = DependencyManager::new(&ctx.bin_dir).ytdl_live();
            let failing = selfcheck::run(repo, &ytdl, ctx.canary.ffmpeg().as_deref(), &ctx.canary.pacer(), &ctx.health, &ctx.bin_dir).await?;
            // Then the recent articles of each frequent site (P10.4). Always
            // on; a site's verdict never changes this task's outcome.
            canary::nightly(&ctx.canary).await;
            // Then, for every site still broken, the repair ladder on its canary
            // pages, probe only (P10.14).
            canary::heal_nightly(&ctx.canary).await;
            if failing > 0 {
                anyhow::bail!("{failing} self-check link(s) not working; see Administration → Self-check");
            }
            Ok(TaskOutcome::Ok)
        }

        "cookie_test" => {
            // Every jar against the last link it was tested with (P3.5), so an
            // expired login is seen overnight and not by a journalist.
            let jars = repo.list_cookie_jars()?;
            let ytdl = DependencyManager::new(&ctx.bin_dir).ytdl_live();
            let ffmpeg = ctx.canary.ffmpeg();
            let (mut tested, mut failing) = (0usize, Vec::<String>::new());
            for jar in &jars {
                let Some(url) = omni_core::cookies::sample_url_for(&jar.domain, jar.last_sample_url.as_deref()) else { continue };
                tested += 1;
                match omni_broadcast::cookie_file::test_jar(&ytdl, ffmpeg.as_deref(), &ctx.temp_path, repo, &jar.domain, &url, &ctx.canary.pacer()).await {
                    // The jar logs in: a second chance for the site's login jobs (P11.5).
                    Ok(t) if t.ok => {
                        omni_core::second_chance::after_cookies(repo, &jar.domain);
                    }
                    // The site was limiting requests: not a failed jar, and nothing was stored.
                    Ok(t) if t.inconclusive => info!("Cookie test for {}: not judged tonight, {}", jar.domain, t.detail),
                    Ok(_) => failing.push(jar.domain.clone()),
                    Err(why) => {
                        warn!("Cookie test for {} could not run: {why}", jar.domain);
                        failing.push(jar.domain.clone());
                    }
                }
            }
            omni_core::cookies::refresh_health(repo, &ctx.health);
            if tested == 0 {
                return Ok(TaskOutcome::Skipped);
            }
            if !failing.is_empty() {
                anyhow::bail!("The cookies for {} no longer log in; see Administration → Cookies", failing.join(", "));
            }
            Ok(TaskOutcome::Ok)
        }

        "adblock_update" => {
            if !ctx.adblock_enabled {
                return Ok(TaskOutcome::Skipped);
            }
            let blocker = omni_browser::UnifiedAdBlocker::global();
            let updated = blocker.update_blocklists().await;
            // The lists' age, whether this run refreshed them or not (P18.6).
            ctx.health.set(omni_core::health::checks::ADBLOCK, adblock_line(repo, ctx.adblock_enabled, true));
            let stats = updated.context("Blocklist update failed")?;
            info!("Blocklists updated ({} active domains)", stats.total_domains);
            Ok(TaskOutcome::Ok)
        }

        "retention" => {
            // Login records first: the table grows with every failed attempt
            // and nothing else prunes it.
            match canary::sync_pool(repo) {
                Ok((added, removed)) if added + removed > 0 => {
                    info!("Retention: site canaries +{added} -{removed}")
                }
                Ok(_) => {}
                Err(e) => warn!("Retention: site canaries not refreshed: {e:#}"),
            }
            match repo.purge_idle_sites(90) {
                Ok(n) if n > 0 => {
                    info!("Retention: removed {n} idle site record(s)");
                    // A purged degraded site must leave the banner too.
                    omni_core::site_health::refresh_health(repo, &ctx.health);
                }
                Ok(_) => {}
                Err(e) => warn!("Retention: site records not purged: {e:#}"),
            }
            // Learned recipes (P10.10): idle and failing ones retire, old ones go,
            // and the caps hold.
            match repo.recipe_gc(chrono::Utc::now()) {
                Ok(rep) if rep.changed() => info!("Retention: recipe store {rep:?}"),
                Ok(_) => {}
                Err(e) => warn!("Retention: recipe store not cleaned: {e:#}"),
            }
            match repo.purge_repair_attempts(90) {
                Ok(n) if n > 0 => info!("Retention: removed {n} old repair attempt(s)"),
                Ok(_) => {}
                Err(e) => warn!("Retention: repair attempts not purged: {e:#}"),
            }
            // Wrong videos MCR marked (P10.13) are forgotten after their 30 days.
            match repo.purge_repair_skips(chrono::Utc::now()) {
                Ok(n) if n > 0 => info!("Retention: removed {n} expired repair skip(s)"),
                Ok(_) => {}
                Err(e) => warn!("Retention: repair skips not purged: {e:#}"),
            }
            // The overnight self-heal's reports (P10.14): 30 days (and at most 500 rows, on write).
            match repo.purge_selfheal(chrono::Utc::now()) {
                Ok(n) if n > 0 => info!("Retention: removed {n} old self-heal report(s)"),
                Ok(_) => {}
                Err(e) => warn!("Retention: self-heal reports not purged: {e:#}"),
            }
            // The assist journal (P18.30): 90 days (and at most 20 000 rows, on write).
            match repo.purge_assist_journal(chrono::Utc::now()) {
                Ok(n) if n > 0 => info!("Retention: removed {n} old assist journal row(s)"),
                Ok(_) => {}
                Err(e) => warn!("Retention: assist journal not purged: {e:#}"),
            }
            // The model rung's limits (P10.12): a bundle is remembered 24 h, a day's totals 90 days.
            {
                let now = chrono::Utc::now();
                let usage_before = (chrono::Local::now() - chrono::Duration::days(90)).format("%Y-%m-%d").to_string();
                match repo.purge_llm_limits(now - chrono::Duration::hours(24), &usage_before) {
                    Ok(n) if n > 0 => info!("Retention: removed {n} old repair model record(s)"),
                    Ok(_) => {}
                    Err(e) => warn!("Retention: repair model records not purged: {e:#}"),
                }
            }
            match repo.purge_login_attempts(90) {
                Ok(n) if n > 0 => info!("Retention: removed {n} old login record(s)"),
                Ok(_) => {}
                Err(e) => warn!("Retention: login records not purged: {e:#}"),
            }
            // Which videos the browser saw on which article (P3.16): the week that counts, twice over.
            match repo.purge_site_videos(chrono::Utc::now() - chrono::Duration::days(omni_core::site_videos::SITE_VIDEOS_KEEP_DAYS)) {
                Ok(n) if n > 0 => info!("Retention: removed {n} old site video sighting(s)"),
                Ok(_) => {}
                Err(e) => warn!("Retention: site video sightings not purged: {e:#}"),
            }

            // Finished jobs, audit entries, handled-mail records and expired sessions
            // (P1.21): 90 / 365 / 90 days, in batches.
            match repo.purge_old_records(chrono::Utc::now()) {
                Ok(c) => {
                    if c.total() > 0 {
                        info!(
                            "Retention: removed {} job(s), {} timeline row(s), {} evidence record(s), {} held record(s), {} audit entr(ies), {} mail record(s), {} expired session(s), {} outcome row(s), {} mail dismissal(s)",
                            c.jobs, c.job_events, c.evidence, c.held, c.audit, c.mail, c.sessions, c.outcomes, c.dismissals
                        );
                    }
                    for e in &c.errors {
                        warn!("Retention: old records not fully purged: {e}");
                    }
                }
                Err(e) => warn!("Retention: old records not purged: {e:#}"),
            }

            // The text of handled mail (plan P7.6): the MCR mail view needs it
            // for a few weeks, nobody needs it for ever. Sender, subject and
            // jobs stay with the row.
            match repo.purge_mail_text(ctx.mail_text_retention_days) {
                Ok(n) if n > 0 => info!("Retention: cleared the text of {n} handled mail(s)"),
                Ok(_) => {}
                Err(e) => warn!("Retention: mail text not cleared: {e:#}"),
            }

            // Delivered sources past their days (P1.7), by the date in the
            // directory name.
            if let Some(a) = ctx.archive.current().archive.filter(|a| a.purges()) {
                let today = chrono::Local::now().date_naive();
                match tokio::task::spawn_blocking(move || omni_core::archive::purge_expired(&a.root, today, a.retention_days)).await {
                    Ok(n) if n > 0 => info!("Retention: removed {n} expired archive day(s)"),
                    Ok(_) => {}
                    Err(e) => warn!("Retention: archive not purged: {e}"),
                }
            }
            // The file sweeps are std::fs plus a lookup per folder: one
            // blocking thread for all of them, never an async worker (P17.21).
            let (repo, temp_path, paths) = (repo.clone(), ctx.temp_path.clone(), ctx.paths.clone());
            let (retention_days, evidence_days, evidence_max_bytes) = (ctx.retention_days, ctx.evidence_days, ctx.evidence_max_bytes);
            let (logs, mb) = (ctx.paths.logs.clone(), ctx.log_max_total_mb);
            match joined(tokio::task::spawn_blocking(move || {
                // Orphaned per-job workspaces. The start-up sweep only runs at
                // start-up, and a machine that stays up for a month accumulates
                // the temp directories of every job that died mid-stage.
                let removed = sweep_orphan_job_dirs(&repo, &temp_path.join("jobs"), retention_days);
                if removed > 0 {
                    info!("Retention: removed {removed} orphaned job workspace(s)");
                }
                // Email attachments (plan P4.6) live outside temp/jobs so the
                // start-up sweep cannot take a queued job's only source; this is
                // where they go once nobody needs their job any more (P25.10).
                let removed = sweep_finished_attachments(&repo, &temp_path.join("attachments"), retention_days);
                if removed > 0 {
                    info!("Retention: removed {removed} saved email attachment(s)");
                }
                // Files a locker capture got (P11.15b2) live outside temp/jobs for the
                // same reason; a job's own run removes them when it ends, and this
                // takes what a crash or a locked file left.
                let removed = sweep_orphan_job_dirs(&repo, &temp_path.join(omni_core::locker::CAPTURES_DIR), retention_days);
                if removed > 0 {
                    info!("Retention: removed {removed} locker capture folder(s)");
                }
                // Long videos kept for the desk's choice, and source previews (P23.3).
                let removed = omni_core::clip::sweep(&repo, &temp_path, std::time::SystemTime::now());
                if removed > 0 {
                    info!("Retention: removed {removed} folder(s) of kept long videos and previews");
                }
                sweep_evidence(&repo, &temp_path.join("evidence"), evidence_days, evidence_max_bytes);
                // A benchmark killed mid-run leaves cookie copies behind; nothing running, nothing kept.
                benchmark::sweep_idle_scratch(&repo, &paths);
                // The old daily logs stay under log.max_total_mb; the file being written stays (P17.25).
                match omni_core::logging::trim_logs(&logs, mb.saturating_mul(1024 * 1024)) {
                    Ok(t) => {
                        if !t.removed.is_empty() {
                            info!("Retention: removed {} old log file(s), {} MB, to keep logs under {} MB", t.removed.len(), t.freed / 1_048_576, mb);
                        }
                        for f in &t.failed {
                            warn!("Retention: old log not removed: {f}");
                        }
                    }
                    Err(e) => warn!("Retention: logs not trimmed: {e}"),
                }
            })
            .await)
            {
                Ok(()) => {}
                Err(e) => warn!("Retention: the file sweeps did not finish: {e}"),
            }
            Ok(TaskOutcome::Ok)
        }

        omni_core::scheduler::STAGING_SWEEP_TASK => {
            if let Some(state) = &ctx.performance {
                let experimental = state.config.read().await.experimental.clone();
                sweep_ingest_copy_folder(&experimental).await;
            }
            Ok(sweep_watchfolder_staging(ctx.archive.watchfolder()).await)
        }

        omni_core::scheduler::PERFORMANCE_TASK => Ok(match &ctx.performance {
            Some(state) => omni_web::admin_performance::nightly(state, chrono::Local::now()).await,
            None => TaskOutcome::Skipped,
        }),

        omni_core::scheduler::VACUUM_TASK => {
            // It holds a write lock, which is why it is monthly and at 04:30
            // rather than opportunistic; off the async threads (P11.13), and
            // only while no job runs (P17.21), so no heartbeat waits on it.
            match omni_core::maintenance::vacuum_when_idle(repo, &ctx.gate).await.context("VACUUM failed")? {
                omni_core::maintenance::Vacuum::Done => Ok(TaskOutcome::Ok),
                omni_core::maintenance::Vacuum::JobsRunning => {
                    use omni_core::scheduler::{Cadence, VACUUM_AT, VACUUM_TASK};
                    // Not a cadence later: a station busy at 04:30 would never compact.
                    let next = Cadence::DailyAt { hour: VACUUM_AT.0, minute: VACUUM_AT.1 }.next_after(chrono::Utc::now());
                    if let Err(e) = repo.set_task_next_run(VACUUM_TASK, next) {
                        warn!("Maintenance [vacuum]: could not move its next run to the next night: {e:#}");
                    }
                    info!("Maintenance [vacuum] skipped: jobs are running; tried again the next night at 04:30");
                    Ok(TaskOutcome::Skipped)
                }
            }
        }

        omni_core::maintenance::BACKUP_TASK => {
            let (repo, dir) = (repo.clone(), ctx.paths.db_backups());
            let db_bytes = std::fs::metadata(&ctx.db_path).map(|m| m.len()).unwrap_or(0);
            let today = chrono::Local::now().date_naive();
            let report = tokio::task::spawn_blocking(move || omni_core::maintenance::nightly_backup(&repo, db_bytes, &dir, today))
                .await
                .context("the backup task did not finish")??;
            info!(
                "Database backed up to {:?} ({} MB); {} old backup(s) removed",
                report.path,
                report.bytes / (1024 * 1024),
                report.removed
            );
            Ok(TaskOutcome::Ok)
        }

        omni_core::maintenance::CHECK_TASK => {
            let repo = repo.clone();
            tokio::task::spawn_blocking(move || omni_core::maintenance::integrity_check(&repo))
                .await
                .context("the integrity check task did not finish")??;
            info!("Database integrity check passed");
            Ok(TaskOutcome::Ok)
        }

        omni_core::scheduler::MAIL_ARCHIVE_TASK => {
            // Finished mail from before today leaves the Email tab's list (P18.15); nothing is
            // stopped. The list's 3 s cache shows it without a signal.
            let repo = repo.clone();
            let done = tokio::task::spawn_blocking(move || repo.archive_finished_before_today(chrono::Utc::now(), "system", omni_email::inbox::stored_links_wait_past_limit))
                .await
                .context("the mail archive task did not finish")??;
            info!(
                "Maintenance [{}]: {} finished mail archived, {} still open",
                omni_core::scheduler::MAIL_ARCHIVE_TASK,
                done.keys.len(),
                done.kept_open
            );
            Ok(TaskOutcome::Ok)
        }

        other => {
            warn!("Maintenance: no handler for task {other}");
            Ok(TaskOutcome::Skipped)
        }
    }
}

/// The nightly staging sweep (P17.62): the start-up sweep's one function, with
/// its rules (only our own staging and probe names, top level and the day folders one level down (P18.3), 10 minutes old,
/// not in flight in this process, not open anywhere), waited for at most as
/// long. A watchfolder that cannot be read or does not answer is logged and the
/// run is skipped, never failed.
async fn sweep_watchfolder_staging(watchfolder: PathBuf) -> omni_core::scheduler::TaskOutcome {
    use omni_core::scheduler::TaskOutcome;
    let wf = watchfolder.clone();
    let swept = omni_core::selftest::on_blocking_thread(omni_core::selftest::WATCHFOLDER_PROBE_TIMEOUT, move || {
        wf.is_dir().then(|| omni_broadcast::delivery::sweep_stale_staging(&wf))
    })
    .await;
    match swept {
        Some(Some(0)) => TaskOutcome::Ok,
        Some(Some(n)) => {
            info!("Removed {n} stale staging file(s) from the watchfolder.");
            TaskOutcome::Ok
        }
        Some(None) => {
            warn!("Maintenance [{}]: the watchfolder {watchfolder:?} could not be read; nothing swept", omni_core::scheduler::STAGING_SWEEP_TASK);
            TaskOutcome::Skipped
        }
        None => {
            warn!("Maintenance [{}]: the watchfolder did not answer within 15 s; the sweep goes on in the background", omni_core::scheduler::STAGING_SWEEP_TASK);
            TaskOutcome::Skipped
        }
    }
}

/// The copies to Dalet the last stop cut (P27.1), settled as failed: three
/// tries, `wait` apart, for a database that is busy at start-up. One left
/// `running` keeps its button off on the desk, so giving up is an error.
async fn settle_interrupted_ingest_copies(repo: &Repository, wait: Duration) {
    const TRIES: u32 = 3;
    for left in (0..TRIES).rev() {
        let once = repo.clone();
        let settled = tokio::task::spawn_blocking(move || once.settle_interrupted_ingest_copies()).await;
        match settled.map_err(anyhow::Error::from).and_then(|n| n) {
            Ok(0) => return,
            Ok(n) => return warn!("{n} copy(ies) to Dalet were cut by the last stop; the desk shows them as failed"),
            Err(e) if left > 0 => {
                warn!("Could not settle the copies to Dalet the last stop cut; trying again: {e:#}");
                tokio::time::sleep(wait).await;
            }
            Err(e) => error!("Could not settle the copies to Dalet the last stop cut; they stay shown as running until the next start: {e:#}"),
        }
    }
}

/// The same sweep of the Dalet folder of «Ingest στο Dalet» (P27.1), at start-up
/// and every night: only while the setting is on, its top level only, bounded
/// the same way. It never fails anything.
async fn sweep_ingest_copy_folder(experimental: &omni_core::config::ExperimentalConfig) {
    let dir = PathBuf::from(experimental.ingest_copy_path.trim());
    if !experimental.ingest_copy_enabled || !dir.is_absolute() {
        return;
    }
    let swept = omni_core::selftest::on_blocking_thread(omni_core::selftest::WATCHFOLDER_PROBE_TIMEOUT, move || {
        omni_broadcast::delivery::sweep_ingest_copy_target(&dir)
    })
    .await;
    match swept {
        Some(0) => {}
        Some(n) => info!("Removed {n} stale staging file(s) from the Dalet folder."),
        None => warn!("The Dalet folder did not answer within 15 s; its staging sweep goes on in the background"),
    }
}

/// What the worker loop leases now. With the `disk` check red (`disk_ok`
/// false) only a video that waits for the watchfolder (P11.2a): it needs no
/// temp space and delivering it frees some; ordinary jobs and approved held
/// videos wait for room as before. Otherwise any job with a download slot,
/// and without one only a deliver-only job (approved held, or waiting). A
/// waiting video only while the watchfolder answers (`deliver_ok`). A job of a
/// platform that cools down after a rate limit (P11.4) waits in the queue, not in
/// a download slot, so that it holds up no other site's job (P26.4).
fn lease_now(
    repo: &Repository,
    pacer: &omni_broadcast::pacing::HostPacer,
    owner: &str,
    disk_ok: bool,
    has_download_slot: bool,
    deliver_ok: bool,
) -> anyhow::Result<Option<omni_core::models::Job>> {
    if !disk_ok {
        repo.lease_waiting_delivery_when(owner, LEASE_SECS, deliver_ok)
    } else if has_download_slot {
        use omni_broadcast::pacing::{platform_key, FAIL_FAST_COOL_DOWN_OVER};
        let cooling = |url: &str| platform_key(url).and_then(|k| pacer.cooling_down(k)).is_some_and(|left| left > FAIL_FAST_COOL_DOWN_OVER);
        repo.lease_job_skipping(owner, LEASE_SECS, deliver_ok, &cooling)
    } else {
        repo.lease_approved_held_job_when(owner, LEASE_SECS, deliver_ok)
    }
}

/// The start-up sweep of `temp/jobs`: every job's workspace goes but those of
/// RUNNING jobs and of jobs whose finished video waits for the watchfolder
/// (P11.2a). Runs after start-up recovery, which turns a waiting job that was
/// RUNNING when the daemon stopped back into a waiting one.
async fn startup_sweep(repo: &Repository, jobs_root: &std::path::Path) -> anyhow::Result<usize> {
    let mut keep = repo.running_job_ids()?;
    keep.extend(repo.parked_job_ids()?);
    Ok(omni_broadcast::delivery::WatchfolderDelivery::sweep_orphan_job_dirs(jobs_root, &keep).await)
}

/// Remove `{dir}/{id}` directories (`temp/jobs`, the locker captures) whose
/// job is gone or ended long enough ago.
fn sweep_orphan_job_dirs(repo: &Repository, jobs_dir: &std::path::Path, keep_days: i64) -> usize {
    sweep_job_dirs(repo, jobs_dir, keep_days, |job, cutoff| job.status.is_terminal() && job.updated_at.is_some_and(|t| t < cutoff))
}

/// Remove `temp/attachments/{id}` directories whose job is gone, or finished
/// ([`omni_core::models::Job::is_finished`]) and last changed or cleared long
/// enough ago (P25.10). An attachment cannot be downloaded again as a link can:
/// its file stays while the job waits for a person. The upper bound is the
/// job's row, purged 90 days after it ended (`PURGE_JOB_IDS_SQL`).
fn sweep_finished_attachments(repo: &Repository, dir: &std::path::Path, keep_days: i64) -> usize {
    sweep_job_dirs(repo, dir, keep_days, |job, cutoff| {
        job.is_finished() && job.updated_at.is_some_and(|t| job.cleared_at.map_or(t, |c| c.max(t)) < cutoff)
    })
}

/// Remove `{dir}/{id}` directories whose job is gone or `stale` at the cutoff,
/// `keep_days` ago.
///
/// Deliberately keyed on the directory name being a job id, never on a
/// filename prefix: job 1's prefix also matches jobs 10-19 and 100-199, which
/// is defect D-04 and is exactly why per-job directories exist.
fn sweep_job_dirs(
    repo: &Repository,
    dir: &std::path::Path,
    keep_days: i64,
    stale: impl Fn(&omni_core::models::Job, chrono::DateTime<chrono::Utc>) -> bool,
) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };

    let cutoff = chrono::Utc::now() - chrono::Duration::days(keep_days.max(1));
    let mut removed = 0;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<i64>().ok())
        else {
            continue;
        };

        let stale = match repo.get_job(id) {
            // No such job: nothing will ever come back for these files.
            Ok(None) => true,
            // Finished long enough ago that a retry is not coming.
            Ok(Some(job)) => stale(&job, cutoff),
            Err(_) => false,
        };

        if stale && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Which evidence rows retention deletes (P10.1): older than `keep_days`, or
/// whose job is gone; then the oldest until the rest fit `max_bytes`. A
/// RUNNING job's row is never chosen. `rows` come oldest first.
fn evidence_to_delete(
    rows: &[omni_core::repository::EvidenceRow],
    now: chrono::DateTime<chrono::Utc>,
    keep_days: i64,
    max_bytes: u64,
    is_running: impl Fn(i64) -> bool,
    job_exists: impl Fn(i64) -> bool,
) -> Vec<i64> {
    let cutoff = now - chrono::Duration::days(keep_days.max(1));
    let mut chosen = vec![false; rows.len()];
    for (i, r) in rows.iter().enumerate() {
        if is_running(r.job_id) {
            continue;
        }
        chosen[i] = !job_exists(r.job_id) || r.created_at.is_some_and(|t| t < cutoff);
    }
    let mut total: u64 = rows
        .iter()
        .zip(&chosen)
        .filter(|(_, c)| !**c)
        .map(|(r, _)| r.bytes.max(0) as u64)
        .sum();
    for (i, r) in rows.iter().enumerate() {
        if total <= max_bytes {
            break;
        }
        if chosen[i] || is_running(r.job_id) {
            continue;
        }
        chosen[i] = true;
        total -= r.bytes.max(0) as u64;
    }
    rows.iter().zip(chosen).filter(|(_, c)| *c).map(|(r, _)| r.job_id).collect()
}

/// What retention knows about a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobLookup {
    Missing,
    Running,
    Present,
}

/// Retention for `temp/evidence`: rows chosen by [`evidence_to_delete`], and
/// `{id}.json` files that have no row. Each file is matched by its whole name,
/// never by prefix.
fn sweep_evidence(repo: &Repository, dir: &std::path::Path, keep_days: i64, max_bytes: u64) {
    let rows = match repo.list_evidence() {
        Ok(r) => r,
        Err(e) => return warn!("Retention: evidence list not read: {e:#}"),
    };
    // A failed lookup keeps the evidence: treated as a running job.
    let lookup = |id: i64| match repo.get_job(id) {
        Ok(None) => JobLookup::Missing,
        Ok(Some(j)) if j.status == JobStatus::Running => JobLookup::Running,
        Ok(Some(_)) => JobLookup::Present,
        Err(_) => JobLookup::Running,
    };
    let (removed, stray) = sweep_evidence_with(
        &rows,
        dir,
        chrono::Utc::now(),
        keep_days,
        max_bytes,
        &lookup,
        &|id| repo.delete_evidence(id).is_ok(),
    );
    if removed > 0 || stray > 0 {
        info!("Retention: removed {removed} evidence file(s) and {stray} without a record");
    }
}

/// The sweep itself, with the job lookup and the row delete injected.
/// Returns (files with a row removed, stray files removed).
fn sweep_evidence_with(
    rows: &[omni_core::repository::EvidenceRow],
    dir: &std::path::Path,
    now: chrono::DateTime<chrono::Utc>,
    keep_days: i64,
    max_bytes: u64,
    lookup: &dyn Fn(i64) -> JobLookup,
    delete_row: &dyn Fn(i64) -> bool,
) -> (usize, usize) {
    let doomed = evidence_to_delete(
        rows,
        now,
        keep_days,
        max_bytes,
        |id| lookup(id) == JobLookup::Running,
        |id| lookup(id) != JobLookup::Missing,
    );
    let mut removed = 0;
    for id in &doomed {
        let Some(row) = rows.iter().find(|r| r.job_id == *id) else { continue };
        match std::fs::remove_file(&row.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!("Retention: evidence file of job #{id} not removed: {e}");
                continue;
            }
        }
        if delete_row(*id) {
            removed += 1;
        }
    }
    // Files whose row is gone (a crash between the write and the insert).
    // Not a running job's, and not one so fresh its row may be about to appear.
    let known: std::collections::HashSet<i64> = rows.iter().map(|r| r.job_id).collect();
    let mut stray = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(id) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| n.parse::<i64>().ok())
            else {
                continue;
            };
            if !path.is_file() || known.contains(&id) || lookup(id) == JobLookup::Running {
                continue;
            }
            let old_enough = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= Duration::from_secs(3600));
            if old_enough && std::fs::remove_file(&path).is_ok() {
                stray += 1;
            }
        }
    }
    (removed, stray)
}

#[cfg(test)]
#[path = "attachment_sweep_tests.rs"]
mod attachment_sweep_tests;

#[cfg(test)]
#[path = "staging_sweep_tests.rs"]
mod staging_sweep_tests;

#[cfg(test)]
mod tests {
    /// P18.6 review: the `adblock` line is never stuck red or amber when the
    /// automatic update is off or its task disabled, and a fresh install with
    /// no list yet is amber (not red, which alerts and fails /api/health) until
    /// the first update has been tried.
    #[test]
    fn the_adblock_line_follows_the_update_setting_and_the_first_run() {
        use omni_browser::adblock::ListUpdates;
        use omni_core::health::Health;
        let task = |enabled: bool, ran: bool| omni_core::scheduler::TaskStatus {
            name: "adblock_update".into(),
            description: String::new(),
            enabled,
            next_run: None,
            last_run: ran.then(chrono::Utc::now),
            last_outcome: ran.then(|| "failed".into()),
            last_error: None,
            last_ms: None,
        };
        assert_eq!(super::adblock_updates(&[task(true, true)], false, false), ListUpdates::Off, "config off");
        assert_eq!(super::adblock_updates(&[task(false, true)], true, false), ListUpdates::Off, "task disabled");
        assert_eq!(super::adblock_updates(&[task(true, false)], true, false), ListUpdates::NotYetRun);
        assert_eq!(super::adblock_updates(&[], true, false), ListUpdates::NotYetRun, "no task row yet");
        assert_eq!(super::adblock_updates(&[task(true, false)], true, true), ListUpdates::Ran, "this run");
        assert_eq!(super::adblock_updates(&[task(true, true)], true, false), ListUpdates::Ran);

        // Through the lines: no list file at all.
        let none = [("HaGeZi Light", None), ("Greek AdBlock", None)];
        let line = |u| omni_browser::adblock::lists_check(&none, u, &[]).state;
        assert_eq!(line(super::adblock_updates(&[task(true, true)], false, false)), Health::Ok, "off, yet not green");
        assert_eq!(line(super::adblock_updates(&[task(false, true)], true, false)), Health::Ok, "disabled, yet not green");
        assert_eq!(line(super::adblock_updates(&[task(true, false)], true, false)), Health::Degraded, "a fresh install is red");
        assert_eq!(line(super::adblock_updates(&[task(true, true)], true, false)), Health::Down);
        // Both places that set the line take the setting.
        let src = include_str!("main.rs");
        assert!(src.contains("adblock_line(&repo_alerts, adblock_auto, false)"));
        assert!(src.contains("adblock_line(repo, ctx.adblock_enabled, true)"));
    }

    #[tokio::test]
    async fn the_banner_names_deno_even_when_it_is_missing() {
        // An empty bin dir that need not exist: nothing is written.
        let dir = std::env::temp_dir().join(format!("omni-p68b-{}", std::process::id()));
        let (found, line) = super::deno_banner_line(&omni_core::dependencies::DependencyManager::new(&dir)).await;
        assert!(!found);
        assert!(line.contains("deno:") && line.contains("missing"), "{line}");
    }

    /// P17.20: a failed folder-build attempt skips the next starts for a day; a
    /// success clears the mark.
    #[test]
    fn a_failed_folder_build_waits_a_day_and_a_success_clears_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        let t0 = chrono::Utc::now();
        assert!(super::folder_build_due(bin, t0), "no marker: due");
        super::note_folder_build(bin, false, t0);
        assert!(!super::folder_build_due(bin, t0 + chrono::Duration::hours(23)), "a failure 23 h ago is not due yet");
        assert!(super::folder_build_due(bin, t0 + chrono::Duration::hours(24)), "a failure 24 h ago is due");
        assert!(super::folder_build_due(bin, t0 - chrono::Duration::hours(1)), "a marker dated in the future is due");
        std::fs::write(bin.join(super::FOLDER_BUILD_MARKER), "garbage").unwrap();
        assert!(super::folder_build_due(bin, t0), "an unparsable marker is due");
        super::note_folder_build(bin, false, t0);
        super::note_folder_build(bin, true, t0);
        assert!(!bin.join(super::FOLDER_BUILD_MARKER).exists(), "a success removes the marker");
        super::note_folder_build(bin, true, t0);
    }

    /// P17.20: a one-file yt-dlp that does not run fails before any download, and
    /// leaves the dated marker.
    #[tokio::test]
    async fn a_legacy_exe_that_does_not_run_leaves_the_mark_without_the_network() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        std::fs::write(bin.join("yt-dlp.exe"), b"not a program").unwrap();
        let gate = omni_core::update_gate::UpdateGate::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::ensure_ytdl_folder_build(&omni_core::dependencies::DependencyManager::new(bin), "stable", true, &gate),
        )
        .await
        .expect("the attempt ends within 10 s");
        assert!(bin.join(super::FOLDER_BUILD_MARKER).is_file(), "the failed attempt is marked");
        assert!(!super::folder_build_due(bin, chrono::Utc::now()), "the next start skips it");
    }

    #[tokio::test]
    async fn console_mode_never_restricts_the_folders() {
        use omni_core::health::checks;
        let dir = std::env::temp_dir();
        let health = HealthState::new();
        lock_down_install(false, &[dir], &health).await;
        assert!(health.get(checks::LOCKDOWN).is_none(), "a console run must not touch permissions or report on it");
    }

    /// P18.4: a folder the process cannot read, when it is not elevated, gives
    /// the "run as administrator" hint in English then Greek; an elevated
    /// process and any other error keep the error as it is.
    #[test]
    fn a_locked_folder_says_run_as_administrator_only_when_not_elevated() {
        let dir = std::path::Path::new(r"C:\OmniIngest\data");
        let os = std::io::Error::from_raw_os_error;

        let hint = run_as_admin_hint(&os(183), dir, true, false).expect("183 on a folder that is there, not elevated");
        let lines: Vec<&str> = hint.lines().collect();
        assert_eq!(lines.len(), 2, "{hint}");
        assert_eq!(lines[0], r"Access to C:\OmniIngest\data is denied. Run this command in PowerShell opened with 'Run as administrator'.");
        assert_eq!(
            lines[1],
            r#"Δεν επιτρέπεται η πρόσβαση στο C:\OmniIngest\data. Τρέξτε την εντολή σε PowerShell που ανοίξατε με "Εκτέλεση ως διαχειριστής"."#
        );
        assert!(run_as_admin_hint(&os(5), dir, true, false).is_some(), "5, not elevated");
        assert!(run_as_admin_hint(&os(5), dir, false, false).is_some(), "5 on a folder not listed, not elevated");
        assert!(run_as_admin_hint(&std::io::Error::from(std::io::ErrorKind::PermissionDenied), dir, true, false).is_some());

        // Elevated: today's error and its cause, never the hint.
        assert_eq!(run_as_admin_hint(&os(183), dir, true, true), None, "183, elevated");
        assert_eq!(run_as_admin_hint(&os(5), dir, true, true), None, "5, elevated");
        // 183 for a folder that is not there is not a locked folder.
        assert_eq!(run_as_admin_hint(&os(183), dir, false, false), None);
        // Any other error: kept.
        for other in [2, 3, 32, 112] {
            assert_eq!(run_as_admin_hint(&os(other), dir, true, false), None, "os error {other}");
        }
        assert_eq!(run_as_admin_hint(&std::io::Error::other("disk"), dir, true, false), None);
    }

    /// P18.4: the folder named is one that is there and cannot be read; the
    /// root when every folder reads.
    #[test]
    fn the_hint_names_the_install_root_when_every_folder_reads() {
        let root = tempfile::tempdir().unwrap();
        let paths = AppPaths::with_root(root.path(), "config.json");
        paths.ensure_dirs().unwrap();
        assert_eq!(denied_folder(&paths), (paths.root.clone(), true));
    }

    /// P17.2: a watchfolder share that is down at start-up let the daemon exit;
    /// it must start, while temp and bin stay fatal and say which folder failed.
    #[tokio::test]
    async fn an_unreachable_watchfolder_does_not_stop_start_up_but_temp_and_bin_do() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.txt");
        std::fs::write(&file, b"not a folder").unwrap();
        let temp = dir.path().join("temp");
        let bin = dir.path().join("bin");

        super::prepare_folders(&temp, &file.join("wf"), &bin)
            .await
            .expect("a watchfolder that cannot be created is not fatal");
        assert!(temp.is_dir() && bin.is_dir());

        let err = super::prepare_folders(&file.join("temp"), &dir.path().join("wf"), &dir.path().join("bin2"))
            .await
            .expect_err("a temp folder that cannot be created is fatal");
        let text = format!("{err:#}");
        assert!(text.contains("temp folder") && text.contains("x.txt"), "{text}");

        let err = super::prepare_folders(&temp, &dir.path().join("wf"), &file.join("bin"))
            .await
            .expect_err("a bin folder that cannot be created is fatal");
        let text = format!("{err:#}");
        assert!(text.contains("tools folder") && text.contains("x.txt"), "{text}");
    }

    /// P17.2b: the service declines to start only while Setup holds its mark.
    #[test]
    fn the_service_starts_unless_setup_holds_its_mark() {
        use omni_core::setup_mark::Mark;
        assert!(!super::service_may_start(Mark::Held), "Setup is replacing the installation");
        assert!(super::service_may_start(Mark::Absent));
        assert!(super::service_may_start(Mark::Stale), "a leftover mark never keeps the service down");
    }

    /// P17.2b: a held mark is confirmed once, a second later, before the
    /// service declines; anything else starts it.
    #[test]
    fn the_service_declines_only_when_the_mark_is_held_twice() {
        use omni_core::setup_mark::Mark;
        let decide = |seen: &[Mark]| {
            let (mut looks, mut pauses) = (0usize, 0usize);
            let declines = super::setup_holds_the_service(
                || {
                    looks += 1;
                    seen[looks - 1]
                },
                || pauses += 1,
            );
            (declines, looks, pauses)
        };
        assert_eq!(decide(&[Mark::Held, Mark::Held]), (true, 2, 1));
        assert_eq!(decide(&[Mark::Held, Mark::Absent]), (false, 2, 1), "held for an instant by another program");
        assert_eq!(decide(&[Mark::Held, Mark::Stale]), (false, 2, 1));
        assert_eq!(decide(&[Mark::Absent]), (false, 1, 0), "no pause when nothing holds it");
        assert_eq!(decide(&[Mark::Stale]), (false, 1, 0));
    }

    /// P17.2: what the Event Log is given is one line, without a known secret,
    /// at most 600 characters, and cut safely inside non-ASCII text.
    #[test]
    fn the_service_failure_text_is_one_redacted_bounded_line() {
        let secret = "Zq9-test-only-secret-value";
        let redactions = Redactions::new(vec![secret.to_string()]);
        let e = anyhow::anyhow!("token {secret} was refused\r\nby the test server").context("Failed loading configuration\nfrom C:\\OmniTest\\config.json");
        let text = super::service_failure_text(&e, Some(&redactions));
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains('\n') && !text.contains('\r'), "{text}");
        assert!(text.contains("Failed loading configuration") && text.contains("by the test server"), "{text}");

        let long = anyhow::anyhow!("Αποτυχία φόρτωσης ρυθμίσεων ".repeat(60));
        let text = super::service_failure_text(&long, None);
        assert_eq!(text.chars().count(), super::SERVICE_FAILURE_MAX_CHARS);
        const { assert!(super::SERVICE_FAILURE_MAX_CHARS <= 600) };
    }

    /// P17.3: why the queue worker loop ended, from its join result.
    #[tokio::test]
    async fn the_worker_loop_reason_names_a_panic_or_a_return() {
        let panicked = tokio::spawn(async {
            panic!("lease row had no id at https://news.example.gr/a/1?token=T0K");
        })
        .await;
        let reason = super::worker_loop_stop_reason(panicked);
        assert!(reason.starts_with("internal error (panic): lease row had no id"), "{reason}");
        assert!(!reason.contains("token="), "{reason}");
        assert!(super::worker_loop_stop_reason(Ok(())).contains("returned"));
        let aborted = tokio::spawn(std::future::pending::<()>());
        aborted.abort();
        assert_eq!(super::worker_loop_stop_reason(aborted.await), "it was cancelled");
    }

    /// P17.3: `run_daemon`'s wait sees a worker loop that died, and a stop
    /// request that is ready wins over a loop that ended at the same moment.
    #[tokio::test]
    async fn the_daemon_wait_sees_a_dead_worker_loop_and_a_stop_wins_a_tie() {
        let limit = Duration::from_secs(5);
        let mut workers = tokio::spawn(async {
            tokio::task::yield_now().await;
            panic!("the worker loop broke");
        });
        let seen = tokio::time::timeout(limit, super::wait_for_stop(std::future::pending::<()>(), &mut workers))
            .await
            .expect("the wait never saw the dead worker loop");
        assert!(matches!(&seen, super::DaemonStop::WorkerLoop(r) if r.contains("the worker loop broke")), "{seen:?}");

        let mut ended = tokio::spawn(async {});
        while !ended.is_finished() {
            tokio::task::yield_now().await;
        }
        let tie = tokio::time::timeout(limit, super::wait_for_stop(std::future::ready(()), &mut ended)).await.unwrap();
        assert_eq!(tie, super::DaemonStop::Requested, "a normal stop was taken for a failure");
    }

    /// P17.20: a stop during start-up ends the phase where it waits (a blocking
    /// call included), and the run's one pinned stop serves the phase and then
    /// the final wait.
    #[tokio::test]
    async fn a_stop_during_start_up_is_heard_while_a_step_waits() {
        let started = std::time::Instant::now();
        let got = super::unless_stopped(tokio::time::sleep(Duration::from_millis(100)), async {
            let _ = tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(5))).await;
            7
        })
        .await;
        assert_eq!(got, None, "the phase finished before the stop was heard");
        assert!(started.elapsed() < Duration::from_secs(1), "the stop waited {:?} for the start-up step", started.elapsed());

        assert_eq!(super::unless_stopped(std::future::pending::<()>(), async { 7 }).await, Some(7));

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let stop = async move {
            let _ = rx.await;
        };
        tokio::pin!(stop);
        assert_eq!(super::unless_stopped(&mut stop, async { 1 }).await, Some(1));
        tx.send(()).unwrap();
        let mut pending_handle = tokio::spawn(std::future::pending::<()>());
        let seen = tokio::time::timeout(Duration::from_secs(1), super::wait_for_stop(&mut stop, &mut pending_handle))
            .await
            .expect("the stop was not heard by the final wait after the phase");
        assert_eq!(seen, super::DaemonStop::Requested);
        pending_handle.abort();
    }

    /// P27.1: a database that is busy at start-up does not leave a cut copy
    /// `running`; one that never answers does not stop the start. Negative
    /// control: `TRIES` 1 → the first case stays `running`.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_cut_copies_to_dalet_are_settled_after_a_busy_database() {
        use omni_core::models::{JobStatus, NewJob};
        const FILE: &str = "W:/watch/1_ANNA_INGEST.mxf";
        for recovers in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let repo = super::Repository::new(dir.path().join("omni.db")).unwrap();
            let id = repo.enqueue(&NewJob::new("https://example.gr/in/1", "1_ANNA_INGEST", "ANNA"), 72).unwrap().job_id();
            assert!(repo.lease_job_by_id(id, "host:1:0", 120).unwrap());
            assert!(repo.finish(id, "host:1:0", JobStatus::Completed, None, None, Some(FILE)).unwrap());
            assert!(repo.start_ingest_copy(id, FILE, false).unwrap());
            repo.refuse_ingest_copy_ends(true).unwrap();
            let freed = recovers.then(|| {
                let repo = repo.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    repo.refuse_ingest_copy_ends(false).unwrap();
                })
            });
            super::settle_interrupted_ingest_copies(&repo, std::time::Duration::from_millis(if recovers { 600 } else { 5 })).await;
            if let Some(freed) = freed {
                freed.await.unwrap();
            }
            let state = repo.ingest_candidate(id).unwrap().unwrap().copy_state;
            assert_eq!(state.as_deref(), Some(if recovers { "failed" } else { "running" }));
        }
    }

    /// P17.20: start-up hears a Stop from the tool install to the worker loop,
    /// recovery still runs before any lease, and the start-up share calls run
    /// on the blocking pool (bounded where a timeout has a safe answer).
    #[test]
    fn start_up_hears_a_stop_and_asks_no_share_on_the_async_thread() {
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        let at = |needle: &str| daemon.find(needle).unwrap_or_else(|| panic!("`{needle}` not in run_daemon"));
        let flat = daemon.split_whitespace().collect::<Vec<_>>().join(" ");

        // (i) One stop, made before the start-up tool install.
        assert_eq!(daemon.matches("stop_asked(").count(), 1, "run_daemon makes more than one stop");
        assert!(at("stop_asked(") < at("install_pinned("), "the stop is made after the start-up tool install");
        // (ii) The phase and the final wait share it.
        assert_eq!(daemon.matches("unless_stopped(&mut stop,").count(), 1, "the start-up phase is not raced against the stop");
        assert_eq!(flat.matches("wait_for_stop(&mut stop, &mut worker_loop)").count(), 1, "the final wait has a stop of its own");
        // (iii) Nobody else listens for Ctrl+C or reads the service's receiver.
        assert!(!daemon.contains("tokio::signal::ctrl_c("), "run_daemon listens for Ctrl+C outside stop_asked");
        let mode = "let service_mode = service_shutdown_rx.is_some();";
        let after = &daemon[at(mode) + mode.len()..];
        assert_eq!(after.matches("service_shutdown_rx").count(), 1, "the service receiver is used outside the stop");
        assert!(after.contains("stop_asked(service_shutdown_rx.as_mut())"));
        // (iv) Every start-up step that can wait is inside the raced phase.
        let phase = &daemon[at("unless_stopped(&mut stop,")..at("Ok::<_, anyhow::Error>((worker_loop, broadcast_engine))")];
        for step in [
            "selftest::run(",
            "encoder_self_test(",
            "WebServer::run_until_stopped(",
            "recover_with_retries(",
            "sweep_stale_staging(",
            "sampler.sample(",
            "ArchiveSettings::from_config(",
            "same_volume(",
        ] {
            assert!(phase.contains(step), "`{step}` runs outside the start-up phase the stop interrupts");
        }
        // (v) Nothing leases before recovery has run.
        assert!(at("recover_with_retries(") < at("let worker_loop = tokio::spawn("), "the worker loop starts before recovery");
        // No press on «Ingest» before the copies the last stop cut are settled (P27.1).
        assert!(at("settle_interrupted_ingest_copies(") < at("WebServer::run_until_stopped("), "a press comes before the cut copies are settled");
        // (v-b) The folder lockdown always completes: before the raced phase, so a Stop
        // cannot kill icacls between `/inheritance:r` and the grants (P17.20c).
        assert_eq!(daemon.matches("lock_down_install(").count(), 1, "run_daemon locks its folders more than once");
        assert!(at("lock_down_install(") < at("unless_stopped(&mut stop,"), "the folder lockdown runs inside the phase a Stop drops");
        // (vi) The archive overlap and volume checks run on the blocking pool, unbounded.
        let blocking: Vec<String> = call_args(daemon, "spawn_blocking", 1).into_iter().filter_map(|a| a.first().cloned()).collect();
        assert_eq!(daemon.matches("ArchiveSettings::from_config(").count(), 1);
        assert!(blocking.iter().any(|a| a.contains("ArchiveSettings::from_config(")), "the archive check runs on the async thread");
        assert_eq!(daemon.matches("same_volume(").count(), 2);
        assert_eq!(
            blocking.iter().map(|a| a.matches("same_volume(").count()).sum::<usize>(),
            2,
            "a volume comparison runs on the async thread"
        );
        // (vii) The staging sweep is waited for at most its limit.
        assert_eq!(daemon.matches("sweep_stale_staging(").count(), 1);
        assert!(
            call_args(daemon, "on_blocking_thread", 2).iter().any(|a| a.get(1).is_some_and(|f| f.contains("sweep_stale_staging("))),
            "the staging sweep is waited for without a limit"
        );
        // (viii) The watchfolder create at start-up is bounded too.
        let prepare = fn_text(&main, "", "prepare_folders");
        assert!(prepare.contains("on_blocking_thread("), "the watchfolder is created without a limit");
        assert!(!prepare.contains("tokio::fs::create_dir_all(watchfolder)"), "the watchfolder is created on the async thread");
    }

    /// P17.20: dropping a runtime waits for blocking tasks without limit; the
    /// console's exit (every subcommand) waits for them only for a while.
    #[test]
    fn the_console_exit_waits_for_blocking_tasks_only_for_a_while() {
        let main = scan_code(include_str!("main.rs"));
        assert!(!main.contains("#[tokio::main]"), "main's runtime is dropped without a limit");
        let entry = fn_text(&main, "", "main");
        let run = entry.find("block_on(cli_main())").expect("main runs cli_main on its own runtime");
        let bounded = entry.find("rt.shutdown_timeout(RUNTIME_SHUTDOWN_BUDGET)").expect("main's runtime exit is not bounded");
        assert!(run < bounded, "{entry}");
    }

    /// P17.6: start-up recovery that leaves a row unrecovered (or fails) is tried
    /// again before the workers start, up to its limit, and stops once clean.
    #[tokio::test]
    async fn start_up_recovery_is_tried_again_while_a_row_fails() {
        use omni_core::repository::Recovery;
        let pause = Duration::from_millis(1);
        let budget = Duration::from_secs(60);
        let report = |requeued: usize, finished: usize, failed: &[i64]| Recovery {
            found: requeued + finished + failed.len(),
            requeued,
            finished,
            reviewed: 0,
            skipped: 0,
            failed: failed.iter().map(|id| (*id, "database is locked".to_string())).collect(),
        };

        // One row fails twice, then the third try recovers it.
        let mut calls = 0u32;
        let got = super::recover_with_retries(
            || {
                calls += 1;
                let r = match calls {
                    1 => Recovery { skipped: 1, ..report(2, 1, &[7]) },
                    2 => report(0, 0, &[7]),
                    _ => Recovery { skipped: 2, ..report(1, 0, &[]) },
                };
                async move { Ok(r) }
            },
            6,
            pause,
            budget,
        )
        .await
        .unwrap();
        assert_eq!(calls, 3, "not tried again until the row was recovered");
        assert_eq!((got.found, got.requeued, got.finished, got.skipped, got.failed.len()), (4, 3, 1, 3, 0), "{got:?}");

        // Always failing: exactly `tries` calls, the last report returned.
        let mut calls = 0u32;
        let got = super::recover_with_retries(
            || {
                calls += 1;
                let r = report(0, 0, &[i64::from(calls)]);
                async move { Ok(r) }
            },
            4,
            pause,
            budget,
        )
        .await
        .unwrap();
        assert_eq!(calls, 4);
        assert_eq!(got.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [4], "{got:?}");

        // Always failing, with a time limit: far fewer tries than allowed, the last report returned.
        let mut calls = 0u32;
        let got = super::recover_with_retries(
            || {
                calls += 1;
                let r = report(0, 0, &[i64::from(calls)]);
                async move { Ok(r) }
            },
            50,
            Duration::from_millis(20),
            Duration::from_millis(30),
        )
        .await
        .unwrap();
        assert!((1..=5).contains(&calls), "{calls} tries within a 30 ms budget");
        assert_eq!(got.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [i64::from(calls)], "{got:?}");

        // Clean at once: one call.
        let mut calls = 0u32;
        let got = super::recover_with_retries(
            || {
                calls += 1;
                async move { Ok(report(0, 0, &[])) }
            },
            6,
            pause,
            budget,
        )
        .await
        .unwrap();
        assert_eq!((calls, got.failed.len()), (1, 0));

        // An error (the rows could not even be listed) is tried again too.
        let mut calls = 0u32;
        let got = super::recover_with_retries(
            || {
                calls += 1;
                let first = calls == 1;
                async move {
                    if first {
                        Err(anyhow::anyhow!("database is locked"))
                    } else {
                        Ok(report(1, 0, &[]))
                    }
                }
            },
            6,
            pause,
            budget,
        )
        .await
        .unwrap();
        assert_eq!((calls, got.requeued), (2, 1));
    }

    /// P17.6: a panic in a blocking task the reaper tick awaits reaches the tick's
    /// `guarded(…)` and shows on the `tasks` line, as it did when the reap ran inline.
    #[tokio::test]
    async fn a_panic_on_a_blocking_thread_of_the_reaper_reaches_its_guard() {
        use omni_core::health::checks;
        let (faults, health) = (TaskFaults::new(), HealthState::new());
        let r = guarded(&faults, &health, "queue reaper", async {
            super::joined(tokio::task::spawn_blocking(|| -> u32 { panic!("boom in the reap") }).await)
        })
        .await;
        assert!(r.is_none(), "the panic was swallowed as a join error: {r:?}");
        let recent = faults.recent(chrono::Utc::now());
        assert_eq!(recent.len(), 1, "no fault noted");
        assert_eq!(recent[0].0, "queue reaper");
        assert!(recent[0].2.contains("boom in the reap"), "{}", recent[0].2);
        assert_eq!(health.get(checks::TASKS).expect("a tasks line").state, Health::Degraded);

        // A value and a cancelled join pass through unchanged.
        assert_eq!(super::joined(tokio::task::spawn_blocking(|| 7_u32).await).unwrap(), 7);
        let pending = tokio::spawn(std::future::pending::<()>());
        pending.abort();
        assert!(super::joined(pending.await).unwrap_err().is_cancelled());
    }

    /// P17.38c: the worker loop and the engine's second route count downloads
    /// on one semaphore, sized from `max_concurrent_downloads`.
    #[test]
    fn the_worker_loop_and_the_engine_share_the_download_slots() {
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        let shared = concat!("let semaphore = broadcast_engine", ".download_permits();");
        let sized = concat!(".with_download_slots(", "config.max_concurrent_downloads");
        let own = concat!("Semaphore::new(", "max_concurrency)");
        assert_eq!(daemon.matches(shared).count(), 1, "the worker loop does not take the engine's download slots");
        assert_eq!(daemon.matches(sized).count(), 1, "the engine's download slots are not sized from the config");
        assert_eq!(daemon.matches(own).count(), 0, "the worker loop counts downloads on a semaphore of its own");
    }

    /// P25.7: the daemon's repository (reaper, start-up recovery) has the configured
    /// age limit, from the moment it is opened.
    #[test]
    fn the_daemons_repository_has_the_configured_retry_age_limit() {
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        let opened = daemon.split(concat!("let mut repo = Repository::", "new(&db_path)?")).nth(1).expect("run_daemon opens the repository");
        let chain = opened.split(';').next().unwrap();
        assert!(chain.contains(concat!(".with_retry_max_age(", "&config.retry)")), "{chain}");
    }

    /// The source without its test module and without whole-line `//` comments.
    fn scan_code(src: &str) -> String {
        let end = src.find("#[cfg(test)]\nmod tests {").or_else(|| src.find("#[cfg(test)]\r\nmod tests {")).unwrap_or(src.len());
        src[..end].lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    /// The text of `fn {name}` (at `indent`), up to the next item at that indent.
    fn fn_text<'a>(code: &'a str, indent: &str, name: &str) -> &'a str {
        let start = ["fn", "async fn", "pub async fn", "pub fn"]
            .iter()
            .flat_map(|kw| ["(", "<"].map(|open| format!("\n{indent}{kw} {name}{open}")))
            .filter_map(|h| code.find(h.as_str()).map(|i| i + 1))
            .min()
            .unwrap_or_else(|| panic!("fn {name} not found"));
        let rest = &code[start + 1..];
        let end = ["fn ", "async fn ", "pub fn ", "pub async fn ", "pub(crate) fn ", "#[", "/// "]
            .iter()
            .filter_map(|h| rest.find(&format!("\n{indent}{h}")))
            .min()
            .unwrap_or(rest.len());
        &code[start..start + 1 + end]
    }

    /// The first `n` arguments of every `{callee}(` call in `code`, whitespace collapsed.
    fn call_args(code: &str, callee: &str, n: usize) -> Vec<Vec<String>> {
        let needle = format!("{callee}(");
        let mut calls = Vec::new();
        for (i, _) in code.match_indices(needle.as_str()) {
            if code[..i].chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let (mut args, mut cur, mut depth, mut in_str, mut esc) = (Vec::new(), String::new(), 0_i32, false, false);
            for c in code[i + needle.len()..].chars() {
                if in_str {
                    cur.push(c);
                    match (esc, c) {
                        (true, _) => esc = false,
                        (false, '\\') => esc = true,
                        (false, '"') => in_str = false,
                        _ => {}
                    }
                    continue;
                }
                match c {
                    '"' => {
                        in_str = true;
                        cur.push(c);
                    }
                    '(' | '[' | '{' => {
                        depth += 1;
                        cur.push(c);
                    }
                    ')' | ']' | '}' if depth == 0 => break,
                    ')' | ']' | '}' => {
                        depth -= 1;
                        cur.push(c);
                    }
                    ',' if depth == 0 => {
                        args.push(std::mem::take(&mut cur));
                        if args.len() == n {
                            break;
                        }
                    }
                    _ => cur.push(c),
                }
            }
            if args.len() < n && !cur.trim().is_empty() {
                args.push(cur);
            }
            calls.push(args.into_iter().map(|a| a.split_whitespace().collect::<Vec<_>>().join(" ")).collect());
        }
        calls
    }

    /// P17.3b: the panic guards stay wired. Without one of them the original
    /// defect (a background task that dies silently on a panic) comes back
    /// with every other test green.
    #[test]
    fn every_background_task_and_mail_stays_under_its_panic_guard() {
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        let guarded: Vec<String> = call_args(daemon, "guarded", 3).into_iter().filter_map(|a| a.get(2).cloned()).collect();
        for (task, times) in [
            ("Deno install", 1),
            ("browser check", 1),
            ("metrics upkeep", 1),
            ("model check", 1),
            ("scheduler", 2),
            ("alerts", 1),
            ("queue reaper", 1),
            ("share watch", 1),
            ("disk watch", 1),
            ("yt-dlp folder build", 1),
        ] {
            let found = guarded.iter().filter(|a| **a == format!("\"{task}\"")).count();
            assert_eq!(found, times, "`{task}` is not run under guarded(…) in run_daemon {times} time(s); guarded tasks: {guarded:?}");
        }
        // P17.20: the yt-dlp folder build runs in the background, never inline before the
        // panel opens, and after this run's yt-dlp path is resolved.
        let folder_build = call_args(daemon, "guarded", 4)
            .into_iter()
            .find(|a| a.get(2).map(String::as_str) == Some("\"yt-dlp folder build\""))
            .and_then(|a| a.get(3).cloned())
            .expect("the yt-dlp folder build's guarded call");
        assert!(folder_build.contains("ensure_ytdl_folder_build("), "{folder_build}");
        assert_eq!(daemon.matches("ensure_ytdl_folder_build(").count(), 1, "run_daemon installs the folder build outside its guarded task");
        assert!(
            daemon.find("let ytdl_path =").expect("the yt-dlp path") < daemon.find("ensure_ytdl_folder_build(").unwrap(),
            "the folder build is started before this run's yt-dlp path is resolved"
        );
        // P17.12: the worker loop records the disk sampler's figures and asks no volume itself.
        assert!(daemon.contains("record_disks("), "the worker loop does not record the sampler's disk figures");
        assert!(!daemon.contains("check_disks("), "run_daemon reads the disks inline again");
        assert_eq!(
            daemon.matches("disk_space(").count(),
            3,
            "run_daemon reads a volume inline outside start-up's check_archive and the two relieve_low_disk closures"
        );
        let daemon_flat = daemon.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(daemon_flat.contains("let worker_loop = tokio::spawn("), "the worker loop's handle is not kept");
        assert!(daemon_flat.contains("wait_for_stop(&mut stop, &mut worker_loop)"), "run_daemon does not wait on the worker loop");
        // P17.4: the panels' server is retried, never started once and forgotten.
        assert!(daemon.contains("WebServer::run_until_stopped("), "run_daemon does not run the web server under its retry loop");
        assert!(!daemon.contains("WebServer::run("), "run_daemon starts the web server once, with no retry");
        // P17.6: start-up recovery is tried again, row by row, and the reaper (which now
        // looks at the watchfolder) runs on a blocking thread, never on the async one.
        assert!(daemon.contains("recover_with_retries("), "run_daemon does not retry start-up recovery");
        assert!(daemon.contains("recover_on_startup_report("), "run_daemon does not use the row-by-row recovery report");
        let reaper = call_args(daemon, "guarded", 4)
            .into_iter()
            .find(|a| a.get(2).map(String::as_str) == Some("\"queue reaper\""))
            .and_then(|a| a.get(3).cloned())
            .expect("the queue reaper's guarded block");
        assert_eq!(reaper.matches("reap_expired_leases_except(").count(), 1, "{reaper}");
        // P25.8: the reaper asks the one registry the worker loop takes its guards from.
        // With any other it gives a job away whose run still works on it.
        assert_eq!(daemon.matches("BusyJobs::").count(), 1, "run_daemon has more than one BusyJobs");
        assert_eq!(daemon.matches("reaper_busy").count(), 2, "reaper_busy is set or used somewhere else too");
        for (wired, text) in [
            ("let busy_jobs = omni_core::busy::BusyJobs::new();", &daemon_flat),
            ("let busy_worker = busy_jobs.clone();", &daemon_flat),
            ("busy: busy_worker.guard(job.id, &owner)", &daemon_flat),
            ("let reaper_busy = busy_jobs.clone();", &daemon_flat),
            ("let (reap_repo, reap_busy) = (repo_reaper.clone(), reaper_busy.clone());", &reaper),
        ] {
            assert!(text.contains(wired), "the reaper and the workers do not share one BusyJobs: `{wired}` is gone");
        }
        // Both blocking joins of the tick re-raise a panic for the guard.
        assert_eq!(reaper.matches("spawn_blocking(").count(), 2, "{reaper}");
        assert_eq!(reaper.matches("joined(tokio::task::spawn_blocking(").count(), 2, "a join of the reaper tick swallows a panic: {reaper}");
        // The `queue` line is refreshed after the reap and before the held sweep, whose
        // re-raised panic ends the tick.
        let at = |needle: &str| reaper.find(needle).unwrap_or_else(|| panic!("`{needle}` not in the reaper tick: {reaper}"));
        assert!(
            at("reap_expired_leases_except(") < at("queue_watch(") && at("queue_watch(") < at("held::reaper_tick("),
            "the queue check is not between the reap and the held sweep: {reaper}"
        );
        assert!(
            call_args(&reaper, "spawn_blocking", 1).iter().any(|a| a.first().is_some_and(|f| f.contains("reap_expired_leases_except(&reap_busy)"))),
            "the lease reaper runs on the async thread: {reaper}"
        );

        // `main` builds the runtime; the commands run in `cli_main` (P17.20).
        let entry = fn_text(&main, "", "cli_main").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            entry.contains("if matches!(cli.command, None | Some(Commands::Run) | Some(Commands::RunService)) { panics::install("),
            "cli_main() does not install the panic hook for the daemon modes"
        );

        let watcher = scan_code(include_str!("../crates/omni-email/src/watcher.rs"));
        let polling = fn_text(&watcher, "    ", "start_polling_loop");
        assert!(
            call_args(polling, "guarded", 4).iter().any(|a| a.get(2).map(String::as_str) == Some("\"mail\"") && a.get(3).is_some_and(|f| f.contains("poll_and_report("))),
            "the mail poll is not run under guarded(…, \"mail\", …)"
        );
        for name in ["handle", "reprocess_requested"] {
            let n = fn_text(&watcher, "    ", name).matches("panic_as_error(caught(").count();
            assert_eq!(n, 2, "`{name}` has {n} panic_as_error(caught(…)) instead of 2 (the fetch and the reading of a mail)");
        }
    }

    /// P18.25: the desk comes up before the start-up self-tests, and nothing
    /// that takes or runs a job starts before they end: the mail watcher and
    /// the worker loop stay after the encoder self-test, the default-admin
    /// logic and the "checking" lines come before the first request, and the
    /// admin installs are held until the pinned-tools check.
    #[test]
    fn the_desk_comes_up_before_the_self_tests_and_no_job_starts_before_them() {
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        let at = |needle: &str| daemon.find(needle).unwrap_or_else(|| panic!("`{needle}` not in run_daemon"));
        let web = at("WebServer::run_until_stopped(");
        for (before, what) in [
            ("check_default_admin(", "the default-admin check"),
            ("end_default_admin_sessions(", "the end of the default admin's sessions"),
            ("mark_checking(", "the \"checking\" placeholders"),
            ("hold_for_startup(", "the hold on admin tool installs"),
        ] {
            assert!(at(before) < web, "{what} comes after the web server starts");
        }
        assert!(web < at("selftest::run("), "the web server starts after the self-tests (it moved back)");
        assert!(at("encoder_self_test(") < at("start_polling_loop("), "the mail watcher starts before the encoder self-test");
        assert!(at("encoder_self_test(") < at("let worker_loop = tokio::spawn("), "the worker loop starts before the encoder self-test");
        assert!(at("selftest::run(") < at("start_polling_loop("), "the mail watcher starts before the tool and watchfolder self-test");
        assert!(at("pinned_tools_check(") > web, "the pinned-tools check runs before the desk is up");
        assert!(at("encoder_self_test(") < at("pinned_tools_check("), "the pinned-tools check runs before the encoder self-test");
        let release = at("drop(startup_hold)");
        assert!(at("pinned_tools_check(") < release && release < at("start_polling_loop("), "the install hold is released at the wrong place");
        assert_eq!(daemon.matches("hold_for_startup(").count(), 1);
        assert!(at("recover_with_retries(") < at("let worker_loop = tokio::spawn("), "the worker loop starts before recovery");
    }

    /// P18.25 review F2: a pinned-tools check that panicked does not leave its
    /// line on "checking…" for ever.
    #[tokio::test]
    async fn a_pinned_tools_check_that_panicked_is_amber_not_checking() {
        let ok = super::pinned_tools_line(Ok(omni_core::health::Check::ok("pinned builds")));
        assert_eq!((ok.state, ok.detail.as_deref()), (omni_core::health::Health::Ok, Some("pinned builds")));
        let joined = tokio::task::spawn_blocking(|| -> omni_core::health::Check { panic!("hash read failed") }).await;
        let line = super::pinned_tools_line(joined);
        assert_eq!(line.state, omni_core::health::Health::Degraded);
        assert!(!line.is_checking(), "{line:?}");
        assert!(line.detail.as_deref().is_some_and(|d| d.contains("could not be checked")), "{line:?}");
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        assert!(daemon.contains("pinned_tools_line(joined)"), "run_daemon drops a failed pinned-tools check");
    }

    /// P17.21: every scheduler tick (the first at start) re-arms a run a stop
    /// cut short, between its tasks, never beside one; the scheduler starts
    /// after start-up recovery (P17.21d); and the alerts tick refreshes the
    /// `maintenance` line on its own, so a stuck scheduler still shows an
    /// overdue task.
    #[test]
    fn start_up_re_arms_lost_runs_and_the_alerts_tick_refreshes_maintenance() {
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        assert_eq!(daemon.matches("rearm_cut_short_runs(").count(), 1, "run_daemon does not re-arm lost runs exactly once");
        assert_eq!(main.matches("rearm_lost_runs(").count(), 1, "lost runs are re-armed outside rearm_cut_short_runs");
        let at = |needle: &str| daemon.find(needle).unwrap_or_else(|| panic!("`{needle}` not in run_daemon"));
        assert!(at("recover_with_retries(") < at("ensure_scheduled_tasks("), "the scheduler is set up before start-up recovery");
        assert!(at("recover_with_retries(") < at("run_due_tasks("), "the scheduler loop starts before start-up recovery");
        let tick = call_args(daemon, "guarded", 4)
            .into_iter()
            .filter(|a| a.get(2).map(String::as_str) == Some("\"scheduler\""))
            .filter_map(|a| a.get(3).cloned())
            .find(|body| body.contains("run_due_tasks("))
            .expect("the scheduler tick's guarded block");
        let re_arm = tick.find("rearm_cut_short_runs(").unwrap_or_else(|| panic!("the scheduler tick does not re-arm lost runs: {tick}"));
        assert!(re_arm < tick.find("run_due_tasks(").unwrap(), "lost runs are re-armed after the tick's tasks ran: {tick}");
        let alerts = call_args(daemon, "guarded", 4)
            .into_iter()
            .find(|a| a.get(2).map(String::as_str) == Some("\"alerts\""))
            .and_then(|a| a.get(3).cloned())
            .expect("the alerts' guarded block");
        assert!(alerts.contains("maintenance::refresh_health("), "the alerts tick does not refresh the maintenance line: {alerts}");
    }

    /// P17.21: the nightly VACUUM goes through the gate (never under a running
    /// job) and, skipped, is moved to the next night rather than a month on.
    #[test]
    fn the_vacuum_task_goes_through_the_gate() {
        let main = scan_code(include_str!("main.rs"));
        let tasks = fn_text(&main, "", "run_one_task");
        let start = tasks.find("VACUUM_TASK =>").expect("the vacuum arm in run_one_task");
        // Up to the next arm: a line at the arms' indent with a `=>`.
        let mut end = tasks.len();
        let mut at = start + tasks[start..].find('\n').unwrap_or(tasks.len() - start);
        for line in tasks[at..].split_inclusive('\n') {
            let indent = line.len() - line.trim_start().len();
            if indent == 8 && line.contains(" => ") {
                end = at;
                break;
            }
            at += line.len();
        }
        let arm = &tasks[start..end];
        assert!(arm.contains("vacuum_when_idle("), "the vacuum task does not wait for the gate: {arm}");
        assert!(arm.contains("set_task_next_run("), "a vacuum skipped for running jobs is not moved to the next night: {arm}");
        assert!(!tasks.contains("vacuum_database("), "run_one_task compacts the database without the gate");
    }

    /// P17.18: the daemon puts itself in its kill-on-close job before anything
    /// else, so a browser or tool it starts ends with it, and only there.
    #[test]
    fn the_daemon_holds_its_children() {
        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon");
        assert_eq!(daemon.matches("contain_children(").count(), 1, "run_daemon does not join its own job exactly once");
        let at = |needle: &str| daemon.find(needle).unwrap_or_else(|| panic!("`{needle}` not in run_daemon"));
        assert!(at("contain_children(") < at("load_or_last_good("), "run_daemon joins its job only after the config load");
        assert_eq!(main.matches("contain_children(").count(), 1, "contain_children is called outside run_daemon");
        // P17.18b: the browser limit is set once, from the final config,
        // before the first browser (the start-up browser check).
        assert_eq!(daemon.matches("set_browser_limit(").count(), 1, "run_daemon does not set the browser limit exactly once");
        assert!(at("let config = config;") < at("set_browser_limit("), "the browser limit is set before the config is final");
        assert!(at("set_browser_limit(") < at("check_browser("), "the browser limit is set only after the first browser check");
    }

    /// P17.9a: a config.json that cannot be read starts the daemon on its last
    /// good copy, said on the `config` line, in the log and in the Event Log;
    /// a normal start refreshes the copy before the environment is applied.
    #[test]
    fn a_start_on_the_last_good_copy_is_said_and_a_normal_start_refreshes_it() {
        let config_path = std::path::PathBuf::from(r"C:\Station\config.json");
        let mut used = omni_core::config::LastGoodUsed {
            copy: std::path::PathBuf::from(r"C:\Station\data\backups\config\config.json.last-good"),
            error: "config.json is not valid JSON: EOF while parsing".into(),
            missing: false,
        };
        assert_eq!(
            super::last_good_note(&used, &config_path),
            r"config.json could not be used (config.json is not valid JSON: EOF while parsing); the service runs on its last good copy, C:\Station\data\backups\config\config.json.last-good. Correct config.json and restart the service; a save from the admin panel replaces config.json with the settings now in use."
        );
        used.missing = true;
        used.error = "config.json is missing".into();
        assert_eq!(
            super::last_good_note(&used, &config_path),
            r"config.json is missing; the service runs on its last good copy, C:\Station\data\backups\config\config.json.last-good. Copy that file to C:\Station\config.json and restart the service."
        );
        assert_eq!(
            super::last_good_not_written_note(&std::io::Error::other("disk full")),
            "The last good copy of config.json could not be written (disk full); a config.json that cannot be used would then stop the service."
        );

        let main = scan_code(include_str!("main.rs"));
        let daemon = fn_text(&main, "", "run_daemon").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(daemon.contains("omni_core::config::load_or_last_good(&config_path)"), "run_daemon does not read config.json through load_or_last_good");
        assert!(!daemon.contains("AppConfig::load_from_file(&config_path)"), "run_daemon fails on an unreadable config.json");
        let at = |needle: &str| daemon.find(needle).unwrap_or_else(|| panic!("`{needle}` not in run_daemon"));
        assert!(at("let note = last_good_note(used, &config_path);") < at("config_notes.push(note);"), "the note does not reach the `config` line");
        assert!(
            daemon.contains("let message = alerts::mask_addresses(&one_safe_line(&note, log_redactions.as_ref()));")
                && daemon.contains("level: omni_service::eventlog::EventLevel::Warning, message }"),
            "no cleaned Warning for the Event Log"
        );
        assert!(!daemon.contains("error!(\"{note}\")"), "the note is logged twice");
        assert!(daemon.contains("unknown_keys_in_file(read_from)"), "the unknown keys are read from the unreadable file");
        assert!(
            at("config_v2::fatal(&config)") < at("config.refresh_last_good(&config_path)")
                && at(".adopt_secrets(&secret_store)") < at("config.refresh_last_good(&config_path)")
                && at("config.refresh_last_good(&config_path)") < at("apply_env_overrides("),
            "the copy is not refreshed after the checks and the secrets, and before the environment"
        );
        assert!(daemon.contains("if last_good.is_none() { if let Err(e) = config.refresh_last_good(&config_path)"), "the copy is refreshed from itself");
        assert!(
            daemon.contains("warn!(\"The last good copy of config.json was not written: {e}\"); config_notes.push(last_good_not_written_note(&e));"),
            "a copy not written at start does not reach the `config` line"
        );
        assert!(
            at("config_notes.push(last_good_not_written_note(&e));") < at("omni_core::health::checks::CONFIG,"),
            "the note is pushed after the `config` line is set"
        );
    }

    /// P17.9b: `omni-ingest secrets reset` reaches the store's set-aside, and
    /// run_daemon reports the store on the `secrets` health line at start.
    #[test]
    fn secrets_reset_is_a_command_and_the_daemon_reports_the_store() {
        use clap::Parser;
        let cli = super::Cli::try_parse_from(["omni-ingest", "secrets", "reset"]).expect("secrets reset parses");
        assert!(matches!(cli.command, Some(super::Commands::Secrets { action: super::SecretAction::Reset })));

        let main = scan_code(include_str!("main.rs"));
        let entry = fn_text(&main, "", "cli_main").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            entry.contains("SecretAction::Reset => omni_cli::SecretSubcommand::Reset,"),
            "`secrets reset` is not handed to the CLI's reset"
        );
        let daemon = fn_text(&main, "", "run_daemon").split_whitespace().collect::<Vec<_>>().join(" ");
        let at = |needle: &str| daemon.find(needle).unwrap_or_else(|| panic!("`{needle}` not in run_daemon"));
        assert!(
            at("let health = HealthState::new();")
                < at("health.set(omni_core::health::checks::SECRETS, secret_store.check());"),
            "run_daemon does not set the `secrets` line from the store"
        );
    }

    /// P17.21c: retention's file sweeps (std::fs plus a job lookup per
    /// folder) run on one blocking thread, never on an async worker.
    #[test]
    fn retention_sweeps_files_off_the_async_threads() {
        let main = scan_code(include_str!("main.rs"));
        let start = main.find("\"retention\" => {").expect("the retention arm");
        let rest = &main[start..];
        // Up to the next arm: the next line at the arm's indent that is not its closing brace.
        let end = rest
            .match_indices("\n        ")
            .map(|(i, _)| i)
            .find(|&i| rest[i + 9..].chars().next().is_some_and(|c| c != ' ' && c != '}'))
            .unwrap_or(rest.len());
        let arm = &rest[..end];
        let blocking: Vec<String> = call_args(arm, "spawn_blocking", 1).into_iter().filter_map(|a| a.into_iter().next()).collect();
        let sweeps = blocking.iter().find(|b| b.contains("sweep_orphan_job_dirs(")).expect("no spawn_blocking holds the sweeps");
        for (callee, n) in [("sweep_orphan_job_dirs(", 2), ("sweep_finished_attachments(", 1), ("sweep_evidence(", 1), ("sweep_idle_scratch(", 1), ("trim_logs(", 1)] {
            assert_eq!(arm.matches(callee).count(), n, "`{callee}` calls in the retention arm");
            assert_eq!(sweeps.matches(callee).count(), n, "`{callee}` runs outside the blocking closure");
        }
        assert!(arm.contains("sweep_finished_attachments(&repo, &temp_path.join(\"attachments\"), retention_days)"), "the attachments are swept by another rule");
        for f in ["sweep_orphan_job_dirs(", "sweep_finished_attachments(", "sweep_job_dirs("] {
            assert!(!main.contains(&format!("async fn {f}")), "{f} is async again");
        }
    }

    use super::*;
    use omni_core::health::Health;
    use omni_core::models::QueueWatch;

    /// P10.5: the worker holding the lease parks a held job; only it can.
    #[cfg(debug_assertions)]
    #[test]
    fn dev_hold_refuses_the_live_install() {
        let paths = AppPaths::with_root("C:/omni-install", "config.json");
        let live_db = paths.root.join("data").join("omni.db");
        assert!(dev_hold_guard(&paths, false, &paths.root.join("dev").join("omni.db")).is_err(), "no explicit --config");
        assert!(dev_hold_guard(&paths, true, &live_db).is_err(), "the live database");
        assert!(dev_hold_guard(&paths, true, &paths.root.join("dev").join("omni.db")).is_err(), "config.json of the root");
        let dev = AppPaths::with_root("C:/omni-install", "dev/config.json");
        assert!(dev_hold_guard(&dev, true, &dev.root.join("dev").join("omni.db")).is_ok());
        assert!(dev_hold_guard(&dev, true, std::path::Path::new("C:/OMNI-INSTALL/Data/omni.db")).is_err(), "case-insensitive on Windows paths");
    }

    fn ev_row(job_id: i64, mb: i64, age_days: i64, now: chrono::DateTime<chrono::Utc>) -> omni_core::repository::EvidenceRow {
        omni_core::repository::EvidenceRow {
            job_id,
            path: format!("temp/evidence/{job_id}.json"),
            bytes: mb * 1024 * 1024,
            created_at: Some(now - chrono::Duration::days(age_days)),
        }
    }

    #[test]
    fn evidence_over_the_size_cap_goes_oldest_first() {
        let now = chrono::Utc::now();
        // 30 files of 10 MB = 300 MB, oldest first, all recent.
        let rows: Vec<_> = (1..=30).map(|i| ev_row(i, 10, 30 - i.min(29) / 3, now)).collect();
        let max = 200 * 1024 * 1024;
        let gone = evidence_to_delete(&rows, now, 60, max, |_| false, |_| true);
        let kept: i64 = rows.iter().filter(|r| !gone.contains(&r.job_id)).map(|r| r.bytes).sum();
        assert!(kept as u64 <= max, "kept {kept}");
        assert_eq!(gone, (1..=10).collect::<Vec<_>>(), "the ten oldest, in order");
    }

    #[test]
    fn the_evidence_sweep_touches_only_whole_id_json_names() {
        let dir = std::env::temp_dir().join(format!(
            "omni-evidence-sweep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3 * 3600);
        let write = |name: &str, aged: bool| {
            let p = dir.join(name);
            std::fs::write(&p, "{}").unwrap();
            if aged {
                std::fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
            }
        };
        write("7.json", true); // stray, job gone
        write("17.json", true); // has a row, old
        write("abc.json", true);
        write("7.json.bak", true);
        write("8.json", true); // stray, but its job is running
        write("9.json", false); // stray, but written a minute ago
        write("10.json", true); // stray, job exists but is not running

        let now = chrono::Utc::now();
        let mut row = ev_row(17, 1, 20, now);
        row.path = dir.join("17.json").to_string_lossy().into_owned();
        let deleted = std::cell::RefCell::new(Vec::new());
        let lookup = |id: i64| match id {
            8 => JobLookup::Running,
            7 => JobLookup::Missing,
            _ => JobLookup::Present,
        };
        let (removed, stray) = sweep_evidence_with(
            &[row],
            &dir,
            now,
            14,
            200 * 1024 * 1024,
            &lookup,
            &|id| {
                deleted.borrow_mut().push(id);
                true
            },
        );

        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(left, vec!["7.json.bak", "8.json", "9.json", "abc.json"]);
        assert_eq!((removed, stray), (1, 2), "17 by its row; 7 and 10 as strays");
        assert_eq!(*deleted.borrow(), vec![17]);
    }

    #[test]
    fn evidence_of_a_running_job_is_never_chosen() {
        let now = chrono::Utc::now();
        let rows = vec![ev_row(1, 150, 40, now), ev_row(2, 100, 1, now)];
        // Job 1 is oldest, past the age limit, and over the cap, but running.
        let gone = evidence_to_delete(&rows, now, 14, 200 * 1024 * 1024, |id| id == 1, |_| true);
        assert!(!gone.contains(&1));
        assert_eq!(gone, vec![2], "the size cap falls on the next oldest instead");
        let gone = evidence_to_delete(&rows, now, 14, 200 * 1024 * 1024, |id| id == 1, |id| id != 1);
        assert!(!gone.contains(&1), "running wins over a missing job");
    }

    #[test]
    fn evidence_of_a_vanished_job_or_past_the_age_limit_is_chosen() {
        let now = chrono::Utc::now();
        let rows = vec![ev_row(1, 1, 1, now), ev_row(2, 1, 20, now), ev_row(3, 1, 2, now)];
        let gone = evidence_to_delete(&rows, now, 14, 200 * 1024 * 1024, |_| false, |id| id != 3);
        assert_eq!(gone, vec![2, 3]);
        let none = evidence_to_delete(&rows, now, 14, 200 * 1024 * 1024, |_| false, |_| true);
        assert_eq!(none, vec![2], "only the 20-day-old file is past 14 days");
    }

    #[test]
    fn queue_check_is_ok_until_something_is_slow_and_never_down() {
        let ok = queue_check(&QueueWatch {
            waiting: 2,
            running: 1,
            oldest_ready_wait_secs: Some(QUEUE_SLOW_SECS),
            longest_step: Some((3, "DOWNLOAD".into(), 60)),
        }, false);
        assert_eq!(ok.state, Health::Ok);
        assert_eq!(ok.detail.as_deref(), Some("2 waiting, 1 running"));

        let wait = queue_check(&QueueWatch {
            waiting: 1,
            running: 0,
            oldest_ready_wait_secs: Some(42 * 60 + 5),
            longest_step: None,
        }, false);
        assert_eq!(wait.state, Health::Degraded);
        assert!(wait.detail.unwrap().contains("a video has waited 42 min"));

        let step = queue_check(&QueueWatch {
            waiting: 0,
            running: 1,
            oldest_ready_wait_secs: None,
            longest_step: Some((17, "DOWNLOAD".into(), 35 * 60)),
        }, false);
        assert_eq!(step.state, Health::Degraded);
        assert!(step.detail.unwrap().contains("job #17 has been in DOWNLOAD for 35 min"));

        let both = queue_check(&QueueWatch {
            waiting: 1,
            running: 1,
            oldest_ready_wait_secs: Some(42 * 60),
            longest_step: Some((17, "DOWNLOAD".into(), 35 * 60)),
        }, false);
        assert_eq!(both.state, Health::Degraded);
        let d = both.detail.unwrap();
        assert!(d.contains("a video has waited 42 min") && d.contains("job #17 has been in DOWNLOAD for 35 min"));

        // Hysteresis: 27 min stays degraded once degraded, is ok when not; 24 min recovers.
        let near = |mins: i64, was: bool| queue_check(&QueueWatch {
            waiting: 1,
            running: 1,
            oldest_ready_wait_secs: Some(mins * 60),
            longest_step: Some((5, "DOWNLOAD".into(), mins * 60)),
        }, was);
        assert_eq!(near(27, true).state, Health::Degraded);
        assert_eq!(near(27, false).state, Health::Ok);
        assert_eq!(near(24, true).state, Health::Ok);
    }

    /// The code a page's evidence gives a failed job (P10.2): a "no video"
    /// verdict needs the second look; a weak page keeps what it had.
    #[test]
    fn only_four_codes_count_against_a_site() {
        let counting: Vec<&str> = omni_broadcast::errors::ErrorCode::ALL
            .iter()
            .map(|c| c.as_str())
            .filter(|c| omni_core::site_health::counts_against_site(c))
            .collect();
        assert_eq!(
            counting,
            ["UNSUPPORTED_URL", "HTTP_403", "NO_STREAM_FOUND", "VIDEO_UNRESOLVED"],
            "a new ErrorCode must be a conscious choice here"
        );
    }

    /// P11.4 review round 2: what the nightly yt-dlp task does with each verdict.
    /// Only a rollback marks the build rejected; a postponed update writes no
    /// marker, is Skipped and counts a postponed night; an unverified build is a
    /// warning and a failed task, never the INFO "updated" row.
    #[test]
    fn the_nightly_update_maps_each_verdict_honestly() {
        use omni_core::scheduler::TaskOutcome;
        let kept = ytdl_verdict_action(&UpdateVerdict::Kept { checked: 4 }, "stable", "0123456789abcdef");
        assert_eq!((kept.reject, kept.level, kept.outcome, kept.close_breakers, kept.postponed_night), (false, "INFO", TaskOutcome::Ok, true, Some(false)));
        assert!(kept.audit.starts_with("yt-dlp updated (stable channel, sha256 0123456789abcdef); 4 self-check link(s) still work"));

        let back = ytdl_verdict_action(&UpdateVerdict::RolledBack { broken: vec!["X video".into()] }, "stable", "0123456789abcdef");
        assert_eq!((back.reject, back.level, back.outcome, back.postponed_night), (true, "ERROR", TaskOutcome::Failed, Some(false)));
        assert!(back.audit.contains("could not get X video"));

        let later = ytdl_verdict_action(&UpdateVerdict::Postponed { why: "no youtube link could be compared".into() }, "stable", "0123456789abcdef");
        assert_eq!((later.reject, later.level, later.outcome, later.close_breakers, later.postponed_night), (false, "WARN", TaskOutcome::Skipped, false, Some(true)));
        assert!(later.audit.contains("postponed to the next night: no youtube link could be compared"));

        let unknown = ytdl_verdict_action(&UpdateVerdict::Unverified { why: "the swap failed".into() }, "stable", "0123456789abcdef");
        assert_eq!((unknown.reject, unknown.level, unknown.outcome, unknown.close_breakers, unknown.postponed_night), (false, "WARN", TaskOutcome::Failed, false, None));
        assert!(unknown.audit.contains("is live but could not be verified: the swap failed") && !unknown.audit.contains("updated"));
    }

    /// P11.5: only a kept build gives the jobs in review for an extraction
    /// failure a second chance, once per build.
    #[test]
    fn a_kept_ytdlp_build_gives_extraction_failures_a_second_chance() {
        use omni_core::models::{JobStatus, NewJob};
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let id = repo
            .enqueue(&NewJob::new("https://news.example/a", "1_ANNA_TEST", "ANNA"), 24)
            .unwrap()
            .job_id();
        assert!(repo.lease_job_by_id(id, "host:1:0", 180).unwrap());
        assert!(repo.finish(id, "host:1:0", JobStatus::RequiresReview, Some("NO_STREAM_FOUND"), Some("x"), None).unwrap());

        for verdict in [
            UpdateVerdict::RolledBack { broken: vec!["X video".into()] },
            UpdateVerdict::Postponed { why: "busy".into() },
            UpdateVerdict::Unverified { why: "the swap failed".into() },
        ] {
            let act = ytdl_verdict_action(&verdict, "stable", "0123456789abcdef");
            assert_eq!(act.second_chance, None);
            assert_eq!(ytdl_second_chance(&repo, &act), 0, "{verdict:?}");
        }
        assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::RequiresReview);

        let kept = ytdl_verdict_action(&UpdateVerdict::Kept { checked: 4 }, "stable", "0123456789abcdef");
        assert_eq!(ytdl_second_chance(&repo, &kept), 1);
        assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);
        assert_eq!(repo.second_chances(id).unwrap(), vec!["ytdlp:0123456789abcdef".to_string()]);
    }

    /// P11.11b: only a kept yt-dlp build counts as the tool update that gives the
    /// failed mail its one more reading.
    #[test]
    fn only_a_kept_ytdlp_build_is_a_tool_update_for_the_failed_mail() {
        use omni_core::scheduler::TaskOutcome;
        let run = |v: UpdateVerdict| early_update::UpdateRun::new(TaskOutcome::Ok, verdict_reason(&v));
        assert!(ytdl_kept(&run(UpdateVerdict::Kept { checked: 3 })));
        assert!(!ytdl_kept(&run(UpdateVerdict::RolledBack { broken: vec![] })));
        assert!(!ytdl_kept(&run(UpdateVerdict::Postponed { why: "busy".into() })));
        assert!(!ytdl_kept(&run(UpdateVerdict::Unverified { why: "x".into() })));
        assert!(!ytdl_kept(&early_update::UpdateRun::drain_postponed()));
        assert!(!ytdl_kept(&early_update::UpdateRun::new(TaskOutcome::Ok, "already the latest")));
    }

    /// P11.4 review round 1: the admin's cookie «Test» while the platform cools
    /// down after a rate limit says to try again in a few minutes (an error the
    /// card shows), at once, and stores nothing about the jar.
    #[tokio::test(start_paused = true)]
    async fn the_admin_jar_test_during_a_cool_down_says_try_later_and_stores_nothing() {
        use omni_web::state::CookieTester;
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let jar = omni_core::cookies::parse_netscape("x.com", ".x.com\tTRUE\t/\tTRUE\t0\tn\tvalue-123456\n").unwrap();
        repo.put_cookie_jar("x.com", &jar, "admin", chrono::Utc::now()).unwrap();
        let pacer = omni_broadcast::pacing::HostPacer::default();
        pacer.penalize("x", omni_broadcast::pacing::RATE_LIMIT_COOL_DOWN);
        std::fs::create_dir_all(dir.path().join("temp")).unwrap();
        let tester = CookieJarTester { repo: repo.clone(), bin_dir: dir.path().join("bin"), temp_path: dir.path().join("temp"), pacer, ffmpeg: None };
        let t0 = tokio::time::Instant::now();
        let got = tester.test("x.com", "https://x.com/someone/status/1").await;
        assert_eq!(tokio::time::Instant::now(), t0);
        assert_eq!(got, Err(omni_broadcast::cookie_file::JAR_TEST_LIMITED.to_string()));
        assert_eq!(repo.list_cookie_jars().unwrap()[0].last_test_ok, None, "a result was stored");
    }
}
