//! Ordered schema migrations (plan P0.2).
//!
//! The previous `run_migrations` was a single `CREATE TABLE IF NOT EXISTS`
//! batch. That cannot express "add a column", "drop a constraint" or "rewrite
//! legacy rows", so every schema change from Phase 1 onward would have required
//! operators to delete `omni.db` — losing the archive of what went to air.
//!
//! Rules for adding a migration:
//!
//! * Append to [`MIGRATIONS`]; never edit or renumber an existing entry. A
//!   deployed daemon has already recorded that version as applied.
//! * Versions are consecutive, 1 to the last, with no gaps. (Once, at the
//!   wave-2 merge, the mail auto-retry table moved from 45 to 42 so the list
//!   closes up after 39-41; no installation had applied a version above 38.)
//! * Each entry runs exactly once, inside a transaction. A failure rolls the
//!   whole entry back and aborts start-up rather than leaving a half-migrated
//!   database feeding playout.
//! * The database is backed up before any pending migration runs.

use anyhow::{Context, Result};
use rusqlite::Connection;
use tracing::{info, warn};

/// Skip the pre-migration backup above this size; copying a multi-GB file at
/// every start-up would delay ingest more than the backup is worth.
const MAX_BACKUP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// `(version, sql)`, applied in ascending order. Append only.
pub const MIGRATIONS: &[(u32, &str)] = &[
    (
        1,
        // Baseline: the schema as it shipped before the hardening plan. Written
        // with IF NOT EXISTS so an existing production database adopts version 1
        // without any table being recreated.
        r#"
        CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            email TEXT NOT NULL UNIQUE,
            password_hash TEXT NOT NULL,
            role TEXT NOT NULL CHECK(role IN ('admin', 'open_mcr', 'user')),
            full_name TEXT NOT NULL,
            journalist_surname TEXT DEFAULT NULL,
            is_active INTEGER DEFAULT 1,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS sessions (
            token TEXT PRIMARY KEY,
            user_id INTEGER NOT NULL,
            expires_at DATETIME NOT NULL,
            FOREIGN KEY(user_id) REFERENCES users(id) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS queue (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            url TEXT NOT NULL UNIQUE,
            slug TEXT NOT NULL,
            journalist TEXT NOT NULL DEFAULT 'MCR',
            keyword TEXT NOT NULL DEFAULT 'ASSET',
            index_str TEXT NOT NULL DEFAULT '1',
            status TEXT NOT NULL,
            progress REAL DEFAULT 0.0,
            speed TEXT DEFAULT '0 Mbps',
            eta TEXT DEFAULT '--:--',
            priority INTEGER DEFAULT 0,
            error_message TEXT DEFAULT NULL,
            media_format TEXT DEFAULT 'Sony XDCAM HD422 1080i50 (MXF RDD9)',
            file_path TEXT DEFAULT NULL,
            duration_secs REAL DEFAULT 0.0,
            submitted_by_user_id INTEGER DEFAULT NULL,
            email_source TEXT DEFAULT NULL,
            notes TEXT DEFAULT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY(submitted_by_user_id) REFERENCES users(id)
        );

        CREATE TABLE IF NOT EXISTS journalists (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            surname TEXT NOT NULL UNIQUE,
            full_name TEXT NOT NULL,
            emails TEXT NOT NULL,
            default_priority INTEGER DEFAULT 0,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS audit_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            level TEXT NOT NULL,
            category TEXT NOT NULL,
            message TEXT NOT NULL,
            timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
        );
        "#,
    ),
    (
        2,
        // Plan P1.1: explicit job state machine with leases, per-stage timing,
        // error codes and idempotent enqueue.
        //
        // The UNIQUE constraint on queue.url has to go (defect D-10): the same
        // link legitimately recurs -- a different journalist, a re-send after a
        // discard, an MCR override onto an already-known URL. SQLite cannot drop
        // a constraint, so the table is rebuilt. Dedup moves to url_normalized
        // plus a time window, which is a policy the code can reason about rather
        // than a hard error from the database.
        r#"
        CREATE TABLE queue_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            url TEXT NOT NULL,
            url_normalized TEXT,
            slug TEXT NOT NULL,
            journalist TEXT NOT NULL DEFAULT 'MCR',
            keyword TEXT NOT NULL DEFAULT 'ASSET',
            index_str TEXT NOT NULL DEFAULT '1',
            status TEXT NOT NULL,
            stage TEXT NOT NULL DEFAULT 'QUEUED',
            progress REAL DEFAULT 0.0,
            speed TEXT DEFAULT '0 Mbps',
            eta TEXT DEFAULT '--:--',
            priority INTEGER DEFAULT 0,
            attempts INTEGER NOT NULL DEFAULT 0,
            max_attempts INTEGER NOT NULL DEFAULT 3,
            lease_owner TEXT,
            lease_expires_at TEXT,
            stage_started_at TEXT,
            not_before TEXT,
            error_message TEXT DEFAULT NULL,
            error_code TEXT DEFAULT NULL,
            media_format TEXT DEFAULT 'Sony XDCAM HD422 1080i50 (MXF RDD9)',
            file_path TEXT DEFAULT NULL,
            source_path TEXT DEFAULT NULL,
            compliance_json TEXT DEFAULT NULL,
            candidates_json TEXT DEFAULT NULL,
            extraction_method TEXT DEFAULT NULL,
            stage_timings_json TEXT DEFAULT NULL,
            duration_secs REAL DEFAULT 0.0,
            submitted_by_user_id INTEGER DEFAULT NULL,
            email_source TEXT DEFAULT NULL,
            email_message_id TEXT DEFAULT NULL,
            notes TEXT DEFAULT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            delivered_at TEXT DEFAULT NULL,
            completed_at TEXT DEFAULT NULL,
            FOREIGN KEY(submitted_by_user_id) REFERENCES users(id)
        );

        INSERT INTO queue_new (
            id, url, slug, journalist, keyword, index_str, status, progress, speed, eta,
            priority, error_message, media_format, file_path, duration_secs,
            submitted_by_user_id, email_source, notes, created_at, updated_at
        )
        SELECT
            id, url, slug, journalist, keyword, index_str, status, progress, speed, eta,
            priority, error_message, media_format, file_path, duration_secs,
            submitted_by_user_id, email_source, notes, created_at, updated_at
        FROM queue;

        DROP TABLE queue;
        ALTER TABLE queue_new RENAME TO queue;

        -- Rows left mid-flight by the old code have no owner and no lease, so
        -- nothing will ever finish them. They are orphans by definition: record
        -- the stage they died in, then requeue.
        UPDATE queue SET stage = 'EXTRACT'   WHERE status = 'EXTRACTING';
        UPDATE queue SET stage = 'DOWNLOAD'  WHERE status = 'DOWNLOADING';
        UPDATE queue SET stage = 'TRANSCODE' WHERE status = 'TRANSCODING';
        UPDATE queue SET stage = 'REWRAP'    WHERE status = 'REWRAPPING';
        UPDATE queue SET status = 'PENDING', stage = 'QUEUED'
            WHERE status IN ('EXTRACTING','DOWNLOADING','TRANSCODING','REWRAPPING');
        UPDATE queue SET stage = 'DONE' WHERE status IN ('COMPLETED','COMPLETED_MANUAL');

        CREATE INDEX idx_queue_status_prio ON queue(status, priority DESC, created_at ASC);
        CREATE INDEX idx_queue_url_norm    ON queue(url_normalized);
        CREATE INDEX idx_queue_lease       ON queue(status, lease_expires_at);

        -- Per-job timeline shown in the MCR job drawer.
        CREATE TABLE job_events (
            id      INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id  INTEGER NOT NULL,
            at      TEXT NOT NULL,
            stage   TEXT,
            level   TEXT,
            message TEXT,
            FOREIGN KEY(job_id) REFERENCES queue(id) ON DELETE CASCADE
        );
        CREATE INDEX idx_job_events_job ON job_events(job_id, id);

        -- Journalist aliases for Greek name resolution (plan P4.3), as a JSON
        -- array. Declared here so the roster survives a Phase 4 restart.
        ALTER TABLE journalists ADD COLUMN aliases TEXT NOT NULL DEFAULT '[]';
        "#,
    ),
    (
        3,
        // Session hardening (plan P2.2). Sessions carried only a token, a user
        // and an expiry, so an admin could neither see nor end the sessions on
        // their account, and there was no idle timeout -- an unattended MCR
        // browser stayed authenticated for the full absolute lifetime.
        //
        // Existing rows are backfilled with 'now' rather than dropped: a
        // migration that logs the whole newsroom out mid-bulletin is a worse
        // failure than one stale `last_seen_at`.
        r#"
        ALTER TABLE sessions ADD COLUMN created_at   TEXT NOT NULL DEFAULT '';
        ALTER TABLE sessions ADD COLUMN last_seen_at TEXT NOT NULL DEFAULT '';
        ALTER TABLE sessions ADD COLUMN ip           TEXT;
        ALTER TABLE sessions ADD COLUMN user_agent   TEXT;

        UPDATE sessions
           SET created_at   = strftime('%Y-%m-%dT%H:%M:%fZ','now'),
               last_seen_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE created_at = '';

        CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);

        -- Login attempts are audited so a lockout can be explained after the
        -- fact ("who was hitting it, from where"). Kept out of audit_log
        -- because that table is what the panel shows operators, and a brute
        -- force would bury every operational message in it.
        CREATE TABLE IF NOT EXISTS login_attempts (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            at         TEXT NOT NULL,
            email      TEXT,
            ip         TEXT,
            successful INTEGER NOT NULL DEFAULT 0,
            reason     TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_login_attempts_at ON login_attempts(at);
        "#,
    ),
    (
        4,
        // Maintenance scheduling (plan P6.6).
        //
        // The previous scheduler was `if now.format("%H") == "03"` inside an
        // hourly tick. Three problems it could not express: a task that should
        // run at 03:30 rather than on the hour; a task that was missed because
        // the machine was off at 03:00 and should run at next start; and any
        // record at all of whether last night's run worked. Persisting
        // `next_run` answers all three.
        r#"
        CREATE TABLE IF NOT EXISTS scheduled_tasks (
            name         TEXT PRIMARY KEY,
            enabled      INTEGER NOT NULL DEFAULT 1,
            next_run     TEXT,
            last_run     TEXT,
            last_outcome TEXT,
            last_error   TEXT,
            last_ms      INTEGER
        );
        "#,
    ),
    (
        5,
        // Per-message idempotency for email ingest (plan P4.2, defect E-07).
        //
        // A server can present a message as unread again: an IMAP flag lost
        // on reconnect, a Graph move that failed after the jobs were queued,
        // a journalist dragging it back to the inbox. Keyed on the RFC 5322
        // Message-ID, which survives all three, so the second sighting is
        // recognised instead of re-parsed. `jobs_json` lists what the message
        // produced, for the summary reply (plan P5.2).
        r#"
        CREATE TABLE IF NOT EXISTS processed_mail (
            internet_message_id TEXT PRIMARY KEY,
            source_id    TEXT,
            processed_at TEXT NOT NULL,
            outcome      TEXT NOT NULL,
            from_address TEXT,
            subject      TEXT,
            jobs_json    TEXT NOT NULL DEFAULT '[]'
        );
        CREATE INDEX IF NOT EXISTS idx_processed_mail_at ON processed_mail(processed_at);
        "#,
    ),
    (
        6,
        // Where the last mail poll got to, per mailbox (plan P4.8).
        //
        // The station's Graph app has `Mail.Read` only, so nothing can be
        // marked read or moved: "unread" says nothing about what the daemon
        // has handled. The poll lists what changed since this point (minus an
        // overlap) and `processed_mail` decides what is new. Losing the row
        // costs Graph calls, never a duplicate job.
        r#"
        CREATE TABLE IF NOT EXISTS mail_checkpoints (
            mailbox        TEXT PRIMARY KEY,
            modified_since TEXT NOT NULL,
            updated_at     TEXT NOT NULL
        );
        "#,
    ),
    (
        7,
        // The newsroom taxonomy (plan P4.17): groups (the news desk, each
        // show) and who belongs to which. `position` orders a person's
        // groups; position 0 is their default. A group is a label on the job
        // and never changes a file name or a delivery path.
        r#"
        CREATE TABLE IF NOT EXISTS groups (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            code        TEXT NOT NULL UNIQUE,
            name        TEXT NOT NULL,
            kind        TEXT NOT NULL DEFAULT 'show',
            keywords    TEXT NOT NULL DEFAULT '[]',
            description TEXT NOT NULL DEFAULT '',
            created_at  TEXT
        );
        CREATE TABLE IF NOT EXISTS journalist_groups (
            journalist_id INTEGER NOT NULL REFERENCES journalists(id) ON DELETE CASCADE,
            group_id      INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
            position      INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (journalist_id, group_id)
        );
        "#,
    ),
    (
        8,
        // The group a job was queued for (plan P4.18): a label for the
        // panels, never used for naming or delivery. A job keeps its label
        // if the group is later deleted.
        r#"
        ALTER TABLE queue ADD COLUMN group_code TEXT;
        "#,
    ),
    (
        9,
        // Mail an operator asked to have read again (plan P4.25). The
        // watcher fetches each by its provider id on its next poll and runs
        // it through the parser as if new; a checkpoint rewind would not
        // reach a mail changed long ago. `attempts` counts failed tries.
        r#"
        CREATE TABLE IF NOT EXISTS mail_reprocess (
            internet_message_id TEXT PRIMARY KEY,
            source_id    TEXT NOT NULL,
            requested_at TEXT NOT NULL,
            requested_by TEXT,
            attempts     INTEGER NOT NULL DEFAULT 0
        );
        "#,
    ),
    (
        10,
        // The nightly self-check (plan P6.7): links known to hold a video,
        // one per route a job can take, checked without downloading. The
        // defaults are seeded here, once, so links an operator deletes stay
        // deleted. `last_ok` is NULL until the first check.
        r#"
        CREATE TABLE IF NOT EXISTS selfcheck_links (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            label           TEXT NOT NULL,
            url             TEXT NOT NULL UNIQUE,
            last_checked_at TEXT,
            last_ok         INTEGER,
            last_detail     TEXT,
            last_ok_at      TEXT,
            failing_since   TEXT,
            created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
        );
        INSERT OR IGNORE INTO selfcheck_links (label, url) VALUES
            ('YouTube', 'https://www.youtube.com/watch?v=jNQXAC9IVRw'),
            ('Instagram reel', 'https://www.instagram.com/reel/Dd615LBN4QM/'),
            ('Facebook video', 'https://www.facebook.com/ingr.officialpage/videos/1245278808680006/'),
            ('TikTok', 'https://www.tiktok.com/@glasatnabulgaria/video/7690626350159318305'),
            ('X (Twitter) video', 'https://x.com/i/status/2100509173943288138'),
            ('Streamable', 'https://streamable.com/531cym'),
            ('News article, glomex player', 'https://www.neakriti.gr/life/2202679_katerina-liolioy-makari-na-me-axiosei-o-theos-na-kano-ena-i-dyo-paidia-ti-eipe-gia'),
            ('News article, Instagram embed', 'https://www.iefimerida.gr/zoi/keit-mintleton-doyleies-spitioy-prigkipa-goyiliam'),
            ('News article, YouTube embed', 'https://www.bovary.gr/people-and-style/glam-stars/tzoni-ntep-entyposiaki-metamorfosi-gkriza-mallia');
        "#,
    ),
    (
        11,
        // MCR desk paging (plan P7.1): "Clear finished" takes delivered jobs
        // off the live queue without deleting them; they stay under
        // Completed, where they can be downloaded again.
        r#"
        ALTER TABLE queue ADD COLUMN cleared_at TEXT;
        CREATE INDEX IF NOT EXISTS idx_queue_status_completed ON queue(status, completed_at);
        "#,
    ),
    (
        12,
        // "ΓΙΑ ΠΛΑΝΑ: 2 ΠΡΩΤΑ ΒΙΝΤΕΟ" (plan P4.33): how many of an article's
        // videos the journalist asked for. NULL means all of them.
        r#"
        ALTER TABLE queue ADD COLUMN max_videos INTEGER;
        "#,
    ),
    (
        13,
        // The MCR mail view (plan P7.6): what each mail said, so the desk can
        // show it next to the jobs it produced. `body_text` is the readable
        // text (never the HTML) and is cleared by the nightly retention task
        // after `mail_text_retention_days`; the rest stays with the row.
        //
        // `parent_job_id`: the job whose article an article sibling (1B, 1C)
        // or an offer MCR queued came from. Rows queued before this have it
        // only in their notes, in the two forms the planner and the offer
        // route write; CAST keeps the leading digits of "123: https://…".
        r#"
        ALTER TABLE processed_mail ADD COLUMN received_at      TEXT;
        ALTER TABLE processed_mail ADD COLUMN from_name        TEXT;
        ALTER TABLE processed_mail ADD COLUMN to_addrs         TEXT;
        ALTER TABLE processed_mail ADD COLUMN cc_addrs         TEXT;
        ALTER TABLE processed_mail ADD COLUMN body_text        TEXT;
        ALTER TABLE processed_mail ADD COLUMN attachments_json TEXT;
        ALTER TABLE processed_mail ADD COLUMN parse_json       TEXT;
        CREATE INDEX IF NOT EXISTS idx_processed_mail_received ON processed_mail(received_at);

        ALTER TABLE queue ADD COLUMN parent_job_id INTEGER;
        UPDATE queue
           SET parent_job_id = CAST(substr(notes, length('Also in the article of job #') + 1) AS INTEGER)
         WHERE notes LIKE 'Also in the article of job #%';
        UPDATE queue
           SET parent_job_id = CAST(substr(notes, length('Offered from the article of job #') + 1) AS INTEGER)
         WHERE notes LIKE 'Offered from the article of job #%';
        UPDATE queue SET parent_job_id = NULL WHERE parent_job_id <= 0;
        CREATE INDEX IF NOT EXISTS idx_queue_email_message ON queue(email_message_id);
        CREATE INDEX IF NOT EXISTS idx_queue_parent        ON queue(parent_job_id);
        "#,
    ),
    (
        14,
        // Self-check links for the routes added on 2026-10-07 (P3.8–P3.13):
        // a news agency page whose video only its own API names, an article
        // whose first embedded X post is photos only, and the same article
        // with the "-ΒΙΝΤΕΟ" a sender glued on (404 as sent). Seeded once,
        // like migration 10's: an operator's deletion sticks.
        r#"
        INSERT OR IGNORE INTO selfcheck_links (label, url) VALUES
            ('News agency video page (ΑΠΕ-ΜΠΕ API)', 'https://www.amna.gr/home/videos/1028434/Proores-ekloges-stin-Ispania-stis-29-Noembriou--anakoinose-o-P-Santseth'),
            ('News article, X embeds, first one photos only', 'https://www.news247.gr/kosmos/rosia-apo-agnosti-pnevmonia-o-thanatos-tis-erevnitrias-ti-leei-gia-tin-panoli-o-pou/'),
            ('Link with "-ΒΙΝΤΕΟ" glued on by the sender', 'https://www.news247.gr/kosmos/rosia-apo-agnosti-pnevmonia-o-thanatos-tis-erevnitrias-ti-leei-gia-tin-panoli-o-pou/-ΒΙΝΤΕΟ');
        "#,
    ),
    (
        15,
        // Page evidence of failed news-page jobs (P10.1): one capped JSON
        // file per job under temp/evidence; the row is what retention walks.
        r#"
        CREATE TABLE IF NOT EXISTS job_evidence (
            job_id     INTEGER PRIMARY KEY,
            path       TEXT NOT NULL,
            bytes      INTEGER NOT NULL,
            created_at TEXT NOT NULL
        );
        "#,
    ),
    (
        16,
        // Per news site: has it started failing (P10.3)? `recent` is the last
        // 20 outcomes as '1'/'0'; `llm_breaker_until` is for a later item.
        r#"
        CREATE TABLE IF NOT EXISTS site_stats (
            domain            TEXT PRIMARY KEY,
            recent            TEXT NOT NULL DEFAULT '',
            consecutive_fail  INTEGER NOT NULL DEFAULT 0,
            last_ok_at        TEXT,
            last_fail_at      TEXT,
            last_code         TEXT,
            state             TEXT NOT NULL DEFAULT 'healthy',
            state_since       TEXT,
            llm_breaker_until TEXT,
            updated_at        TEXT NOT NULL
        );
        "#,
    ),
    (
        17,
        // Recent known-good article links per frequent news site, re-checked
        // each night and when a site starts failing (P10.4). Not
        // `selfcheck_links`: that list also decides whether a yt-dlp update
        // is kept. `added_at` is when the job that proved the link finished.
        r#"
        CREATE TABLE IF NOT EXISTS site_canaries (
            id              INTEGER PRIMARY KEY,
            domain          TEXT NOT NULL,
            url             TEXT NOT NULL UNIQUE,
            job_id          INTEGER,
            added_at        TEXT NOT NULL,
            last_checked_at TEXT,
            last_ok         INTEGER,
            last_detail     TEXT,
            fail_count      INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_site_canaries_domain ON site_canaries(domain);
        "#,
    ),
    (
        18,
        // A finished video held back from the watchfolder until MCR approves
        // it (P10.5), bound to its SHA-256. `decision`: NULL (waiting) |
        // approved | rejected | expired | superseded | delivered.
        r#"
        CREATE TABLE IF NOT EXISTS held_outputs (
            job_id     INTEGER PRIMARY KEY,
            path       TEXT NOT NULL,
            bytes      INTEGER NOT NULL,
            sha256     TEXT NOT NULL,
            duration   REAL,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            decision   TEXT,
            decided_by TEXT,
            decided_at TEXT,
            reason     TEXT,
            delivered_path TEXT
        );
        "#,
    ),
    (
        19,
        // Learned page recipes (P10.10), bounded and scored per site. `hash`
        // is scope + recipe; `steps_hash` is the steps alone, so one set of
        // steps can be shared by every site that uses the same video player.
        // A tombstone keeps a recipe MCR rejected from coming back.
        r#"
        CREATE TABLE IF NOT EXISTS recipes (
            id             INTEGER PRIMARY KEY,
            hash           TEXT NOT NULL UNIQUE,
            steps_hash     TEXT NOT NULL,
            scope_kind     TEXT NOT NULL,
            scope_key      TEXT NOT NULL,
            family         TEXT,
            recipe_json    TEXT NOT NULL,
            dsl_version    INTEGER NOT NULL,
            origin         TEXT NOT NULL,
            state          TEXT NOT NULL,
            created_at     TEXT NOT NULL,
            retired_at     TEXT,
            retired_reason TEXT,
            revived_at     TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_recipes_scope ON recipes(scope_kind, scope_key);
        CREATE INDEX IF NOT EXISTS idx_recipes_steps ON recipes(steps_hash);
        CREATE TABLE IF NOT EXISTS recipe_sites (
            recipe_id        INTEGER NOT NULL REFERENCES recipes(id) ON DELETE CASCADE,
            domain           TEXT NOT NULL,
            alpha            REAL NOT NULL DEFAULT 1,
            beta             REAL NOT NULL DEFAULT 1,
            scored_at        TEXT NOT NULL,
            created_at       TEXT NOT NULL,
            approvals        INTEGER NOT NULL DEFAULT 0,
            rejections       INTEGER NOT NULL DEFAULT 0,
            uses             INTEGER NOT NULL DEFAULT 0,
            consecutive_fail INTEGER NOT NULL DEFAULT 0,
            pass_streak      INTEGER NOT NULL DEFAULT 0,
            state            TEXT NOT NULL DEFAULT 'candidate',
            suspended_reason TEXT,
            suspended_at     TEXT,
            last_used_at     TEXT,
            last_ok_at       TEXT,
            PRIMARY KEY (recipe_id, domain)
        );
        CREATE INDEX IF NOT EXISTS idx_recipe_sites_domain ON recipe_sites(domain);
        CREATE TABLE IF NOT EXISTS recipe_tombstones (
            hash   TEXT PRIMARY KEY,
            reason TEXT NOT NULL,
            at     TEXT NOT NULL,
            steps_hash TEXT,
            scope_kind TEXT,
            scope_key  TEXT
        );
        CREATE TABLE IF NOT EXISTS recipe_bars (
            steps_hash TEXT NOT NULL,
            domain     TEXT NOT NULL,
            at         TEXT NOT NULL,
            PRIMARY KEY (steps_hash, domain)
        );
        "#,
    ),
    (
        20,
        // One row per run of the repair ladder on a job (P10.11a): what it
        // tried, the verified candidates in rank order (`candidates_json`,
        // at most 32 KiB), and the full hash of the recipe behind the top
        // candidate so MCR's decision can find it. `held_url` is the exact
        // address that was held, `next_index` its place in the list, and
        // `mcr_decision` (approved | rejected | expired) is what the desk
        // later decided about it. Goes with its job and after 90 days.
        r#"
        CREATE TABLE IF NOT EXISTS repair_attempts (
            id              INTEGER PRIMARY KEY,
            job_id          INTEGER NOT NULL REFERENCES queue(id) ON DELETE CASCADE,
            started_at      TEXT NOT NULL,
            finished_at     TEXT,
            mode            TEXT NOT NULL,
            rung            TEXT,
            outcome         TEXT,
            recipe_hash     TEXT,
            recipe_id       INTEGER,
            domain          TEXT,
            llm_calls       INTEGER NOT NULL DEFAULT 0,
            tokens_in       INTEGER NOT NULL DEFAULT 0,
            tokens_out      INTEGER NOT NULL DEFAULT 0,
            candidates_json TEXT,
            next_index      INTEGER NOT NULL DEFAULT 0,
            duration_ms     INTEGER,
            held_url        TEXT,
            mcr_decision    TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_repair_attempts_job ON repair_attempts(job_id);
        "#,
    ),
    (
        21,
        // What the approval card shows next to a held repaired video
        // (P10.11b): how far the article's picture is from the closest frame
        // of the preview (a dHash distance; NULL = no article picture or no
        // comparison), the time of that frame, the host the picture came from,
        // and the length the page itself stated for its video.
        r#"
        ALTER TABLE repair_attempts ADD COLUMN image_distance   INTEGER;
        ALTER TABLE repair_attempts ADD COLUMN image_frame_secs REAL;
        ALTER TABLE repair_attempts ADD COLUMN image_host       TEXT;
        ALTER TABLE repair_attempts ADD COLUMN expected_secs    REAL;
        "#,
    ),
    (
        22,
        // The LLM rung's limits (P10.12): calls and tokens per local day (the
        // daily cap lives here, so it holds across restarts and jobs), and the
        // page bundles sent in the last 24 h (the same bundle is not sent twice).
        r#"
        CREATE TABLE IF NOT EXISTS llm_usage (
            day        TEXT PRIMARY KEY,
            calls      INTEGER NOT NULL DEFAULT 0,
            tokens_in  INTEGER NOT NULL DEFAULT 0,
            tokens_out INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS repair_llm_sent (
            hash   TEXT PRIMARY KEY,
            domain TEXT NOT NULL,
            at     TEXT NOT NULL
        );
        "#,
    ),
    (
        23,
        // Videos MCR called «Λάθος βίντεο» (P10.13): per page domain, the
        // host and path (no scheme, query or fragment) of the address, kept
        // 30 days (`until`), at most 50 per domain. The repair ladder drops
        // any candidate with such a pattern before the gate.
        r#"
        CREATE TABLE IF NOT EXISTS repair_skips (
            domain  TEXT NOT NULL,
            pattern TEXT NOT NULL,
            until   TEXT NOT NULL,
            PRIMARY KEY (domain, pattern)
        );
        "#,
    ),
    (
        24,
        // What the overnight self-heal found per broken site (P10.14): one row
        // per run, a host and a recipe hash only (no page address). Kept 30
        // days, at most 500 rows; MCR's morning line and the admin card read it.
        r#"
        CREATE TABLE IF NOT EXISTS selfheal_reports (
            id          INTEGER PRIMARY KEY,
            domain      TEXT NOT NULL,
            at          TEXT NOT NULL,
            outcome     TEXT NOT NULL,
            recipe_hash TEXT,
            origin      TEXT,
            pages       INTEGER NOT NULL DEFAULT 0,
            detail      TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_selfheal_reports_at ON selfheal_reports(at);
        "#,
    ),
    (
        25,
        // Why MCR rejected a held video (P10.15a): `wrong_video` or another
        // reason, written with the decision, so the repair report counts each
        // rejection by its own reason. Rows from before have none (count as other).
        r#"
        ALTER TABLE repair_attempts ADD COLUMN mcr_reason TEXT;
        "#,
    ),
    (
        26,
        // Cookie jars for login-walled sites (P3.5). `sealed` is the Netscape text
        // under machine-scope DPAPI; every other column is safe to show. One jar per
        // registrable domain (x.com also serves twitter.com).
        r#"
        CREATE TABLE IF NOT EXISTS cookie_jars (
            domain           TEXT PRIMARY KEY,
            sealed           BLOB NOT NULL,
            cookie_count     INTEGER NOT NULL,
            expires_min      TEXT,
            updated_at       TEXT NOT NULL,
            updated_by       TEXT NOT NULL,
            last_test_at     TEXT,
            last_test_ok     INTEGER,
            last_test_detail TEXT,
            last_sample_url  TEXT
        );
        "#,
    ),
    (
        27,
        // The journalist's own "tell me when it is delivered" choice (P7.3). Only
        // stored here; sending is a later item.
        r#"
        ALTER TABLE users ADD COLUMN notify_on_completion INTEGER NOT NULL DEFAULT 0;
        "#,
    ),
    (
        28,
        // The end-to-end benchmark (P6.4): the stored 65-link corpus, one row per run and one
        // per target of a run. A result keeps the host of the stream it found, never the address.
        r#"
        CREATE TABLE IF NOT EXISTS benchmark_targets (
            id       INTEGER PRIMARY KEY,
            idx      INTEGER NOT NULL UNIQUE,
            url      TEXT NOT NULL,
            domain   TEXT NOT NULL,
            category TEXT NOT NULL,
            friction TEXT NOT NULL,
            expected TEXT NOT NULL CHECK (expected IN ('pass','expected_fail')),
            note     TEXT
        );
        CREATE TABLE IF NOT EXISTS benchmark_runs (
            id           INTEGER PRIMARY KEY,
            started_at   TEXT NOT NULL,
            finished_at  TEXT,
            heartbeat_at TEXT NOT NULL,
            owner        TEXT NOT NULL CHECK (owner IN ('daemon','cli')),
            paused       INTEGER NOT NULL DEFAULT 0,
            mode         TEXT NOT NULL CHECK (mode IN ('extract','full')),
            state        TEXT NOT NULL CHECK (state IN ('running','done','failed','abandoned')),
            params_json  TEXT NOT NULL,
            summary_json TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_benchmark_runs_state ON benchmark_runs(state, mode);
        CREATE TABLE IF NOT EXISTS benchmark_results (
            run_id        INTEGER NOT NULL REFERENCES benchmark_runs(id) ON DELETE CASCADE,
            target_id     INTEGER NOT NULL REFERENCES benchmark_targets(id),
            extract_ok    INTEGER,
            extract_ms    INTEGER,
            method        TEXT,
            candidates    INTEGER,
            download_ok   INTEGER,
            download_ms   INTEGER,
            transcode_ms  INTEGER,
            verify_ok     INTEGER,
            total_ms      INTEGER,
            error_code    TEXT,
            stream_host   TEXT,
            PRIMARY KEY (run_id, target_id)
        );
        "#,
    ),
    (
        29,
        // Site furniture (P3.16): which videos the browser saw on which article of a site. An
        // article is known by several addresses (a short link, the address it ended on, its
        // canonical), all aliases of one article id. Hashes only; a stream address may carry a token.
        r#"
        CREATE TABLE IF NOT EXISTS site_video_pages (
            domain     TEXT NOT NULL,
            page_hash  TEXT PRIMARY KEY,
            article_id TEXT NOT NULL,
            seen_at    TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_site_video_pages_article ON site_video_pages(article_id);
        CREATE TABLE IF NOT EXISTS site_videos (
            domain     TEXT NOT NULL,
            video_hash TEXT NOT NULL,
            article_id TEXT NOT NULL,
            seen_at    TEXT NOT NULL,
            PRIMARY KEY (domain, video_hash, article_id)
        );
        CREATE INDEX IF NOT EXISTS idx_site_videos_seen ON site_videos(domain, video_hash, seen_at);
        "#,
    ),
    (
        30,
        // A recipe's trust on a site never comes back after an MCR rejection (P10.16b): one row
        // per recipe steps and site, kept for good (it outlives the attempt, the job, the site row
        // and the recipe's promotion). Filled from what the older rejections left behind.
        r#"
        CREATE TABLE IF NOT EXISTS recipe_site_rejections (
            steps_hash TEXT NOT NULL,
            domain     TEXT NOT NULL,
            first_at   TEXT NOT NULL,
            last_at    TEXT NOT NULL,
            count      INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (steps_hash, domain)
        );
        INSERT OR IGNORE INTO recipe_site_rejections (steps_hash, domain, first_at, last_at, count)
        SELECT r.steps_hash, a.domain, MIN(a.started_at), MAX(a.started_at), COUNT(*)
        FROM repair_attempts a JOIN recipes r ON r.hash = a.recipe_hash
        WHERE a.mcr_decision = 'rejected' AND a.domain IS NOT NULL AND a.domain <> ''
        GROUP BY r.steps_hash, a.domain;
        INSERT OR IGNORE INTO recipe_site_rejections (steps_hash, domain, first_at, last_at, count)
        SELECT t.steps_hash, a.domain, MIN(a.started_at), MAX(a.started_at), COUNT(*)
        FROM repair_attempts a JOIN recipe_tombstones t ON t.hash = a.recipe_hash
        WHERE a.mcr_decision = 'rejected' AND a.domain IS NOT NULL AND a.domain <> '' AND t.steps_hash IS NOT NULL
        GROUP BY t.steps_hash, a.domain;
        INSERT OR IGNORE INTO recipe_site_rejections (steps_hash, domain, first_at, last_at, count)
        SELECT r.steps_hash, s.domain, MIN(s.created_at), MAX(COALESCE(s.suspended_at, s.created_at)), MAX(s.rejections)
        FROM recipe_sites s JOIN recipes r ON r.id = s.recipe_id
        WHERE s.rejections > 0
        GROUP BY r.steps_hash, s.domain;
        "#,
    ),
    (
        31,
        // Indexes for the queries the panels poll (P1.21), and what the scheduled
        // retention walks: a user's jobs, the inbox's window over queue and
        // processed_mail, the desk counters, the audit timestamp, session expiry.
        // `idx_processed_mail_when` is an expression index: the queries must
        // spell the expression exactly the same.
        r#"
        CREATE INDEX IF NOT EXISTS idx_queue_user_created ON queue(submitted_by_user_id, created_at);
        CREATE INDEX IF NOT EXISTS idx_queue_created      ON queue(created_at);
        CREATE INDEX IF NOT EXISTS idx_queue_counts       ON queue(status, cleared_at, completed_at);
        CREATE INDEX IF NOT EXISTS idx_processed_mail_when ON processed_mail(COALESCE(received_at, processed_at));
        CREATE INDEX IF NOT EXISTS idx_audit_logs_ts      ON audit_logs(timestamp);
        CREATE INDEX IF NOT EXISTS idx_sessions_expires   ON sessions(expires_at);
        "#,
    ),
    (
        32,
        // Session tokens are stored as a SHA-256 hex digest from here on (P2.19), so
        // a copy of omni.db no longer replays a live session. Existing rows hold the
        // plaintext token, which SQL cannot convert: everyone signs in once.
        r#"
        DELETE FROM sessions;
        "#,
    ),
    (
        33,
        // Where a delivery is about to rename its file, written by the lease holder just
        // before the rename (P1.22). A job found RUNNING at start-up with a file of that
        // size at that path is finished as delivered instead of requeued and delivered twice.
        r#"
        ALTER TABLE queue ADD COLUMN delivering_to TEXT;
        ALTER TABLE queue ADD COLUMN delivering_bytes INTEGER;
        -- 1 once the lease holder recorded that very path after the rename; only read
        -- while delivering_to is set, and reset by every new marker.
        ALTER TABLE queue ADD COLUMN delivering_recorded INTEGER;
        "#,
    ),
    (
        34,
        // A finished, verified video whose watchfolder could not be written waits for it
        // (P11.2a): `delivery_wait` = 1 while it waits, and the file that will be delivered,
        // its size and its SHA-256, so the wait never re-downloads, re-encodes or delivers
        // a file that changed meanwhile.
        r#"
        ALTER TABLE queue ADD COLUMN delivery_wait INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE queue ADD COLUMN ready_path TEXT;
        ALTER TABLE queue ADD COLUMN ready_bytes INTEGER;
        ALTER TABLE queue ADD COLUMN ready_sha256 TEXT;
        "#,
    ),
    (
        35,
        // When a finished video first parked for the watchfolder (P11.2b): a waiting video
        // whose file cannot be read goes to review after a limit counted from it.
        r#"
        ALTER TABLE queue ADD COLUMN ready_at TEXT;
        "#,
    ),
    (
        36,
        // When MCR last started the job afresh (P11.3a): «Δοκιμή ξανά», «Νέα λήψη», an
        // approval or the next candidate. Automatic retries stop once the job is older than
        // `retry.max_age_mins`, counted from this, or from `created_at` while it is NULL.
        r#"
        ALTER TABLE queue ADD COLUMN retry_from TEXT;
        "#,
    ),
    (
        37,
        // The autonomy report (P11.0): whether a person acted on the job and the first thing
        // they did, the first error code it ever had, and one row per ending of a job. The
        // outcome rows have no foreign key: a discarded job's row must outlive the job. `site`
        // is the registrable domain only, never an address; `day` is the server's local day.
        r#"
        ALTER TABLE queue ADD COLUMN human_touched INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE queue ADD COLUMN touch_reason TEXT;
        ALTER TABLE queue ADD COLUMN first_error_code TEXT;
        CREATE TABLE IF NOT EXISTS job_outcomes (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id           INTEGER NOT NULL,
            ended_at         TEXT NOT NULL,
            day              TEXT NOT NULL,
            site             TEXT,
            outcome          TEXT NOT NULL,
            touched          INTEGER NOT NULL,
            touch_reason     TEXT,
            first_error_code TEXT,
            from_mail        INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_job_outcomes_day ON job_outcomes(day);
        CREATE INDEX IF NOT EXISTS idx_job_outcomes_ended_at ON job_outcomes(ended_at);
        "#,
    ),
    (
        38,
        // The second chances a job waiting in review was already given (P11.5): one cause per
        // line (`ytdlp:…`, `cookies:<domain>:<day>`, `site:<domain>:<minute>`). NULL: none yet.
        r#"
        ALTER TABLE queue ADD COLUMN second_chances TEXT;
        "#,
    ),
    (
        39,
        // When the job took its second route through the pipeline (P11.6): downloaded again with
        // other formats and remuxed before the encode, once per job. NULL: not taken.
        r#"
        ALTER TABLE queue ADD COLUMN second_route_at TEXT;
        "#,
    ),
    (
        40,
        // Until when a held video's approval clock was last accounted (P11.10): the clock
        // runs only while an MCR desk is connected; time no desk saw moves `expires_at` on.
        // Rows already waiting are accounted up to the upgrade (the old rule, the clock ran).
        r#"
        ALTER TABLE held_outputs ADD COLUMN clock_at TEXT;
        UPDATE held_outputs SET clock_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE decision IS NULL;
        "#,
    ),
    (
        41,
        // Small facts about the database itself (P14.8b): first the version of the
        // URL normalization its stored dedup keys were made with
        // (`url_normalize_version`). No row: made before P14.8, version 1.
        r#"
        CREATE TABLE IF NOT EXISTS app_meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        "#,
    ),
    (
        42,
        // A mail the watcher gave up on (FAILED) is read again automatically once, after the
        // first good poll that follows a restart or a tool update (P11.11b). One row per mail
        // that was given that chance, so it is never given twice; `cause` says what set it off,
        // `person` for a mail a person asked to read again, which the system then leaves alone.
        r#"
        CREATE TABLE IF NOT EXISTS mail_auto_retries (
            internet_message_id TEXT PRIMARY KEY,
            requested_at        TEXT NOT NULL,
            cause               TEXT NOT NULL
        );
        "#,
    ),
    (
        43,
        // MCR's «Αφαίρεση» (P18.12): the job was cancelled (if it still ran or waited) and hidden by a
        // person; `cleared_at` is set with it. NULL: not removed. «Επαναφορά» sets both back to NULL.
        r#"
        ALTER TABLE queue ADD COLUMN removed_at TEXT;
        "#,
    ),
    (
        44,
        // Mail ignore rules (P18.13). `builtin`: the code of a built-in rule (one row each, never
        // deleted, only switched off); NULL for a rule a person made. A rule never changes a job
        // that exists. Which rule ignored a mail, and its name then (the rule may be renamed or
        // deleted later); no foreign key, so deleting a rule never touches a mail record.
        r#"
        CREATE TABLE IF NOT EXISTS mail_ignore_rules (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            builtin          TEXT UNIQUE,
            name             TEXT NOT NULL,
            sender           TEXT,
            sender_is_domain INTEGER NOT NULL DEFAULT 0,
            subject_phrase   TEXT,
            body_phrase      TEXT,
            enabled          INTEGER NOT NULL DEFAULT 1,
            created_at       TEXT NOT NULL,
            created_by       TEXT NOT NULL,
            updated_at       TEXT,
            match_count      INTEGER NOT NULL DEFAULT 0,
            last_matched_at  TEXT
        );
        INSERT OR IGNORE INTO mail_ignore_rules (builtin, name, enabled, created_at, created_by) VALUES
          ('transfer_receipts', 'Ειδοποιήσεις υπηρεσιών μεταφοράς για αρχεία που στείλαμε', 1, strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'system'),
          ('ad_delivery',       'Ειδοποιήσεις παράδοσης διαφημίσεων (DIGI8)',               1, strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'system'),
          ('social_bulk',       'Κοινωνικά δίκτυα και μαζικά email',                         1, strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'system'),
          ('alert_services',    'Ειδοποιήσεις εξαφάνισης παιδιών (hamogelo.gr)',             1, strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'system');
        ALTER TABLE processed_mail ADD COLUMN ignored_rule_id   INTEGER;
        ALTER TABLE processed_mail ADD COLUMN ignored_rule_name TEXT;
        "#,
    ),
    (
        45,
        // MCR's «Απόρριψη» of a whole mail (P18.14): `archived_at` set means the mail is listed only
        // under «Αρχειοθετημένα». `mail_archive_jobs` holds the jobs that archive removed, with
        // their status before and the `removed_at` it gave them, so «Επαναφορά» restores exactly
        // those and never a job removed one by one. Rows exist only while the mail is archived.
        r#"
        ALTER TABLE processed_mail ADD COLUMN archived_at TEXT;
        CREATE TABLE IF NOT EXISTS mail_archive_jobs (
            internet_message_id TEXT NOT NULL REFERENCES processed_mail(internet_message_id) ON DELETE CASCADE,
            job_id              INTEGER NOT NULL REFERENCES queue(id) ON DELETE CASCADE,
            was                 TEXT NOT NULL,
            removed_at          TEXT NOT NULL,
            PRIMARY KEY (internet_message_id, job_id)
        );
        CREATE INDEX IF NOT EXISTS idx_mail_archive_jobs_job ON mail_archive_jobs(job_id);
        "#,
    ),
    (
        46,
        // P18.18 (owner 2026-12-11): a job queued while another journalist's job for the same
        // link exists inside the dedup window is the same video, delivered again under its own
        // name: the earliest such job's id, set when it is queued. Only a mark; NULL otherwise.
        r#"
        ALTER TABLE queue ADD COLUMN same_video_as INTEGER;
        "#,
    ),
    (
        47,
        // MCR's «Ολοκληρώθηκε» (P18.17): `done_at` / `done_by` set = a person closed the job and
        // the system sends no file; the job was ended as CANCELLED by the cancel of «Αφαίρεση»
        // (P18.12). NULL: not marked. `removed_kind`: why `removed_at` is set. NULL = «Αφαίρεση»
        // (P18.12 and every older row); 'archive' = «Αρχειοθέτηση» (P18.17: hidden, nothing
        // cancelled). Cleared with `removed_at`.
        r#"
        ALTER TABLE queue ADD COLUMN done_at TEXT;
        ALTER TABLE queue ADD COLUMN done_by TEXT;
        ALTER TABLE queue ADD COLUMN removed_kind TEXT;
        "#,
    ),
    (
        48,
        // MCR's «Έγινε ingest» (P18.28): `ingested_at` / `ingested_by` set = MCR took the
        // delivered file into Dalet. `ingest_from`: the delivered path before the file was moved
        // into `Ingested\` (NULL when nothing was moved). `ingest_to`: the intent, written right
        // before the rename and cleared with the final write (a crash between the two is
        // completed by the next press). All NULL: not marked.
        r#"
        ALTER TABLE queue ADD COLUMN ingested_at TEXT;
        ALTER TABLE queue ADD COLUMN ingested_by TEXT;
        ALTER TABLE queue ADD COLUMN ingest_from TEXT;
        ALTER TABLE queue ADD COLUMN ingest_to TEXT;
        "#,
    ),
    (
        49,
        // P18.30: the assist journal. One row per mail where the rules were not enough (the
        // LLM assist was asked, or would have been with the model off) or whose keyword MCR
        // later renamed. Stable codes, roster surnames, house-form keywords and one bounded
        // «ΓΙΑ X» word only: never a prompt, a model answer as written, a subject, a body or
        // an address. `mail_key` is the mail's key so a re-read updates the same row; it has
        // no foreign key because the row is written before the handled-mail record.
        r#"
        CREATE TABLE IF NOT EXISTS assist_journal (
            id                 INTEGER PRIMARY KEY AUTOINCREMENT,
            mail_key           TEXT NOT NULL UNIQUE,
            recorded_at        TEXT NOT NULL,
            triggers           TEXT NOT NULL,
            rules_how          TEXT,
            rules_journalist   TEXT,
            call_outcome       TEXT NOT NULL,
            journalist_outcome TEXT,
            llm_journalist     TEXT,
            keywords_set       INTEGER NOT NULL DEFAULT 0,
            rejected           INTEGER NOT NULL DEFAULT 0,
            latency_ms         INTEGER,
            for_word           TEXT,
            mcr_renames        INTEGER NOT NULL DEFAULT 0,
            mcr_keyword_from   TEXT,
            mcr_keyword_to     TEXT,
            mcr_at             TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_assist_journal_at ON assist_journal(recorded_at);
        "#,
    ),
    (
        50,
        // P21.1: the folder of a mail's videos inside the journalist's day folder. `mail_folders`
        // keeps each number given: one row per journalist, mail day ('YYYY-MM-DD', the mail's
        // local received date) and mail key, written at enqueue and never removed with a job
        // (a discarded job must not free its number); the nightly retention prunes old days.
        // `queue.mail_folder` / `queue.mail_day` are the job's copy of its row's `folder` and
        // day. Both NULL: a job with no mail, or one queued before P21.1; it goes straight into
        // the day folder.
        r#"
        CREATE TABLE IF NOT EXISTS mail_folders (
            journalist TEXT NOT NULL,
            mail_day   TEXT NOT NULL,
            mail_key   TEXT NOT NULL,
            folder     TEXT NOT NULL,
            number     INTEGER NOT NULL,
            PRIMARY KEY (journalist, mail_day, mail_key)
        );
        CREATE INDEX IF NOT EXISTS idx_mail_folders_key ON mail_folders(journalist, mail_key);
        ALTER TABLE queue ADD COLUMN mail_folder TEXT;
        ALTER TABLE queue ADD COLUMN mail_day TEXT;
        "#,
    ),
    (
        51,
        // P21.4b: where a mail job's keyword came from (snake_case of
        // omni_email::parser::KeywordSource: caption, title, llm, link_title, file_name,
        // subject, preamble, url, fallback), or `page_title` after the worker named it from
        // its page's title, `page_title_none` after it tried and found no new name; NULL =
        // typed by a person or made before 1.2.x.
        r#"
        ALTER TABLE queue ADD COLUMN keyword_source TEXT;
        "#,
    ),
    (
        52,
        // Players learned from MCR (P21.6e). `held_outputs.frame_host`: the host of the unnamed
        // in-article player a held video came from (NULL: any other hold). `player_hosts`: one row
        // per such host MCR decided on; trusted while the last decision is an approval.
        r#"
        ALTER TABLE held_outputs ADD COLUMN frame_host TEXT;
        CREATE TABLE IF NOT EXISTS player_hosts (
            host          TEXT PRIMARY KEY,
            approvals     INTEGER NOT NULL DEFAULT 0,
            rejections    INTEGER NOT NULL DEFAULT 0,
            last_decision TEXT NOT NULL,
            first_at      TEXT NOT NULL,
            last_at       TEXT NOT NULL,
            last_job_id   INTEGER
        );
        "#,
    ),
    (
        53,
        // P22.1: MCR's dismissals. `mail_dismissals`: one row per «Απόρριψη» of a mail, written in
        // the transaction that archives it (never for «Καθαρισμός λίστας» or the nightly archive);
        // `undone_at` set = the mail was restored since. `sender` is lowercase, `advice` the code
        // the desk had for the mail then (NULL: none). `mail_suggestion_declines`: ignore-rule
        // suggestions MCR said no to ('' = the rule for the sender alone). The index on
        // `processed_mail` serves "did this sender's mail ever make a job".
        r#"
        CREATE TABLE IF NOT EXISTS mail_dismissals (
            id                  INTEGER PRIMARY KEY,
            internet_message_id TEXT NOT NULL,
            sender              TEXT,
            subject             TEXT,
            phrase              TEXT,
            how                 TEXT NOT NULL CHECK(how IN ('manual','advised','advised_all')),
            advice              TEXT,
            actor               TEXT NOT NULL,
            dismissed_at        TEXT NOT NULL,
            undone_at           TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_mail_dismissals_sender ON mail_dismissals(sender, dismissed_at);
        CREATE INDEX IF NOT EXISTS idx_mail_dismissals_mail   ON mail_dismissals(internet_message_id);
        CREATE TABLE IF NOT EXISTS mail_suggestion_declines (
            id          INTEGER PRIMARY KEY,
            sender      TEXT NOT NULL,
            phrase      TEXT NOT NULL DEFAULT '',
            declined_at TEXT,
            declined_by TEXT,
            UNIQUE(sender, phrase)
        );
        CREATE INDEX IF NOT EXISTS idx_processed_mail_sender ON processed_mail(lower(trim(from_address)));
        "#,
    ),
    (
        54,
        // P22.4: where the archive keeps the file this job's last delivery was made from, so a
        // second journalist's job for the same video copies it instead of downloading it again.
        // Emptied when the job is leased for a new run. NULL: not archived, or made before.
        r#"
        ALTER TABLE queue ADD COLUMN archived_source TEXT;
        "#,
    ),
    (
        55,
        // P23.1: `assist_usage`, one row per local day: the mail assist's calls (failed ones too) and
        // the tokens the provider counted, for the daily limit and the admin's estimate. P23.2:
        // `queue.source_title`, what the job's own link says it is (its page's title or the start of
        // its caption). NULL: nothing found, or queued before.
        r#"
        CREATE TABLE IF NOT EXISTS assist_usage (
            day                TEXT PRIMARY KEY,
            calls              INTEGER NOT NULL DEFAULT 0,
            tokens_in          INTEGER NOT NULL DEFAULT 0,
            tokens_cached      INTEGER NOT NULL DEFAULT 0,
            tokens_cache_write INTEGER NOT NULL DEFAULT 0,
            tokens_out         INTEGER NOT NULL DEFAULT 0
        );
        ALTER TABLE queue ADD COLUMN source_title TEXT;
        "#,
    ),
    (
        56,
        // P23.3: a long video waits for the desk. `clip_state`: NULL, 'wait' (nobody has chosen
        // yet), 'cut' (the piece `clip_in_ms`..`clip_out_ms`) or 'whole'. `clip_source`: the plain
        // name of the downloaded file kept in temp/clip/{id} meanwhile; NULL: not kept there.
        // `source_secs`: the length of the video the desk was asked about.
        r#"
        ALTER TABLE queue ADD COLUMN clip_state TEXT;
        ALTER TABLE queue ADD COLUMN clip_in_ms INTEGER;
        ALTER TABLE queue ADD COLUMN clip_out_ms INTEGER;
        ALTER TABLE queue ADD COLUMN clip_source TEXT;
        ALTER TABLE queue ADD COLUMN source_secs REAL;
        "#,
    ),
    (
        57,
        // P25.3: the video a job makes when its link is a post that holds several
        // (`urlnorm::normalize` of its address), so that the duplicate rules see it; NULL: the
        // link itself is the video. It goes with the link: a new link clears it.
        r#"
        ALTER TABLE queue ADD COLUMN own_video TEXT;
        CREATE INDEX idx_queue_own_video ON queue(own_video);
        "#,
    ),
    (
        58,
        // P27.1: «Ingest στο Dalet», the copy of a delivered file into a set folder before its move
        // into `Ingested\`. `ingest_copy_state`: NULL (no copy asked), 'running', 'failed', 'done' or
        // 'undone' (the ingest was taken back; the copy stays). `ingest_copy_to`: the final path there,
        // written right before the rename (the marker) and kept after, with `ingest_copy_bytes`.
        // A negative size: the path is of an earlier copy, while or after a confirmed second one is
        // tried and has no marker of its own yet (`IngestRow::copy_earlier`).
        // `ingest_copy_code`: why it is 'failed', or why the move after a 'done' copy did not happen.
        r#"
        ALTER TABLE queue ADD COLUMN ingest_copy_state TEXT;
        ALTER TABLE queue ADD COLUMN ingest_copy_to TEXT;
        ALTER TABLE queue ADD COLUMN ingest_copy_bytes INTEGER;
        ALTER TABLE queue ADD COLUMN ingest_copy_at TEXT;
        ALTER TABLE queue ADD COLUMN ingest_copy_code TEXT;
        "#,
    ),
    (
        59,
        // P28.2: `auto_player_host`: the unnamed player whose video this job's run delivers without
        // approval, written before the delivery and cleared by every new download run.
        // `auto_player_wrong`: 1 once MCR called such a video of the job wrong.
        // `held_outputs.why`: why the video waits (`auto_decision::Why`); NULL: not recorded.
        r#"
        ALTER TABLE queue ADD COLUMN auto_player_host TEXT;
        ALTER TABLE queue ADD COLUMN auto_player_wrong INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE held_outputs ADD COLUMN why TEXT;
        "#,
    ),
];

/// Pragmas that are per connection, so every pooled connection runs them from
/// the pool's init hook (`Repository::new`).
///
/// `synchronous=FULL`, not NORMAL: under WAL+NORMAL a power cut can drop the
/// last commits, and the ones recording a delivery after the watchfolder
/// rename (`set_delivered_file`, `set_stage(Archive)`, `record_held_delivery`,
/// the `auto_delivering` marker) are what stop recovery from delivering the
/// same video again as `_1`. Cut write volume (progress rows) instead.
pub const PER_CONNECTION_PRAGMAS: &str = "
    PRAGMA busy_timeout = 30000;
    PRAGMA foreign_keys = ON;
    PRAGMA synchronous = FULL;
    -- a WAL grown by a VACUUM or a big purge shrinks back to 64 MiB at its next reset
    PRAGMA journal_size_limit = 67108864;
";

/// Stored in the database file, so it is set once when the schema is opened,
/// not per connection.
pub const DATABASE_PRAGMAS: &str = "
    PRAGMA journal_mode = WAL;
";

/// Highest version defined in this build.
pub fn target_version() -> u32 {
    MIGRATIONS.last().map(|(v, _)| *v).unwrap_or(0)
}

/// Version currently recorded in the database (0 for a fresh file).
pub fn current_version(conn: &Connection) -> Result<u32> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
            version    INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL
         );",
    )?;
    let v: Option<u32> = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap_or(None);
    Ok(v.unwrap_or(0))
}

/// Apply every migration newer than the recorded version.
///
/// `db_path` is used for the pre-migration backup; pass `None` for in-memory
/// databases in tests.
pub fn apply(conn: &mut Connection, db_path: Option<&std::path::Path>) -> Result<u32> {
    let from = current_version(conn)?;
    let to = target_version();
    if from >= to {
        return Ok(from);
    }

    if let Some(path) = db_path {
        backup_before_migration(conn, path, from);
    }

    for (version, sql) in MIGRATIONS.iter().filter(|(v, _)| *v > from) {
        info!("Applying schema migration {} -> {}", version - 1, version);
        let tx = conn.transaction().with_context(|| {
            format!("Failed opening a transaction for schema migration {version}")
        })?;
        tx.execute_batch(sql)
            .with_context(|| format!("Schema migration {version} failed; database unchanged"))?;
        tx.execute(
            "INSERT INTO schema_version (version, applied_at)
             VALUES (?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            rusqlite::params![version],
        )?;
        tx.commit()
            .with_context(|| format!("Failed committing schema migration {version}"))?;
    }

    info!("Database schema is at version {to}");
    Ok(to)
}

/// Back the database up when this program's SQLite is another version than the
/// one that last opened it (P24.2), and record ours in `app_meta`
/// (`sqlite_version`). Called after [`apply`]; `before` is the schema version
/// from before it: 0 is a new database, and below the target `apply` has just
/// made its own backup, so in both cases only the version is recorded.
///
/// Best effort, like the pre-migration backup: nothing here fails the start.
/// The version is recorded after a failed backup too: a full disk must not
/// cost one attempt at every start and every CLI call.
///
/// What can interleave: another process opening the database (the service and
/// a CLI call). Both may back up, each under its own `.tmp` name or, in the
/// same second, one of them with a warning. A stop between the backup and the
/// record means one more backup at the next start.
pub fn back_up_for_new_sqlite(conn: &Connection, db_path: Option<&std::path::Path>, before: u32) {
    use rusqlite::OptionalExtension;
    let ours = rusqlite::version();
    let stored: Option<String> = conn
        .query_row("SELECT value FROM app_meta WHERE key = 'sqlite_version'", [], |r| r.get(0))
        .optional()
        .unwrap_or_else(|e| {
            warn!("Could not read which SQLite version last opened the database: {e}");
            None
        });
    if stored.as_deref() == Some(ours) {
        return;
    }
    info!("SQLite version of the database: {} -> {ours}", stored.as_deref().unwrap_or("unknown"));

    if let Some(path) = db_path.filter(|_| before > 0 && before >= target_version()) {
        backup_before_migration(conn, path, before);
    }

    if let Err(e) = conn.execute(
        "INSERT INTO app_meta (key, value) VALUES ('sqlite_version', ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![ours],
    ) {
        warn!("Could not record the SQLite version in the database: {e}");
    }
}

/// Copy the database next to itself before migrating.
///
/// Best effort: a failed backup logs a warning but does not stop the daemon —
/// refusing to start would take the newsroom off automated ingest over a
/// housekeeping problem. A failed *migration* does stop it.
///
/// Taken through `conn` with SQLite's online backup API (P17.11), so the
/// commits still only in `omni.db-wal` after an unclean stop are in it.
fn backup_before_migration(conn: &Connection, db_path: &std::path::Path, from_version: u32) {
    backup_before_migration_with(conn, db_path, from_version, MAX_BACKUP_BYTES, &mut |c, dest| {
        crate::repository::copy_database(c, dest, &mut || {})
    });
}

/// Headroom over the database's size the pre-migration backup needs free.
const BACKUP_SPACE_HEADROOM: u64 = 64 * 1024 * 1024;

/// The suffixes a cut pre-migration backup leaves: the `.tmp` copy and the
/// files SQLite keeps beside it while writing.
const CUT_BACKUP_SUFFIXES: &[&str] = &[".tmp", ".tmp-journal", ".tmp-wal", ".tmp-shm"];

/// [`backup_before_migration`] with the size cap and the copy given, so the
/// failure, cap and clean-up paths are testable. Every failure is one warning
/// and a return; nothing here fails `apply`.
///
/// What can interleave: another process holding the database (the service
/// while a newer CLI opens it, or an old daemon not yet stopped) — the read
/// does not block its writer, `copy_pages` waits up to a minute for a lock
/// and then fails (warning, the migration goes on); its later commits are not
/// in the snapshot. A crash or power cut during the copy leaves only
/// `….tmp`, which never counts as a backup and is removed at the next start
/// (the migration had not begun, so it is still pending then).
fn backup_before_migration_with(
    conn: &Connection,
    db_path: &std::path::Path,
    from_version: u32,
    max_bytes: u64,
    copy: &mut dyn FnMut(&Connection, &std::path::Path) -> Result<()>,
) {
    if !db_path.exists() {
        return;
    }
    // The logical size, from the connection: under WAL the main file alone
    // misses the pages that are only in `-wal`, and those are copied too.
    let size = conn
        .query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))
        .and_then(|pages| conn.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0)).map(|size| (pages, size)));
    let size = match size {
        Ok((pages, page_size)) => (pages.max(0) as u64).saturating_mul(page_size.max(0) as u64),
        Err(e) => {
            warn!("Could not measure {:?} for pre-migration backup: {e}", db_path);
            return;
        }
    };
    if size > max_bytes {
        warn!(
            "Skipping pre-migration backup: {:?} is {} MB, above the {} MB limit",
            db_path,
            size / 1_048_576,
            max_bytes / 1_048_576
        );
        return;
    }

    let dir = match db_path.parent() {
        Some(p) => p.join("backups"),
        None => return,
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        warn!("Could not create backup directory {:?}: {e}", dir);
        return;
    }

    let name = db_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "omni.db".into());

    // A cut earlier attempt: only our own `.tmp` leftovers. The folder is
    // shared with the nightly backup and the config/taxonomy copies, which
    // remove only their own names.
    let ours = format!("{name}.v");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            if is_file && file_name.starts_with(&ours) && CUT_BACKUP_SUFFIXES.iter().any(|s| file_name.ends_with(s)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    if let Some((free, _)) = crate::selftest::disk_space(&dir) {
        let need = size.saturating_add(BACKUP_SPACE_HEADROOM);
        if free < need {
            warn!(
                "Not enough space for the pre-migration backup in {:?}: {} MB free, {} MB needed",
                dir,
                free / 1_048_576,
                need / 1_048_576
            );
            return;
        }
    }

    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let dest = dir.join(format!("{name}.v{from_version}.{stamp}"));
    // The process id: two processes in the same second never share a copy (P24.2).
    let tmp = dir.join(format!("{name}.v{from_version}.{stamp}.{}.tmp", std::process::id()));

    if let Err(e) = copy(conn, &tmp) {
        warn!("Pre-migration backup to {:?} failed: {e:#}", dest);
        remove_cut_backup(&tmp);
        // A copy that failed with its read still open would make the
        // migration's own transaction fail: end it here.
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        warn!("Pre-migration backup to {:?} could not be completed: {e}", dest);
        remove_cut_backup(&tmp);
        return;
    }
    info!("Pre-migration backup written to {:?}", dest);
}

/// Remove a failed pre-migration copy and the files SQLite keeps beside it.
fn remove_cut_backup(tmp: &std::path::Path) {
    let _ = std::fs::remove_file(tmp);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut side = tmp.as_os_str().to_owned();
        side.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(side));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_database_migrates_to_the_target_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(current_version(&conn).unwrap(), 0);
        let v = apply(&mut conn, None).unwrap();
        assert_eq!(v, target_version());
        // The baseline tables must exist.
        for table in ["users", "sessions", "queue", "journalists", "audit_logs", "processed_mail", "mail_checkpoints", "groups", "journalist_groups", "mail_reprocess"] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
                    rusqlite::params![table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "table {table} missing after migration");
        }
    }

    #[test]
    fn migrations_are_idempotent_and_preserve_data() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn, None).unwrap();
        conn.execute(
            "INSERT INTO queue (url, slug, status) VALUES ('https://x/1', '1_MCR_TEST', 'PENDING')",
            [],
        )
        .unwrap();

        // Running again must be a no-op, not a re-creation.
        let v = apply(&mut conn, None).unwrap();
        assert_eq!(v, target_version());
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1, "existing job rows were lost by a re-run");

        // Exactly one row per applied version.
        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(applied as usize, MIGRATIONS.len());
    }

    #[test]
    fn migration_15_creates_job_evidence() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn, None).unwrap();
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('job_evidence')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for c in ["job_id", "path", "bytes", "created_at"] {
            assert!(columns.iter().any(|x| x == c), "job_evidence.{c} missing: {columns:?}");
        }
        assert!(target_version() >= 15);
    }

    #[test]
    fn migration_16_creates_site_stats() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn, None).unwrap();
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('site_stats')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for c in [
            "domain", "recent", "consecutive_fail", "last_ok_at", "last_fail_at", "last_code",
            "state", "state_since", "llm_breaker_until", "updated_at",
        ] {
            assert!(columns.iter().any(|x| x == c), "site_stats.{c} missing: {columns:?}");
        }
        assert!(target_version() >= 16);
    }

    #[test]
    fn migration_17_creates_site_canaries() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn, None).unwrap();
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('site_canaries')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for c in [
            "id", "domain", "url", "job_id", "added_at", "last_checked_at", "last_ok",
            "last_detail", "fail_count",
        ] {
            assert!(columns.iter().any(|x| x == c), "site_canaries.{c} missing: {columns:?}");
        }
        conn.execute(
            "INSERT INTO site_canaries (domain, url, added_at) VALUES ('a.example', 'https://a.example/1', 'x')",
            [],
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO site_canaries (domain, url, added_at) VALUES ('a.example', 'https://a.example/1', 'x')",
                [],
            )
            .is_err(),
            "url must be unique"
        );
        assert!(target_version() >= 17);
    }

    #[test]
    fn migration_18_creates_held_outputs() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply(&mut conn, None).unwrap();
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('held_outputs')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for c in [
            "job_id", "path", "bytes", "sha256", "duration", "created_at", "expires_at",
            "decision", "decided_by", "decided_at", "reason", "delivered_path",
        ] {
            assert!(columns.iter().any(|x| x == c), "held_outputs.{c} missing: {columns:?}");
        }
        assert!(target_version() >= 18);
    }

    fn columns_of(conn: &Connection, table: &str) -> Vec<String> {
        conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// A database at version 18 keeps its rows when 19 is applied, the recipe
    /// tables appear, and deleting a recipe takes its site rows with it.
    #[test]
    fn migration_19_adds_recipe_tables_and_keeps_existing_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 18) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert_eq!(current_version(&conn).unwrap(), 18);
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'PENDING');
             INSERT INTO site_stats (domain, state, state_since, updated_at) VALUES ('a.example', 'healthy', 'x', 'x');
             INSERT INTO held_outputs (job_id, path, bytes, sha256, created_at, expires_at)
                VALUES (5, 'p', 1, 'abc', 'x', 'y');",
        )
        .unwrap();
        for t in ["recipes", "recipe_sites", "recipe_tombstones"] {
            assert!(columns_of(&conn, t).is_empty(), "{t} exists before 19");
        }

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 19);

        let count = |t: &str| -> i64 { conn.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap() };
        assert_eq!((count("queue"), count("site_stats"), count("held_outputs")), (1, 1, 1));
        for (t, cols) in [
            (
                "recipes",
                &["id", "hash", "steps_hash", "scope_kind", "scope_key", "family", "recipe_json", "dsl_version",
                  "origin", "state", "created_at", "retired_at", "retired_reason", "revived_at"][..],
            ),
            (
                "recipe_sites",
                &["recipe_id", "domain", "alpha", "beta", "scored_at", "created_at", "approvals", "rejections",
                  "uses", "consecutive_fail", "pass_streak", "state", "suspended_reason", "suspended_at",
                  "last_used_at", "last_ok_at"][..],
            ),
            ("recipe_tombstones", &["hash", "reason", "at", "steps_hash", "scope_kind", "scope_key"][..]),
            ("recipe_bars", &["steps_hash", "domain", "at"][..]),
        ] {
            let have = columns_of(&conn, t);
            for c in cols {
                assert!(have.iter().any(|x| x == c), "{t}.{c} missing: {have:?}");
            }
        }

        conn.execute_batch(
            "INSERT INTO recipes (id, hash, steps_hash, scope_kind, scope_key, recipe_json, dsl_version, origin, state, created_at)
                VALUES (1, 'h1', 's1', 'site', 'a.example', '{}', 1, 'llm', 'candidate', 'x');
             INSERT INTO recipe_sites (recipe_id, domain, scored_at, created_at) VALUES (1, 'a.example', 'x', 'x');",
        )
        .unwrap();
        assert!(
            conn.execute(
                "INSERT INTO recipes (hash, steps_hash, scope_kind, scope_key, recipe_json, dsl_version, origin, state, created_at)
                 VALUES ('h1', 's1', 'site', 'b.example', '{}', 1, 'llm', 'candidate', 'x')",
                [],
            )
            .is_err(),
            "hash must be unique"
        );
        assert!(
            conn.execute("INSERT INTO recipe_sites (recipe_id, domain, scored_at, created_at) VALUES (99, 'x', 'x', 'x')", [])
                .is_err(),
            "a site row needs its recipe"
        );
        assert_eq!(count("recipe_sites"), 1);
        conn.execute("DELETE FROM recipes WHERE id = 1", []).unwrap();
        assert_eq!(count("recipe_sites"), 0, "ON DELETE CASCADE must remove the site rows");
    }

    /// A database at version 19 keeps its rows when 20 is applied; the attempts
    /// table appears and goes with its job.
    #[test]
    fn migration_20_adds_repair_attempts_and_deletes_with_the_job() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 19) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert_eq!(current_version(&conn).unwrap(), 19);
        conn.execute_batch("INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'PENDING');")
            .unwrap();
        assert!(columns_of(&conn, "repair_attempts").is_empty(), "the table exists before 20");

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 20);
        let have = columns_of(&conn, "repair_attempts");
        for c in [
            "id", "job_id", "started_at", "finished_at", "mode", "rung", "outcome", "recipe_hash", "recipe_id", "domain",
            "llm_calls", "tokens_in", "tokens_out", "candidates_json", "next_index", "duration_ms", "held_url", "mcr_decision",
        ] {
            assert!(have.iter().any(|x| x == c), "repair_attempts.{c} missing: {have:?}");
        }
        let count = |t: &str| -> i64 { conn.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap() };
        assert_eq!(count("queue"), 1, "existing job rows must survive");
        conn.execute("INSERT INTO repair_attempts (job_id, started_at, mode) VALUES (5, 'x', 'hold')", []).unwrap();
        assert!(
            conn.execute("INSERT INTO repair_attempts (job_id, started_at, mode) VALUES (99, 'x', 'hold')", []).is_err(),
            "an attempt needs its job"
        );
        let (llm, next): (i64, i64) = conn
            .query_row("SELECT llm_calls, next_index FROM repair_attempts", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((llm, next), (0, 0));
        conn.execute("DELETE FROM queue WHERE id = 5", []).unwrap();
        assert_eq!(count("repair_attempts"), 0, "the attempts go with their job");
    }

    /// A database at version 20 with an attempt row keeps it when 21 is
    /// applied; the image columns appear empty (no comparison made).
    #[test]
    fn migration_21_adds_the_card_evidence_columns_and_keeps_the_attempt() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 20) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert_eq!(current_version(&conn).unwrap(), 20);
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'PENDING');
             INSERT INTO repair_attempts (job_id, started_at, mode, outcome, held_url) VALUES (5, 'x', 'hold', 'held', 'https://cdn.a.example/v.mp4');",
        )
        .unwrap();
        for c in ["image_distance", "image_frame_secs", "image_host", "expected_secs"] {
            assert!(!columns_of(&conn, "repair_attempts").iter().any(|x| x == c), "{c} must not exist before 21");
        }

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 21);
        let have = columns_of(&conn, "repair_attempts");
        for c in ["image_distance", "image_frame_secs", "image_host", "expected_secs"] {
            assert!(have.iter().any(|x| x == c), "repair_attempts.{c} missing: {have:?}");
        }
        let (outcome, url, dist, secs, host, exp): (String, String, Option<i64>, Option<f64>, Option<String>, Option<f64>) = conn
            .query_row(
                "SELECT outcome, held_url, image_distance, image_frame_secs, image_host, expected_secs FROM repair_attempts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!((outcome.as_str(), url.as_str()), ("held", "https://cdn.a.example/v.mp4"), "the row survives");
        assert_eq!((dist, secs, host, exp), (None, None, None, None), "NULL means no comparison");
    }

    /// A database at version 21 keeps its rows when 22 is applied; the two
    /// LLM-limit tables appear empty.
    #[test]
    fn migration_22_adds_the_llm_limit_tables_and_keeps_existing_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 21) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert_eq!(current_version(&conn).unwrap(), 21);
        conn.execute_batch("INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'PENDING');")
            .unwrap();
        assert!(columns_of(&conn, "llm_usage").is_empty(), "the table exists before 22");

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 22);
        for (table, cols) in [
            ("llm_usage", vec!["day", "calls", "tokens_in", "tokens_out"]),
            ("repair_llm_sent", vec!["hash", "domain", "at"]),
        ] {
            let have = columns_of(&conn, table);
            for c in cols {
                assert!(have.iter().any(|x| x == c), "{table}.{c} missing: {have:?}");
            }
        }
        let jobs: i64 = conn.query_row("SELECT COUNT(*) FROM queue", [], |r| r.get(0)).unwrap();
        assert_eq!(jobs, 1, "existing job rows must survive");
        conn.execute("INSERT INTO llm_usage (day) VALUES ('2026-10-12')", []).unwrap();
        let calls: i64 = conn.query_row("SELECT calls FROM llm_usage", [], |r| r.get(0)).unwrap();
        assert_eq!(calls, 0);
        assert!(conn.execute("INSERT INTO llm_usage (day) VALUES ('2026-10-12')", []).is_err(), "one row per day");
    }

    /// A database at version 22 keeps its rows when 23 is applied; the skip
    /// table appears empty, one row per (domain, pattern).
    #[test]
    fn migration_23_adds_the_repair_skips_table_and_keeps_existing_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 22) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert_eq!(current_version(&conn).unwrap(), 22);
        conn.execute_batch("INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'PENDING');")
            .unwrap();
        assert!(columns_of(&conn, "repair_skips").is_empty(), "the table exists before 23");

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 23);
        let have = columns_of(&conn, "repair_skips");
        for c in ["domain", "pattern", "until"] {
            assert!(have.iter().any(|x| x == c), "repair_skips.{c} missing: {have:?}");
        }
        let jobs: i64 = conn.query_row("SELECT COUNT(*) FROM queue", [], |r| r.get(0)).unwrap();
        assert_eq!(jobs, 1, "existing job rows must survive");
        conn.execute("INSERT INTO repair_skips (domain, pattern, until) VALUES ('a.example', 'cdn.a.example/v.mp4', 'x')", [])
            .unwrap();
        assert!(
            conn.execute("INSERT INTO repair_skips (domain, pattern, until) VALUES ('a.example', 'cdn.a.example/v.mp4', 'y')", []).is_err(),
            "one row per domain and pattern"
        );
    }

    /// A database at version 23 keeps its rows when 24 is applied; the self-heal
    /// report table appears empty, with a null-able recipe hash and origin.
    #[test]
    fn migration_24_adds_the_selfheal_reports_table_and_keeps_existing_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 23) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert_eq!(current_version(&conn).unwrap(), 23);
        conn.execute_batch("INSERT INTO repair_skips (domain, pattern, until) VALUES ('a.example', 'cdn.a.example/v.mp4', 'x');")
            .unwrap();
        assert!(columns_of(&conn, "selfheal_reports").is_empty(), "the table exists before 24");

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 24);
        let have = columns_of(&conn, "selfheal_reports");
        for c in ["id", "domain", "at", "outcome", "recipe_hash", "origin", "pages", "detail"] {
            assert!(have.iter().any(|x| x == c), "selfheal_reports.{c} missing: {have:?}");
        }
        let skips: i64 = conn.query_row("SELECT COUNT(*) FROM repair_skips", [], |r| r.get(0)).unwrap();
        assert_eq!(skips, 1, "existing rows must survive");
        conn.execute("INSERT INTO selfheal_reports (domain, at, outcome) VALUES ('a.example', 'x', 'nothing')", []).unwrap();
        let pages: i64 = conn.query_row("SELECT pages FROM selfheal_reports", [], |r| r.get(0)).unwrap();
        assert_eq!(pages, 0, "pages defaults to 0");
    }

    #[test]
    fn migration_25_adds_the_mcr_reason_column_and_keeps_the_attempt() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 24) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/x', '1_A_B', 'PENDING');
             INSERT INTO repair_attempts (job_id, started_at, mode, outcome, mcr_decision) VALUES (5, 'x', 'hold', 'held', 'rejected');",
        )
        .unwrap();
        assert!(!columns_of(&conn, "repair_attempts").iter().any(|x| x == "mcr_reason"), "not before 25");

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 25);
        assert!(columns_of(&conn, "repair_attempts").iter().any(|x| x == "mcr_reason"));
        let (decision, reason): (String, Option<String>) = conn
            .query_row("SELECT mcr_decision, mcr_reason FROM repair_attempts", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((decision.as_str(), reason), ("rejected", None), "an old row keeps its decision and has no reason");
    }

    #[test]
    fn migration_26_creates_cookie_jars_without_touching_old_data() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 25) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert!(conn.prepare("SELECT 1 FROM cookie_jars").is_err(), "not before 26");

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 26);
        let columns = columns_of(&conn, "cookie_jars");
        for c in ["domain", "sealed", "cookie_count", "expires_min", "updated_at", "updated_by", "last_test_at", "last_test_ok", "last_test_detail", "last_sample_url"] {
            assert!(columns.iter().any(|x| x == c), "cookie_jars.{c} missing: {columns:?}");
        }
    }

    #[test]
    fn migration_30_backfills_the_permanent_rejections() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 29) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert!(conn.prepare("SELECT 1 FROM recipe_site_rejections").is_err(), "not before 30");
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'PENDING');
             INSERT INTO recipes (id, hash, steps_hash, scope_kind, scope_key, recipe_json, dsl_version, origin, state, created_at)
               VALUES (1, 'h1', 's1', 'domain', 'a.example', '{}', 1, 'llm', 'active', 'x'),
                      (2, 'h2', 's2', 'domain', 'b.example', '{}', 1, 'llm', 'active', 'x'),
                      (3, 'h3', 's3', 'domain', 'c.example', '{}', 1, 'llm', 'active', 'x');
             INSERT INTO recipe_sites (recipe_id, domain, scored_at, created_at, rejections) VALUES
               (2, 'b.example', 'x', 'x', 2), (3, 'c.example', 'x', 'x', 0);
             INSERT INTO repair_attempts (job_id, started_at, mode, recipe_id, recipe_hash, domain, mcr_decision) VALUES
               (5, '2026-01-01T00:00:00Z', 'hold', 1, 'h1', 'a.example', 'rejected'),
               (5, '2026-01-02T00:00:00Z', 'hold', 1, 'h1', 'a.example', 'rejected'),
               (5, '2026-01-03T00:00:00Z', 'hold', 1, 'h1', 'a.example', 'approved'),
               (5, '2026-01-04T00:00:00Z', 'hold', 3, 'h3', 'c.example', 'approved');",
        )
        .unwrap();

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(target_version() >= 30);
        assert!(MIGRATIONS.iter().any(|(v, _)| *v == 30));
        let mut rows: Vec<(String, String, i64)> = conn
            .prepare("SELECT steps_hash, domain, count FROM recipe_site_rejections ORDER BY steps_hash")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        rows.sort();
        assert_eq!(
            rows,
            vec![("s1".to_string(), "a.example".to_string(), 2), ("s2".to_string(), "b.example".to_string(), 2)],
            "attempts rejected and site rows with rejections are carried over; approvals and clean sites are not"
        );
    }

    #[test]
    fn migration_32_ends_the_plaintext_token_sessions() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 31) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO users (id, email, password_hash, role, full_name) VALUES (1, 'a@example.invalid', 'h', 'admin', 'A Tester');
             INSERT INTO sessions (token, user_id, expires_at) VALUES ('plain-bearer-token', 1, '9999-01-01T00:00:00Z');",
        )
        .unwrap();
        assert_eq!(current_version(&conn).unwrap(), 31);

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(MIGRATIONS.iter().any(|(v, _)| *v == 32));
        let left: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "a plaintext-token session survived migration 32");
    }

    #[test]
    fn migration_33_adds_the_delivering_marker_and_keeps_existing_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 32) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO queue (url, slug, status) VALUES ('https://example.invalid/v', 'S', 'PENDING')",
            [],
        )
        .unwrap();
        assert_eq!(current_version(&conn).unwrap(), 32);
        assert!(!columns_of(&conn, "queue").contains(&"delivering_to".to_string()));

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let cols = columns_of(&conn, "queue");
        assert!(cols.contains(&"delivering_to".to_string()) && cols.contains(&"delivering_bytes".to_string()));
        let (to, bytes): (Option<String>, Option<i64>) = conn
            .query_row("SELECT delivering_to, delivering_bytes FROM queue", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((to, bytes), (None, None), "an existing job must start with no marker");
    }

    #[test]
    fn migration_34_adds_the_delivery_wait_and_existing_rows_do_not_wait() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 33) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO queue (url, slug, status) VALUES ('https://example.invalid/v', 'S', 'PENDING')",
            [],
        )
        .unwrap();
        assert_eq!(current_version(&conn).unwrap(), 33);
        assert!(!columns_of(&conn, "queue").contains(&"delivery_wait".to_string()));

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let cols = columns_of(&conn, "queue");
        for c in ["delivery_wait", "ready_path", "ready_bytes", "ready_sha256"] {
            assert!(cols.contains(&c.to_string()), "{c} is missing");
        }
        let row: (i64, Option<String>, Option<i64>, Option<String>) = conn
            .query_row("SELECT delivery_wait, ready_path, ready_bytes, ready_sha256 FROM queue", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!(row, (0, None, None, None), "an existing job must not wait for the watchfolder");
    }

    #[test]
    fn migration_35_adds_the_park_time_and_existing_rows_have_none() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 34) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO queue (url, slug, status, delivery_wait, ready_path) VALUES ('https://example.invalid/v', 'S', 'PENDING', 1, 'x.mxf')",
            [],
        )
        .unwrap();
        assert_eq!(current_version(&conn).unwrap(), 34);
        assert!(!columns_of(&conn, "queue").contains(&"ready_at".to_string()));

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(columns_of(&conn, "queue").contains(&"ready_at".to_string()));
        let at: Option<String> = conn.query_row("SELECT ready_at FROM queue", [], |r| r.get(0)).unwrap();
        assert_eq!(at, None, "a row parked before the migration has no known park time");
    }

    #[test]
    fn migration_36_adds_the_retry_start_and_existing_rows_have_none() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 35) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO queue (url, slug, status, attempts) VALUES ('https://example.invalid/v', 'S', 'REQUIRES_REVIEW', 3)",
            [],
        )
        .unwrap();
        assert_eq!(current_version(&conn).unwrap(), 35);
        assert!(!columns_of(&conn, "queue").contains(&"retry_from".to_string()));

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(columns_of(&conn, "queue").contains(&"retry_from".to_string()));
        let from: Option<String> = conn.query_row("SELECT retry_from FROM queue", [], |r| r.get(0)).unwrap();
        assert_eq!(from, None, "an existing job counts its age from created_at");
    }

    #[test]
    fn migration_37_adds_the_touch_columns_and_outcomes_and_existing_rows_are_untouched() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 36) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO queue (url, slug, status, error_code) VALUES ('https://example.invalid/v', 'S', 'REQUIRES_REVIEW', 'NETWORK')",
            [],
        )
        .unwrap();
        assert_eq!(current_version(&conn).unwrap(), 36);
        assert!(!columns_of(&conn, "queue").contains(&"human_touched".to_string()));

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let row: (i64, Option<String>, Option<String>) = conn
            .query_row("SELECT human_touched, touch_reason, first_error_code FROM queue", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(row, (0, None, None), "an existing job is untouched and has no first error yet");
        let cols = columns_of(&conn, "job_outcomes");
        for c in ["job_id", "ended_at", "day", "site", "outcome", "touched", "touch_reason", "first_error_code", "from_mail"] {
            assert!(cols.contains(&c.to_string()), "job_outcomes.{c} missing: {cols:?}");
        }
        let fks: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_list('job_outcomes')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fks, 0, "an outcome row must outlive a discarded job");
    }

    #[test]
    fn migration_38_adds_the_second_chances_and_existing_rows_have_none() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 37) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute(
            "INSERT INTO queue (url, slug, status, error_code) VALUES ('https://example.invalid/v', 'S', 'REQUIRES_REVIEW', 'LOGIN_REQUIRED')",
            [],
        )
        .unwrap();
        assert_eq!(current_version(&conn).unwrap(), 37);
        assert!(!columns_of(&conn, "queue").contains(&"second_chances".to_string()));

        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        assert!(columns_of(&conn, "queue").contains(&"second_chances".to_string()));
        let used: Option<String> = conn.query_row("SELECT second_chances FROM queue", [], |r| r.get(0)).unwrap();
        assert_eq!(used, None, "an existing job has had no second chance");
    }

    #[test]
    fn versions_are_unique_and_ascending() {
        // Guards against a merge that duplicates or reorders an entry, which
        // would silently skip a migration on an already-deployed database.
        let mut last = 0;
        for (v, _) in MIGRATIONS {
            assert!(*v > last, "migration versions must ascend: {v} after {last}");
            assert_eq!(*v, last + 1, "migration versions are consecutive: {v} after {last}");
            last = *v;
        }
    }

    #[test]
    fn backup_is_written_before_migrating_an_existing_database() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("omni.db");

        // Opening creates the file, so `apply` has an existing database to back
        // up before it runs anything.
        let mut conn = Connection::open(&db).unwrap();
        apply(&mut conn, Some(&db)).unwrap();

        let backups: Vec<_> = std::fs::read_dir(tmp.path().join("backups"))
            .expect("backups directory should exist")
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(backups.len(), 1, "expected exactly one backup file");
        assert!(backups[0]
            .file_name()
            .to_string_lossy()
            .starts_with("omni.db.v0."));

        // A second start-up has nothing to migrate, so it must not spam the
        // backup directory on every service restart.
        let mut conn = Connection::open(&db).unwrap();
        apply(&mut conn, Some(&db)).unwrap();
        let after = std::fs::read_dir(tmp.path().join("backups")).unwrap().count();
        assert_eq!(after, 1, "a no-op start-up wrote another backup");
    }

    /// A database one migration behind, whose newest commits (100 rows in
    /// `wal_probe`) are only in `omni.db-wal`, with a second connection open
    /// as another process would have it (P17.11).
    struct WalDb {
        dir: std::path::PathBuf,
        db: std::path::PathBuf,
        a: Connection,
        _b: Connection,
        _tmp: tempfile::TempDir,
    }

    fn wal_db() -> WalDb {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let db = dir.join("omni.db");
        let a = Connection::open(&db).unwrap();
        a.execute_batch(PER_CONNECTION_PRAGMAS).unwrap();
        a.execute_batch(DATABASE_PRAGMAS).unwrap();
        a.execute_batch("PRAGMA wal_autocheckpoint = 0;").unwrap();
        a.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < target_version()) {
            a.execute_batch(sql).unwrap();
            a.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        a.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        a.execute_batch("CREATE TABLE wal_probe(x INTEGER);").unwrap();
        a.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        let b = Connection::open(&db).unwrap();
        let _: i64 = b.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0)).unwrap();
        a.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
             INSERT INTO wal_probe (x) SELECT i FROM n;",
        )
        .unwrap();
        let wal = dir.join("omni.db-wal");
        assert!(std::fs::metadata(&wal).map(|m| m.len() > 0).unwrap_or(false), "the rows must be in the WAL");
        WalDb { dir, db, a, _b: b, _tmp: tmp }
    }

    fn file_names(dir: &std::path::Path) -> Vec<String> {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn probe_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM wal_probe", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn pre_migration_backup_holds_the_commits_still_in_the_wal() {
        let mut w = wal_db();
        let before = target_version() - 1;

        // The old way, a file copy, misses the rows: the set-up really leaves
        // them in the WAL only.
        let plain = w.dir.join("plain.db");
        std::fs::copy(&w.db, &plain).unwrap();
        {
            let c = Connection::open(&plain).unwrap();
            assert_eq!(probe_count(&c), 0, "a plain file copy should miss the WAL's rows");
        }

        assert_eq!(apply(&mut w.a, Some(&w.db)).unwrap(), target_version());

        let names = file_names(&w.dir.join("backups"));
        assert_eq!(names.len(), 1, "exactly one file in backups, no -wal/-shm/-journal/.tmp: {names:?}");
        assert!(names[0].starts_with(&format!("omni.db.v{before}.")), "{names:?}");
        assert!(!names[0].ends_with(".tmp"), "{names:?}");
        let backup = w.dir.join("backups").join(&names[0]);

        assert_eq!(crate::repository::Repository::quick_check_file(&backup).unwrap(), vec!["ok".to_string()]);
        {
            let c = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert_eq!(probe_count(&c), 100, "the backup must hold the commits that were only in the WAL");
            let v: u32 = c.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0)).unwrap();
            assert_eq!(v, before, "the backup is taken before migrating");
            let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
            assert_eq!(mode, "delete");
        }

        assert_eq!(current_version(&w.a).unwrap(), target_version());
        assert_eq!(probe_count(&w.a), 100);
        assert!(w.a.is_autocommit());
    }

    #[test]
    fn a_failed_pre_migration_backup_leaves_nothing_and_the_migration_still_runs() {
        let before = target_version() - 1;

        // A copy that wrote part of its file and failed.
        let mut w = wal_db();
        backup_before_migration_with(&w.a, &w.db, before, u64::MAX, &mut |_, tmp| {
            std::fs::write(tmp, b"half a database").unwrap();
            anyhow::bail!("disk full")
        });
        let names = file_names(&w.dir.join("backups"));
        assert!(names.is_empty(), "a failed backup must leave nothing behind: {names:?}");
        assert!(w.a.is_autocommit());
        assert_eq!(apply(&mut w.a, None).unwrap(), target_version());

        // A copy that failed with its read still open on the connection.
        let mut w = wal_db();
        backup_before_migration_with(&w.a, &w.db, before, u64::MAX, &mut |c, _| {
            c.execute_batch("BEGIN DEFERRED").unwrap();
            let _: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0)).unwrap();
            anyhow::bail!("the backup could not get the database")
        });
        assert!(w.a.is_autocommit(), "the failed backup's read must be ended");
        assert_eq!(apply(&mut w.a, None).unwrap(), target_version());
        assert!(file_names(&w.dir.join("backups")).is_empty());
    }

    #[test]
    fn a_cut_pre_migration_backup_is_cleared_and_nothing_else_is_touched() {
        let mut w = wal_db();
        let backups = w.dir.join("backups");
        std::fs::create_dir_all(backups.join("taxonomy")).unwrap();
        let cut = ["omni.db.v7.20260101T000000Z.tmp", "omni.db.v7.20260101T000000Z.tmp-journal"];
        let kept = [
            "omni.db.v7.20260101T000000Z",
            "omni-2026-11-01.db.tmp",
            "omni-2026-11-01.db",
            "notes.txt",
        ];
        for name in cut.iter().chain(kept.iter()) {
            std::fs::write(backups.join(name), b"x").unwrap();
        }
        std::fs::write(backups.join("taxonomy").join("taxonomy-manual.json"), b"{}").unwrap();

        apply(&mut w.a, Some(&w.db)).unwrap();

        for name in cut {
            assert!(!backups.join(name).exists(), "{name} should have been cleared");
        }
        for name in kept {
            assert!(backups.join(name).exists(), "{name} must not be touched");
        }
        assert!(backups.join("taxonomy").join("taxonomy-manual.json").exists());
        let prefix = format!("omni.db.v{}.", target_version() - 1);
        let new: Vec<_> = file_names(&backups).into_iter().filter(|n| n.starts_with(&prefix)).collect();
        assert_eq!(new.len(), 1, "{new:?}");
        assert!(!new[0].ends_with(".tmp"), "{new:?}");
    }

    #[test]
    fn a_database_above_the_cap_is_not_backed_up_and_still_migrates() {
        let before = target_version() - 1;
        let real = &mut |c: &Connection, dest: &std::path::Path| crate::repository::copy_database(c, dest, &mut || {});

        let mut w = wal_db();
        backup_before_migration_with(&w.a, &w.db, before, 1, real);
        assert!(file_names(&w.dir.join("backups")).is_empty());
        assert_eq!(apply(&mut w.a, None).unwrap(), target_version());

        // The cap is measured from the connection, which counts the pages
        // that are only in the WAL; the main file alone does not.
        let w = wal_db();
        w.a.execute_batch(
            "CREATE TABLE wal_bulk(b BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
             INSERT INTO wal_bulk (b) SELECT zeroblob(200) FROM n;",
        )
        .unwrap();
        let pages: i64 = w.a.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        let page_size: i64 = w.a.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
        let file_len = std::fs::metadata(&w.db).unwrap().len();
        assert!((pages * page_size) as u64 > file_len, "the set-up must put pages in the WAL only");
        backup_before_migration_with(&w.a, &w.db, before, file_len, real);
        assert!(file_names(&w.dir.join("backups")).is_empty(), "a database above the cap was backed up");
    }

    /// A database at the target schema with one job, last opened by the SQLite
    /// version `key` (`None`: by a program from before P24.2), and no backups.
    fn db_last_opened_by(key: Option<&str>) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("omni.db");
        drop(crate::repository::Repository::new(&db).unwrap());
        let conn = Connection::open(&db).unwrap();
        conn.execute("INSERT INTO queue (url, slug, status) VALUES ('https://seed.example/1', '1_MCR_TEST', 'PENDING')", [])
            .unwrap();
        set_sqlite_version(&conn, key);
        std::fs::remove_dir_all(tmp.path().join("backups")).unwrap();
        (tmp, db)
    }

    fn set_sqlite_version(conn: &Connection, key: Option<&str>) {
        conn.execute("DELETE FROM app_meta WHERE key = 'sqlite_version'", []).unwrap();
        if let Some(v) = key {
            conn.execute("INSERT INTO app_meta (key, value) VALUES ('sqlite_version', ?)", rusqlite::params![v]).unwrap();
        }
    }

    fn stored_sqlite_version(db: &std::path::Path) -> Option<String> {
        use rusqlite::OptionalExtension;
        Connection::open(db)
            .unwrap()
            .query_row("SELECT value FROM app_meta WHERE key = 'sqlite_version'", [], |r| r.get(0))
            .optional()
            .unwrap()
    }

    /// Every file in `backups` is a finished backup of the target schema that
    /// opens and holds the job; returns how many there are.
    fn whole_backups(dir: &std::path::Path) -> usize {
        let names = file_names(&dir.join("backups"));
        for name in &names {
            assert!(name.starts_with(&format!("omni.db.v{}.", target_version())), "{names:?}");
            assert!(!name.contains(".tmp"), "{names:?}");
            let path = dir.join("backups").join(name);
            assert_eq!(crate::repository::Repository::quick_check_file(&path).unwrap(), vec!["ok".to_string()]);
            let c = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let jobs: i64 = c.query_row("SELECT COUNT(*) FROM queue", [], |r| r.get(0)).unwrap();
            assert_eq!(jobs, 1, "the backup must hold the rows");
        }
        names.len()
    }

    /// The upgrade from 1.5.0: no migration is pending, but the program brings
    /// another SQLite (P24.2).
    #[test]
    fn a_database_last_opened_by_an_unknown_sqlite_is_backed_up_once() {
        let (tmp, db) = db_last_opened_by(None);
        drop(crate::repository::Repository::new(&db).unwrap());
        assert_eq!(whole_backups(tmp.path()), 1);
        assert_eq!(stored_sqlite_version(&db).as_deref(), Some(rusqlite::version()));

        std::fs::remove_dir_all(tmp.path().join("backups")).unwrap();
        drop(crate::repository::Repository::new(&db).unwrap());
        assert_eq!(whole_backups(tmp.path()), 0, "the second start wrote another backup");
    }

    #[test]
    fn only_another_sqlite_version_makes_a_backup() {
        let (tmp, db) = db_last_opened_by(Some("3.46.0"));
        drop(crate::repository::Repository::new(&db).unwrap());
        assert_eq!(whole_backups(tmp.path()), 1);
        assert_eq!(stored_sqlite_version(&db).as_deref(), Some(rusqlite::version()));

        let (tmp, db) = db_last_opened_by(Some(rusqlite::version()));
        drop(crate::repository::Repository::new(&db).unwrap());
        assert_eq!(whole_backups(tmp.path()), 0);
    }

    /// A new database gets only the empty `v0` copy `apply` has always made.
    #[test]
    fn a_new_database_stores_the_sqlite_version_without_a_backup_of_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("omni.db");
        drop(crate::repository::Repository::new(&db).unwrap());
        let names = file_names(&tmp.path().join("backups"));
        assert!(names.iter().all(|n| n.starts_with("omni.db.v0.")), "{names:?}");
        assert_eq!(names.len(), 1, "{names:?}");
        assert_eq!(stored_sqlite_version(&db).as_deref(), Some(rusqlite::version()));
    }

    #[test]
    fn a_pending_migration_and_another_sqlite_make_one_backup() {
        let w = wal_db();
        set_sqlite_version(&w.a, Some("3.46.0"));
        drop(crate::repository::Repository::new(&w.db).unwrap());
        let names = file_names(&w.dir.join("backups"));
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].starts_with(&format!("omni.db.v{}.", target_version() - 1)), "{names:?}");
        assert_eq!(current_version(&w.a).unwrap(), target_version());
        assert_eq!(stored_sqlite_version(&w.db).as_deref(), Some(rusqlite::version()));
    }

    #[test]
    fn a_failed_backup_for_another_sqlite_does_not_stop_the_start() {
        let (tmp, db) = db_last_opened_by(None);
        std::fs::write(tmp.path().join("backups"), b"a file, not a folder").unwrap();
        drop(crate::repository::Repository::new(&db).unwrap());
        assert_eq!(stored_sqlite_version(&db).as_deref(), Some(rusqlite::version()), "not tried again at every start");
    }

    #[test]
    fn a_sqlite_version_that_cannot_be_read_or_written_does_not_stop_the_start() {
        // Not text: read as unknown, and replaced.
        let (tmp, db) = db_last_opened_by(None);
        Connection::open(&db)
            .unwrap()
            .execute("INSERT INTO app_meta (key, value) VALUES ('sqlite_version', x'00ff')", [])
            .unwrap();
        drop(crate::repository::Repository::new(&db).unwrap());
        assert_eq!(whole_backups(tmp.path()), 1);
        assert_eq!(stored_sqlite_version(&db).as_deref(), Some(rusqlite::version()));

        let (tmp, db) = db_last_opened_by(None);
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON app_meta WHEN NEW.key = 'sqlite_version'
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        drop(crate::repository::Repository::new(&db).unwrap());
        assert_eq!(whole_backups(tmp.path()), 1);
        assert_eq!(stored_sqlite_version(&db), None);
    }

    /// The service and a CLI call open the database together after an upgrade.
    #[test]
    fn two_openings_at_once_both_start_and_leave_only_whole_backups() {
        let (tmp, db) = db_last_opened_by(None);
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    gate.wait();
                    drop(crate::repository::Repository::new(&db).unwrap());
                });
            }
        });
        let n = whole_backups(tmp.path());
        assert!((1..=2).contains(&n), "{n} backups");
        assert_eq!(stored_sqlite_version(&db).as_deref(), Some(rusqlite::version()));
    }

    /// RUSTSEC-2026-0459 is fixed in the bundled SQLite; a downgrade must be noticed.
    #[test]
    fn the_bundled_sqlite_is_at_least_3_54() {
        assert!(rusqlite::version_number() >= 3_054_000, "{}", rusqlite::version());
    }

    /// Article siblings and queued offers from before migration 13 learn
    /// their parent from the notes they were written with (plan P7.6).
    #[test]
    fn earlier_article_siblings_get_their_parent_from_their_notes() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 12) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status, notes) VALUES
                (7,  'https://portal.gr/a', '1A_PAPADAKI_X', 'COMPLETED', 'Email: ΘΕΜΑΤΑ'),
                (8,  'https://x.com/i/status/2', '1B_PAPADAKI_X', 'PENDING', 'Also in the article of job #7: https://portal.gr/a'),
                (9,  'https://cdn.portal.gr/m.m3u8', '1C_PAPADAKI_X', 'PENDING', 'Offered from the article of job #7: https://portal.gr/a'),
                (10, 'https://youtu.be/q', '2_PAPADAKI_Y', 'PENDING', NULL),
                (11, 'https://youtu.be/r', '3_PAPADAKI_Y', 'PENDING', 'Also in the article of job #: broken');",
        )
        .unwrap();

        apply(&mut conn, None).unwrap();

        let parent = |id: i64| -> Option<i64> {
            conn.query_row("SELECT parent_job_id FROM queue WHERE id = ?", rusqlite::params![id], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(parent(8), Some(7));
        assert_eq!(parent(9), Some(7));
        assert_eq!(parent(7), None);
        assert_eq!(parent(10), None);
        assert_eq!(parent(11), None, "a note without a number must not invent parent 0");

        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('processed_mail')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for c in ["received_at", "from_name", "to_addrs", "cc_addrs", "body_text", "attachments_json", "parse_json"] {
            assert!(columns.iter().any(|x| x == c), "processed_mail.{c} missing: {columns:?}");
        }
    }

    /// Upgrading a real v1 database: the rows survive, the UNIQUE(url)
    /// constraint is gone, and jobs the old code left mid-flight are requeued.
    #[test]
    fn v1_database_upgrades_without_losing_jobs() {
        let mut conn = Connection::open_in_memory().unwrap();

        // Build a v1 database exactly as the old code would have left it.
        conn.execute_batch(MIGRATIONS[0].1).unwrap();
        conn.execute_batch(
            "INSERT INTO queue (url, slug, status) VALUES
                ('https://www.youtube.com/watch?v=a', '1_PAPADAKI_ONE', 'COMPLETED'),
                ('https://www.youtube.com/watch?v=b', '2_PAPADAKI_TWO', 'DOWNLOADING'),
                ('https://www.youtube.com/watch?v=c', '3_PAPADAKI_TRE', 'TRANSCODING'),
                ('https://www.youtube.com/watch?v=d', '4_PAPADAKI_FOR', 'REQUIRES_REVIEW');",
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, applied_at) VALUES (1, '2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();

        apply(&mut conn, None).unwrap();

        // Nothing lost.
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 4, "jobs were lost rebuilding the queue table");

        // Jobs the old code abandoned mid-flight are requeued, not stranded
        // forever in DOWNLOADING/TRANSCODING with no owner (defect D-02).
        let requeued: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM queue WHERE status='PENDING' AND stage='QUEUED'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(requeued, 2, "orphaned in-flight jobs were not requeued");

        // Terminal states are untouched.
        let completed: i64 = conn
            .query_row("SELECT COUNT(*) FROM queue WHERE status='COMPLETED'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(completed, 1);
        let review: i64 = conn
            .query_row("SELECT COUNT(*) FROM queue WHERE status='REQUIRES_REVIEW'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(review, 1);

        // UNIQUE(url) is gone (defect D-10): the same link must be queueable
        // again for a different journalist or after a discard.
        conn.execute(
            "INSERT INTO queue (url, slug, status) VALUES ('https://www.youtube.com/watch?v=a', '9_NIKOLAOU_AGAIN', 'PENDING')",
            [],
        )
        .expect("re-queuing a previously seen URL must be allowed");

        // New columns are present and defaulted.
        let (attempts, max_attempts, stage): (i64, i64, String) = conn
            .query_row(
                "SELECT attempts, max_attempts, stage FROM queue WHERE slug='9_NIKOLAOU_AGAIN'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((attempts, max_attempts, stage.as_str()), (0, 3, "QUEUED"));
    }

    /// P11.10: migration 40 gives a held video still waiting a `clock_at` (its
    /// clock accounted up to the upgrade) and leaves a decided one without.
    #[test]
    fn migration_40_accounts_waiting_held_clocks_up_to_the_upgrade() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= 39) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'AWAITING_APPROVAL');
             INSERT INTO queue (id, url, slug, status) VALUES (6, 'https://a.example/2', '2_ANNA_X', 'REQUIRES_REVIEW');
             INSERT INTO held_outputs (job_id, path, bytes, sha256, created_at, expires_at)
                VALUES (5, 'p', 1, 'abc', '2026-01-01T00:00:00.000Z', '2026-01-02T00:00:00.000Z');
             INSERT INTO held_outputs (job_id, path, bytes, sha256, created_at, expires_at, decision)
                VALUES (6, 'q', 1, 'abc', '2026-01-01T00:00:00.000Z', '2026-01-02T00:00:00.000Z', 'expired');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let clock = |id: i64| -> Option<String> {
            conn.query_row("SELECT clock_at FROM held_outputs WHERE job_id = ?", rusqlite::params![id], |r| r.get(0)).unwrap()
        };
        let waiting = clock(5).expect("a waiting row is accounted");
        assert!(crate::timestamps::parse_opt(Some(waiting.clone())).is_some_and(|t| t > chrono::Utc::now() - chrono::Duration::minutes(5)), "{waiting}");
        assert_eq!(clock(6), None, "a decided row is left");
    }

    /// P21.6e: the players-learned migration keeps an existing held row (its
    /// `frame_host` NULL: an ordinary hold) and creates an empty `player_hosts`.
    #[test]
    fn migration_player_hosts_keeps_held_rows_and_starts_empty() {
        // Found by its content, not a hardcoded number (renumbered at merge).
        let last = MIGRATIONS
            .iter()
            .find(|(_, sql)| sql.contains("CREATE TABLE IF NOT EXISTS player_hosts"))
            .map(|(v, _)| *v)
            .unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < last) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])
                .unwrap();
        }
        assert!(columns_of(&conn, "player_hosts").is_empty(), "player_hosts exists before the migration");
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'AWAITING_APPROVAL');
             INSERT INTO held_outputs (job_id, path, bytes, sha256, created_at, expires_at)
                VALUES (5, 'p', 7, 'abc', '2026-01-01T00:00:00.000Z', '2026-01-02T00:00:00.000Z');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let (path, bytes, host): (String, i64, Option<String>) = conn
            .query_row("SELECT path, bytes, frame_host FROM held_outputs WHERE job_id = 5", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!((path.as_str(), bytes, host), ("p", 7, None));
        let cols = columns_of(&conn, "player_hosts");
        for c in ["host", "approvals", "rejections", "last_decision", "first_at", "last_at", "last_job_id"] {
            assert!(cols.iter().any(|x| x == c), "player_hosts.{c} missing: {cols:?}");
        }
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM player_hosts", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    /// P22.1: a 1.3.0 database (every migration before the dismissals one) with an
    /// archived mail upgrades with its rows as they were and no dismissal made up.
    #[test]
    fn migration_mail_dismissals_keeps_the_mail_and_starts_empty() {
        let this = MIGRATIONS
            .iter()
            .find(|(_, sql)| sql.contains("CREATE TABLE IF NOT EXISTS mail_dismissals"))
            .map(|(v, _)| *v)
            .unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        current_version(&conn).unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < this) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v]).unwrap();
        }
        assert!(columns_of(&conn, "mail_dismissals").is_empty(), "the table exists before its migration");
        conn.execute_batch(
            "INSERT INTO processed_mail (internet_message_id, processed_at, outcome, from_address, jobs_json, archived_at)
                VALUES ('<old@letter.example>', '2026-12-01T08:00:00.000Z', 'NO_LINKS', 'News@Letter.example', '[]', '2026-12-01T09:00:00.000Z');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let archived: Option<String> = conn
            .query_row("SELECT archived_at FROM processed_mail WHERE internet_message_id = '<old@letter.example>'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(archived.as_deref(), Some("2026-12-01T09:00:00.000Z"));
        for table in ["mail_dismissals", "mail_suggestion_declines"] {
            let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap();
            assert_eq!(n, 0, "{table}");
        }
        // Only the three ways a person dismisses a mail.
        let insert = |how: &str| {
            conn.execute(
                "INSERT INTO mail_dismissals (internet_message_id, how, actor, dismissed_at) VALUES ('<a@b>', ?, 'mcr', 'x')",
                rusqlite::params![how],
            )
        };
        for how in ["manual", "advised", "advised_all"] {
            insert(how).unwrap();
        }
        assert!(insert("nightly").is_err());
    }

    /// P23.3: a 1.4.0 queue gets the long-video columns empty: no job of it waits.
    #[test]
    fn migration_clip_columns_start_empty_and_keep_the_jobs() {
        let this = MIGRATIONS
            .iter()
            .find(|(_, sql)| sql.contains("ALTER TABLE queue ADD COLUMN clip_state"))
            .map(|(v, _)| *v)
            .unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        current_version(&conn).unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < this) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v]).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO queue (url, slug, journalist, keyword, status, error_code)
                VALUES ('https://site.example/v', '1_ANNA_X', 'ANNA', 'X', 'REQUIRES_REVIEW', 'SOURCE_TOO_LONG');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        type Row = (String, Option<String>, Option<i64>, Option<i64>, Option<String>, Option<f64>);
        let row: Row = conn
            .query_row(
                "SELECT error_code, clip_state, clip_in_ms, clip_out_ms, clip_source, source_secs FROM queue",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(row, ("SOURCE_TOO_LONG".to_string(), None, None, None, None, None));
    }

    /// P23: a 1.4.0 database (every migration before this one) with jobs upgrades with its rows as
    /// they were: no title made up, no usage counted.
    #[test]
    fn migration_assist_usage_and_source_title_keep_the_jobs_and_start_empty() {
        let this = MIGRATIONS
            .iter()
            .find(|(_, sql)| sql.contains("CREATE TABLE IF NOT EXISTS assist_usage"))
            .map(|(v, _)| *v)
            .unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        current_version(&conn).unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < this) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v]).unwrap();
        }
        assert!(columns_of(&conn, "assist_usage").is_empty(), "the table exists before its migration");
        assert!(!columns_of(&conn, "queue").iter().any(|c| c == "source_title"));
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, status, keyword_source) VALUES (5, 'https://a.example/1', '1_ANNA_X', 'COMPLETED', 'subject');
             INSERT INTO queue (id, url, slug, status) VALUES (6, 'https://a.example/2', '2_ANNA_X', 'REQUIRES_REVIEW');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let rows: Vec<(i64, String, Option<String>, Option<String>)> = conn
            .prepare("SELECT id, status, keyword_source, source_title FROM queue ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [(5, "COMPLETED".to_string(), Some("subject".to_string()), None), (6, "REQUIRES_REVIEW".to_string(), None, None)]
        );
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM assist_usage", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        conn.execute("INSERT INTO assist_usage (day) VALUES ('2026-12-22')", []).unwrap();
        let zero: i64 = conn
            .query_row("SELECT calls + tokens_in + tokens_cached + tokens_cache_write + tokens_out FROM assist_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(zero, 0);
        assert!(conn.execute("INSERT INTO assist_usage (day) VALUES ('2026-12-22')", []).is_err(), "one row per day");
    }

    /// P25.3: a 1.5.0 queue gets `own_video` empty, its jobs as they were, and the index the
    /// duplicate rules use.
    #[test]
    fn migration_own_video_starts_empty_and_keeps_the_jobs() {
        let this = MIGRATIONS
            .iter()
            .find(|(_, sql)| sql.contains("ALTER TABLE queue ADD COLUMN own_video"))
            .map(|(v, _)| *v)
            .unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        current_version(&conn).unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < this) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v]).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO queue (url, url_normalized, slug, journalist, keyword, status)
                VALUES ('https://site.example/v/', 'https://site.example/v', '1_ANNA_X', 'ANNA', 'X', 'COMPLETED');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let row: (String, String, String, Option<String>) = conn
            .query_row("SELECT url, url_normalized, status, own_video FROM queue", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        assert_eq!(row, ("https://site.example/v/".into(), "https://site.example/v".into(), "COMPLETED".into(), None));
        let on: String = conn.query_row("SELECT tbl_name FROM sqlite_master WHERE name = 'idx_queue_own_video'", [], |r| r.get(0)).unwrap();
        assert_eq!(on, "queue");
    }

    /// P27.1: an older queue gets the five `ingest_copy_*` columns empty, its jobs as they were.
    #[test]
    fn migration_ingest_copy_starts_empty_and_keeps_the_jobs() {
        let this = MIGRATIONS
            .iter()
            .find(|(_, sql)| sql.contains("ALTER TABLE queue ADD COLUMN ingest_copy_state"))
            .map(|(v, _)| *v)
            .unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        current_version(&conn).unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < this) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v]).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO queue (url, slug, journalist, keyword, status, file_path, ingested_at, ingest_from)
                VALUES ('https://site.example/v', '1_ANNA_X', 'ANNA', 'X', 'COMPLETED', 'W:/w/Ingested/1.mxf', '2026-12-01T10:00:00Z', 'W:/w/1.mxf');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let kept: (String, String, String, String) = conn
            .query_row("SELECT status, file_path, ingested_at, ingest_from FROM queue", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        assert_eq!(
            kept,
            ("COMPLETED".into(), "W:/w/Ingested/1.mxf".into(), "2026-12-01T10:00:00Z".into(), "W:/w/1.mxf".into())
        );
        let empty: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM queue WHERE ingest_copy_state IS NULL AND ingest_copy_to IS NULL
                   AND ingest_copy_bytes IS NULL AND ingest_copy_at IS NULL AND ingest_copy_code IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(empty, 1);
    }

    /// P28.2: jobs and held videos of before it have no player's delivery and no reason.
    #[test]
    fn migration_player_deliveries_start_empty_and_keep_the_rows() {
        let this = MIGRATIONS.iter().find(|(_, sql)| sql.contains("ADD COLUMN auto_player_host")).map(|(v, _)| *v).unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        current_version(&conn).unwrap();
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < this) {
            conn.execute_batch(sql).unwrap();
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v]).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO queue (id, url, slug, journalist, keyword, status) VALUES (7, 'https://site.example/v', '1_ANNA_X', 'ANNA', 'X', 'AWAITING_APPROVAL');
             INSERT INTO held_outputs (job_id, path, bytes, sha256, created_at, expires_at) VALUES (7, 'temp/held/7/1.mxf', 10, 'ab', '2026-12-01T10:00:00Z', '2026-12-02T10:00:00Z');",
        )
        .unwrap();
        assert_eq!(apply(&mut conn, None).unwrap(), target_version());
        let row: (String, Option<String>, i64, String, Option<String>) = conn
            .query_row(
                "SELECT q.status, q.auto_player_host, q.auto_player_wrong, h.sha256, h.why FROM queue q JOIN held_outputs h ON h.job_id = q.id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(row, ("AWAITING_APPROVAL".into(), None, 0, "ab".into(), None));
    }
}
