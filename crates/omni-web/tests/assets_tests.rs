//! Front-end guarantees, enforced as tests (plan P2.3/W-03, P2.5/W-08).
//!
//! Both defects are the kind that come back. `innerHTML = \`…${x}\`` is the
//! obvious way to build a row, and a CDN `<script>` is the obvious way to get
//! an icon set, so a reviewer noticing them once is not a fix. These tests
//! read the shipped assets and fail the build instead.

use std::collections::BTreeMap;

use anyhow::Result;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use std::net::SocketAddr;
use tempfile::TempDir;
use tower::ServiceExt;

use omni_core::config::AppConfig;
use omni_core::models::{JobStatus, UserRole};
use omni_core::repository::Repository;
use omni_web::assets::WebAssets;
use omni_web::server::WebServer;
use omni_web::state::AppState;

/// A comment line in HTML, CSS or JS.
///
/// These checks read source text rather than parse it, so the prose that
/// explains *why* a thing is banned would otherwise trip the ban.
fn is_comment(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("//")
        || t.starts_with('*')
        || t.starts_with("/*")
        || t.starts_with("<!--")
        || t.starts_with("--")
}

/// Every shipped asset, as `path -> contents`.
fn all_assets() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for path in WebAssets::iter() {
        let path = path.to_string();
        if let Some(file) = WebAssets::get(&path) {
            out.insert(path, String::from_utf8_lossy(&file.data).into_owned());
        }
    }
    out
}

// ==========================================
// W-03 — stored XSS
// ==========================================

#[test]
fn no_asset_writes_html_from_a_string() {
    // `innerHTML`, `outerHTML`, `document.write` and `insertAdjacentHTML` all
    // parse their argument as markup. Job URLs and error messages arrive from
    // email, so any of them is a path from "someone mailed the newsroom" to
    // "script ran in an operator's browser".
    const BANNED: &[&str] = &[
        "innerHTML",
        "outerHTML",
        "document.write",
        "insertAdjacentHTML",
        // `new Function` and `eval` are the same problem one level up.
        "eval(",
    ];

    let mut offences = Vec::new();
    for (path, body) in all_assets() {
        if !(path.ends_with(".html") || path.ends_with(".js")) {
            continue;
        }
        for (line_no, line) in body.lines().enumerate() {
            if is_comment(line) {
                continue;
            }
            for banned in BANNED {
                if line.contains(banned) {
                    offences.push(format!("{path}:{} contains `{banned}`", line_no + 1));
                }
            }
        }
    }

    assert!(
        offences.is_empty(),
        "build DOM nodes with `el()`/`textContent` instead:\n  {}",
        offences.join("\n  ")
    );
}

#[test]
fn no_asset_carries_inline_event_handlers_or_inline_script() {
    // The CSP is `script-src 'self'` with no `'unsafe-inline'`, so an inline
    // handler would not run anyway — it would just silently stop working. And
    // `onclick="…${value}"` is the string-built-markup problem wearing a hat.
    let mut offences = Vec::new();
    for (path, body) in all_assets() {
        if !path.ends_with(".html") {
            continue;
        }
        for (line_no, line) in body.lines().enumerate() {
            for attr in ["onclick=", "onsubmit=", "onchange=", "oninput=", "onload=", "onerror="] {
                if line.contains(attr) {
                    offences.push(format!("{path}:{} has inline `{attr}`", line_no + 1));
                }
            }
            // An inline `<script>` body (as opposed to `<script src=...>`).
            let trimmed = line.trim();
            if trimmed.starts_with("<script") && !trimmed.contains("src=") {
                offences.push(format!("{path}:{} has an inline <script>", line_no + 1));
            }
        }
    }
    assert!(
        offences.is_empty(),
        "attach listeners in the module instead:\n  {}",
        offences.join("\n  ")
    );
}

#[tokio::test]
async fn a_hostile_job_url_is_returned_as_data_and_never_as_markup() -> Result<()> {
    // The attack: a journalist's automated mail, or anyone who can write to
    // the ingest address, includes this as a link. It reaches the queue, and
    // the MCR panel renders it on the operator's screen.
    const PAYLOAD: &str = "https://evil.example/\"><img src=x onerror=alert(1)>";

    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;
    let token = omni_core::auth::generate_session_token();
    let mcr = repo.create_user(
        "desk@example.gr",
        "correct-horse-battery",
        UserRole::OpenMcr,
        "MCR Desk",
        None,
    )?;
    repo.create_session(mcr, &token, 1)?;

    // Straight into the database: this models a job that arrived by email,
    // which is not subject to the submission API's URL check.
    repo.add_job(
        PAYLOAD,
        "1_MCR_XSS",
        "MCR",
        "XSS",
        "1",
        0,
        JobStatus::RequiresReview,
        None,
        Some("<script>alert('notes')</script>"),
        None,
    )?;
    repo.update_job_status(
        1,
        JobStatus::RequiresReview,
        Some("<img src=x onerror=alert('err')>"),
        None,
        None,
    )?;

    let state = AppState::new(repo.clone(), AppConfig::default(), dir.path().join("cfg.json"));
    let router = WebServer::build_router(state);

    let res = router
        .clone()
        .layer(MockConnectInfo("127.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .uri("/api/jobs?view=review")
                .header("cookie", format!("omni_session={token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    let content_type = res
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()?
        .to_string();
    // JSON, not HTML: a browser never parses this response as markup.
    assert!(content_type.starts_with("application/json"), "{content_type}");

    let bytes = res.into_body().collect().await?.to_bytes();
    let body = String::from_utf8_lossy(&bytes).into_owned();

    // The payload round-trips intact (the operator must see the real URL to
    // judge it) but as a JSON string value, with the quote escaped.
    let json: serde_json::Value = serde_json::from_slice(&bytes)?;
    let job = &json["jobs"][0];
    assert_eq!(job["url"].as_str().unwrap(), PAYLOAD);
    assert!(
        body.contains(r#"\"><img"#),
        "the quote must be escaped in the JSON encoding: {body}"
    );

    // And the served HTML does not contain it at all -- the panels are static
    // documents that fetch their data, so there is no server-side template to
    // inject into in the first place.
    let page = router
        .clone()
        .layer(MockConnectInfo("127.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .uri("/mcr")
                .header("cookie", format!("omni_session={token}"))
                .body(Body::empty())?,
        )
        .await?;
    let page_body = page.into_body().collect().await?.to_bytes();
    let page_text = String::from_utf8_lossy(&page_body);
    assert!(!page_text.contains("onerror"), "the page must not embed job data");

    Ok(())
}

// ==========================================
// W-08 — offline panels
// ==========================================

#[test]
fn no_asset_references_an_external_origin() {
    // MCR workstations sit on a restricted VLAN. With the CDN tags, the panels
    // rendered as unstyled text at exactly the moment they were needed -- and
    // a CDN script is an unsigned third party with full DOM access on a
    // machine that can write to the playout share.
    // A URL in a `placeholder` or a default form value is text the operator
    // reads, not something the browser fetches. What matters is a *load*: an
    // element source, a stylesheet link, a CSS import, or a module import.
    const LOADERS: &[&str] = &["src=", "href=", "@import", "url(", "from '", "from \"", "import("];
    // These never appear for a legitimate reason, wherever they are.
    const NEVER: &[&str] = &["cdn.tailwindcss", "unpkg.com", "fonts.googleapis", "fonts.gstatic"];

    let mut offences = Vec::new();
    for (path, body) in all_assets() {
        for (line_no, line) in body.lines().enumerate() {
            // Comments and doc text may name a URL; only live references count.
            if is_comment(line) {
                continue;
            }
            let trimmed = line.trim();

            for marker in NEVER {
                if line.contains(marker) {
                    offences.push(format!("{path}:{}: {}", line_no + 1, trimmed));
                }
            }

            let absolute = line.contains("http://") || line.contains("https://");
            let loads = LOADERS.iter().any(|m| line.contains(m));
            if absolute && loads {
                // The SVG namespace is an identifier, not a fetch.
                if line.contains("www.w3.org") {
                    continue;
                }
                // A link to a job's own URL is the operator following the
                // story; it is opened on click, not loaded with the page.
                if line.contains("noopener") {
                    continue;
                }
                offences.push(format!("{path}:{}: {}", line_no + 1, trimmed));
            }
        }
    }

    assert!(
        offences.is_empty(),
        "panels must load nothing from outside this server:\n  {}",
        offences.join("\n  ")
    );
}

#[test]
fn every_asset_referenced_by_a_page_is_actually_shipped() {
    // A stylesheet that 404s is a panel that renders as unstyled text, and it
    // would otherwise only be noticed by opening each page by hand.
    let assets = all_assets();
    let mut missing = Vec::new();

    for (path, body) in &assets {
        if !path.ends_with(".html") && !path.ends_with(".js") {
            continue;
        }
        for reference in body.split(['"', '\'']) {
            let Some(rest) = reference.strip_prefix("/static/") else {
                continue;
            };
            let file = rest.split(['?', '#']).next().unwrap_or(rest);
            if file.is_empty() {
                continue;
            }
            let key = format!("static/{file}");
            if !assets.contains_key(&key) {
                missing.push(format!("{path} references /static/{file}, which is not shipped"));
            }
        }
    }

    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

#[tokio::test]
async fn static_assets_are_served_and_cacheable() -> Result<()> {
    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;
    let state = AppState::new(repo, AppConfig::default(), dir.path().join("cfg.json"));
    let router = WebServer::build_router(state);

    for (path, mime) in [
        ("/static/app.css", "text/css"),
        ("/static/app.js", "javascript"),
        ("/static/icons.svg", "image/svg"),
    ] {
        let res = router
            .clone()
            .layer(MockConnectInfo("127.0.0.1:1".parse::<SocketAddr>()?))
            .oneshot(Request::builder().uri(path).body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let content_type = res.headers().get("content-type").unwrap().to_str()?;
        assert!(content_type.contains(mime), "{path} served as {content_type}");
        assert!(res
            .headers()
            .get("cache-control")
            .unwrap()
            .to_str()?
            .contains("max-age"));
    }

    // Traversal is refused rather than relied upon to miss.
    let res = router
        .clone()
        .layer(MockConnectInfo("127.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .uri("/static/..%2f..%2fmcr.html")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    Ok(())
}

/// Regression (2026-09-30): the shared `api()` helper answered every 401
/// with "Session expired." before reading the response, so a sign-in with an
/// address that has no account said "Session expired." — and sent the
/// operator looking for a session problem. On the login page the server's
/// own message must be shown.
#[test]
fn a_failed_sign_in_shows_the_servers_message_not_session_expired() {
    let assets = all_assets();
    let app = assets.get("static/app.js").expect("app.js shipped");
    let code: Vec<&str> = app.lines().filter(|l| !is_comment(l)).collect();
    let body_read = code.iter().position(|l| l.contains("await response.text()")).expect("body read");
    let unauthorized = code.iter().position(|l| l.contains("response.status === 401")).expect("401 branch");
    assert!(body_read < unauthorized, "the 401 branch runs before the response body is read");
    let branch = code[unauthorized..].iter().take(12).copied().collect::<Vec<_>>().join("\n");
    assert!(branch.contains("serverMessage"), "the 401 branch ignores the server's message:\n{branch}");

    // And every page imports the same app.js: two versions of one module
    // would load twice, with two copies of its state.
    let versions: std::collections::BTreeSet<&str> = assets
        .values()
        .flat_map(|s| s.match_indices("/static/app.js?v=").map(move |(i, _)| &s[i..i + 19]))
        .collect();
    assert_eq!(versions.len(), 1, "pages import different app.js versions: {versions:?}");
}

/// P1.10: the desk's live job events. One URL per ES module (two versions of a
/// module load twice), and the desk no longer refetches everything per event.
#[test]
fn desk_modules_have_one_url_each_and_mcr_handles_job_events_in_place() {
    let assets = all_assets();
    for (module, version) in [
        ("desk.js", 47),
        ("inbox.js", 56),
        ("approval.js", 42),
        ("notify.js", 42),
        ("mcr.js", 86),
        ("status.js", 30),
        ("status.css", 16),
        ("worklist.js", 29),
        ("undo.js", 31),
        ("dialog.js", 30),
        ("keys.js", 28),
        ("sound.js", 27),
        ("board.js", 25),
        ("user.js", 42),
        ("toast.js", 30),
        ("text.js", 28),
        ("text.el.js", 28),
        ("player.js", 5),
        ("timecode.js", 1),
    ] {
        let needle = format!("/static/{module}?v=");
        let mut found = std::collections::BTreeSet::new();
        for s in assets.values() {
            for (i, _) in s.match_indices(needle.as_str()) {
                let rest = &s[i + needle.len()..];
                let n = rest.chars().take_while(|c| c.is_ascii_digit()).count();
                found.insert(rest[..n].to_string());
            }
        }
        assert_eq!(found, [version.to_string()].into(), "{module} is imported under different versions");
        // The browser tests' own pages: another `?v=` there is another copy of the module, with its own state.
        for page in [include_str!("desk_page/checks.js"), include_str!("player_page/checks.js")] {
            for (i, _) in page.match_indices(needle.as_str()) {
                let rest = &page[i + needle.len()..];
                assert!(rest.starts_with(&format!("{version}'")), "a browser test imports an old {module}");
            }
        }
    }
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    assert!(mcr.contains("applyJobEvent"), "mcr.js does not apply job events in place");
    // P12.14: the desk's stream carries `desk=1` (it counts as an open desk).
    assert!(mcr.contains("new EventSource('/api/events?desk=1')"), "mcr.js opens no stream of its own");
    assert!(!mcr.contains("live(() =>"), "mcr.js still refetches everything per event");
    // Events are an accelerator: the 5 s poll must not depend on the stream, or new, requeued
    // and reaped jobs and health changes (which send no event) would lag.
    assert!(mcr.contains("setInterval(reloadAll, 5000)"), "the unconditional 5 s poll is gone");
    assert!(!mcr.contains("readyState"), "the poll is gated on the stream state");
    // The module ends with the top-level poll and nothing after it: a leftover
    // `}, 5000);` from an old wrapper is a SyntaxError that kills the whole desk.
    let tail: Vec<&str> = mcr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    assert_eq!(
        tail[tail.len() - 2..],
        ["setInterval(reloadAll, 5000);", "reloadAll();"],
        "mcr.js must end with the unconditional poll"
    );
}

/// One app.css URL across every page, so a bump cannot miss one.
#[test]
fn every_page_links_the_same_app_css_version() {
    let versions: std::collections::BTreeSet<String> = all_assets()
        .values()
        .flat_map(|s| {
            s.match_indices("/static/app.css?v=").map(move |(i, m)| {
                let rest = &s[i + m.len()..];
                rest.chars().take_while(|c| c.is_ascii_digit()).collect::<String>()
            })
        })
        .collect();
    assert_eq!(versions.len(), 1, "pages link different app.css versions: {versions:?}");
}

/// P19.13: static files are cached for a day, so a changed module needs a new `?v=`, and so
/// does every module that imports it, up to the pages. Git is not here at test time, so this
/// pins the rules that make a forgotten bump visible: every import, `<script src>` and
/// `<link href>` to `/static/` carries a `?v=`, and each module has exactly one URL across all
/// its importers and pages (an importer left behind loads a second, stale copy).
#[test]
fn a_changed_asset_never_keeps_its_old_url() {
    let assets = all_assets();
    let mut urls: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    let mut unversioned = Vec::new();
    for (path, body) in &assets {
        if !(path.ends_with(".js") || path.ends_with(".html")) {
            continue;
        }
        for (i, _) in body.match_indices("/static/") {
            let rest = &body[i..];
            let end = rest.find(['\'', '"', '`', ' ', '\r', '\n', ')']).unwrap_or(rest.len());
            let url = &rest[..end];
            let (file, version) = match url.split_once("?v=") {
                Some((file, version)) => (file, Some(version)),
                None => (url, None),
            };
            if !(file.ends_with(".js") || file.ends_with(".css")) {
                continue;
            }
            let before = body[..i].trim_end_matches(['\'', '"']);
            let reference = ["from ", "import(", "src=", "href="].iter().any(|p| before.ends_with(p));
            match version {
                Some(v) => {
                    assert!(!v.is_empty() && v.chars().all(|c| c.is_ascii_digit()), "{path}: {url} has no plain ?v=N");
                    urls.entry(file.to_string()).or_default().insert(v.to_string());
                }
                None if reference => unversioned.push(format!("{path}: {url}")),
                None => {}
            }
        }
    }
    assert!(unversioned.is_empty(), "a /static/ reference without ?v= is cached for a day:\n  {}", unversioned.join("\n  "));
    // The scan saw the module graph, not nothing.
    for module in ["/static/app.js", "/static/text.el.js", "/static/toast.js", "/static/mcr.js", "/static/app.css"] {
        assert!(urls.contains_key(module), "{module} is never referenced with a ?v=");
    }
    let split: Vec<String> = urls
        .iter()
        .filter(|(_, versions)| versions.len() != 1)
        .map(|(file, versions)| format!("{file} as ?v={versions:?}"))
        .collect();
    assert!(split.is_empty(), "a module has two URLs (an importer was not bumped):\n  {}", split.join("\n  "));
    // The stylesheets: every page links app.css, the three list pages status.css, all at one version.
    for (sheet, pages) in [
        ("app.css", &["mcr.html", "user.html", "board.html", "admin.html", "login.html"][..]),
        ("status.css", &["mcr.html", "user.html", "board.html"][..]),
    ] {
        let v = urls[&format!("/static/{sheet}")].iter().next().expect("one version");
        for page in pages {
            let html = assets.get(*page).unwrap_or_else(|| panic!("{page} shipped"));
            assert!(html.contains(&format!("href=\"/static/{sheet}?v={v}\"")), "{page} does not link {sheet}?v={v}");
        }
    }
}

/// P11.3b: the late strip is loaded on every refresh and reconciled by job id, the chime reads
/// `queue.late` (and is not part of the needs-a-person count), and a video that waits for the
/// watchfolder says so.
#[test]
fn the_late_strip_is_loaded_every_cycle_and_reconciled_in_place() {
    let assets = all_assets();
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    assert!(
        mcr.contains("`/api/jobs?view=late&per_page=${LATE_ROWS * 2}&counts=0`"),
        "mcr.js does not load the late list (twice the strip, no badges: P17.31)"
    );
    assert!(
        mcr.contains("const reloadAll = () => { refresh(); loadStatus(); loadLate(); };"),
        "the late strip is not part of the 5 s cycle on every tab"
    );
    assert!(mcr.contains("syncKeyedList(lateList,"), "the late strip is not reconciled by job id");
    assert!(mcr.contains("/now`, { method: 'POST' }"), "no «Τώρα» action");
    // P11.7: «Τώρα» for a back-off and for a stream still live waiting for its next check.
    let row = mcr.split("function lateRow(job)").nth(1).and_then(|s| s.split("\n}").next()).expect("mcr.js has lateRow");
    let button = row.split("el('button'").next().unwrap();
    assert!(
        button.contains("job.wait_reason === 'retry' || job.wait_reason === 'live'"),
        "the late strip does not offer «Τώρα» for both 'retry' and 'live':\n{row}"
    );
    assert!(row.contains("runNow(job, ev.currentTarget)"), "the late row's button does not run the job now");
    // P12.7: the words are in the dictionary (text.el.js), the code reads them by key.
    let words = desk_dictionary(&assets);
    // P19.9: «και άλλο 1», «και άλλα 3» (one form per number).
    assert!(
        mcr.contains("tn('late.more', extra)") && words["late.more.other"] == "και άλλα {n}" && words["late.more.one"] == "και άλλο 1",
        "the strip does not cap its rows"
    );
    let page = assets.get("mcr.html").expect("mcr.html shipped");
    let strip = page.find("id=\"late-strip\"").expect("the strip is in mcr.html");
    assert!(strip < page.find("class=\"tabs\"").unwrap(), "the strip is not above the tab bar");

    let notify = assets.get("static/notify.js").expect("notify.js shipped");
    assert!(notify.contains("  workers: '"), "CHECK_WHO has no entry for the workers check");
    assert!(notify.contains("queue.late"), "notify.js does not read queue.late");
    // P12.14: the needs-a-person count is `personCount` (held videos have their own reminder).
    let need = notify.split("function personCount").nth(1).and_then(|s| s.split('}').next()).unwrap();
    assert!(!need.contains("late"), "late videos must not count as needing a person");

    let desk = assets.get("static/desk.js").expect("desk.js shipped");
    assert!(
        desk.contains("t('desk.wait.delivery')") && words["desk.wait.delivery"] == "Περιμένει τον φάκελο παράδοσης",
        "desk.js has no watchfolder wait text"
    );
    assert!(desk.contains("export function lateReason"), "desk.js has no lateReason");

    // P11.7: a stream still live says so, with its next check's time, in the late strip.
    let late = desk.split("export function lateReason").nth(1).and_then(|s| s.split("\nexport function").next()).unwrap();
    let live = late.split("case 'live':").nth(1).expect("lateReason has no case for wait_reason 'live'");
    let live = live.split("case '").next().unwrap();
    assert!(
        live.contains("t('desk.late.live')") && words["desk.late.live"] == "Ζωντανή μετάδοση",
        "the live case does not say «Ζωντανή μετάδοση»:\n{live}"
    );
    assert!(
        live.contains("t('desk.late.live_at', { at })") && live.contains("clock(job.next_try_at)")
            && words["desk.late.live_at"].contains("επόμενος έλεγχος {at}"),
        "the live case does not show the next check's time:\n{live}"
    );
}

/// The desk's dictionary (P12.7), `static/text.el.js`, as key -> text. Fails on a key given twice
/// (a JS object keeps the last one silently).
fn desk_dictionary(assets: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    dictionary(assets, "static/text.el.js")
}

/// A dictionary module (`export default { 'key': 'text', … }`, one entry per line) as key → raw text.
fn dictionary(assets: &BTreeMap<String, String>, name: &str) -> BTreeMap<String, String> {
    let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped"));
    let body = src.split("export default {").nth(1).and_then(|s| s.split("\n};").next()).unwrap_or_else(|| panic!("{name} exports a dictionary"));
    let mut out = BTreeMap::new();
    for line in body.lines().map(str::trim).filter(|l| l.starts_with('\'')) {
        let key = line[1..].split('\'').next().expect("a key").to_string();
        let value = line.split_once("': '").map(|(_, v)| v.trim_end_matches(',').trim_end_matches('\'').to_string()).unwrap_or_else(|| panic!("no text for {key}"));
        assert!(out.insert(key.clone(), value).is_none(), "{name} has `{key}` twice");
    }
    out
}

/// P12.3: the desk's lists are updated in place. A full `render(list, every card)` on the 5 s
/// refresh throws away an operator's typed address, the focus and the open panels.
#[test]
fn mcr_lists_are_reconciled_not_rebuilt_every_refresh() {
    let assets = all_assets();
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    for old in [
        "render('review-cards', withDayHeadings",
        "render('queue-cards', cards)",
        "render('completed-body', jobs.map(completedRow))",
    ] {
        assert!(!mcr.contains(old), "mcr.js rebuilds a whole list again: {old}");
    }
    for new in [
        "syncKeyedList(reviewList,",
        "syncKeyedList(queueList,",
        "syncKeyedList(completedList,",
        "carryControls(",
    ] {
        assert!(mcr.contains(new), "mcr.js no longer reconciles its lists: {new}");
    }

    // P19.10: focus survives a redraw. One helper in desk.js, by a stable address (row key, then
    // the control's name), that never takes the focus back from where the operator put it.
    let desk = assets.get("static/desk.js").expect("desk.js shipped");
    for export in ["export function focusAddress(container)", "export function restoreFocus(container, addr)", "export function keepFocus(container, redraw)"] {
        assert!(desk.contains(export), "desk.js lacks {export}");
    }
    let restore = function_body(desk, "restoreFocus");
    for needle in [
        "if (now && now !== document.body && now.isConnected) return;",
        "const next = rowIn(row || container, key);",
        "target = named(row, (c) => c.closest(ROWS) === row) || headOf(row);",
        "const next = addr.keys.slice(at + 1).find((k) => rows.has(k)) ?? addr.keys.slice(0, Math.max(0, at)).reverse().find((k) => rows.has(k));",
    ] {
        assert!(restore.contains(needle), "restoreFocus lacks {needle}:\n{restore}");
    }
    assert!(desk.contains("const ROWS = '[data-key], [data-job]';") && desk.contains("const controlName = (c) => c.dataset.act ||"), "no stable focus address");
    // Never "the first match": a name that two controls share is refused (focus to the head, or nowhere).
    assert!(
        restore.contains("const hits = [...scope.querySelectorAll(CONTROLS)].filter((c) => own(c) && controlName(c) === addr.act);")
            && restore.contains("return hits.length === 1 && usable(hits[0]) ? hits[0] : null;"),
        "restoreFocus can put the focus on another row's control with the same words:\n{restore}"
    );
    // Every row a redraw can rebuild carries its key: late rows, offers and skipped links in the
    // rail; the list line's and the open mail's «Απόρριψη» have names of their own.
    assert!(function_body(mcr, "lateRow").contains("'data-job': String(job.id)"), "a late row has no focus address");
    let inbox_src = assets.get("static/inbox.js").expect("inbox.js shipped");
    assert!(function_body(inbox_src, "offerCard").contains("'data-key': `offer:${j.id}:${o.url}`"), "an offer card has no focus address");
    assert!(function_body(inbox_src, "skipCard").contains("'data-key': `skip:${l.url}`"), "a skipped link has no focus address");
    // P19.4: the slot is the one place of «Απόρριψη» (the open mail's body has none), so each of
    // its controls has one name: the word, «⋯», «Επαναφορά», and every line of a menu.
    for (control, name) in [("rejectButton", "'data-act': 'reject'"), ("moreButton", "'data-act': 'more'"), ("restoreButton", "'data-act': 'restore'")] {
        assert!(function_body(inbox_src, control).contains(name), "a control of the slot has no name of its own: {name}");
    }
    assert!(!inbox_src.contains("archiveNode("), "the open mail's body has a second «Απόρριψη»");
    assert!(function_body(desk, "openMenu").contains("'data-act': `menu-${line.act}`"), "a menu line has no focus address");
    // Its places: the pager, the quick buttons, a video card, the rail, the keyed lists of the
    // other tabs (queue, review after an action, completed) and the queue's live replace.
    assert!(function_body(desk, "pager").contains("keepFocus(host, () => render(targetId,"), "the pager drops the focus");
    let inbox = assets.get("static/inbox.js").expect("inbox.js shipped");
    let head = function_body(inbox, "paintHead");
    assert!(head.contains("keepFocus(c.card, () => c.quick.replaceChildren(...quickButtons(e)));"), "the quick buttons drop the focus");
    let quick_sig = head.split("const quickSig = ").nth(1).and_then(|s| s.split(";\n").next()).expect("a quick-button signature");
    assert!(!quick_sig.contains("e.jobs"), "the quick buttons are rebuilt on a video's progress: {quick_sig}");
    let job = function_body(inbox, "paintJob");
    assert!(job.contains("keepFocus(card, () => reconcile(card, parts));") && !job.contains("hadFocus"), "a video card keeps only its name's focus");
    // P19.3: a card's live receipt is drawn in its place, under the same focus keeper.
    assert!(function_body(inbox, "paintRail").contains("keepFocus(rail, () => reconcile(rail, withReceipts(nodes)));"), "the rail drops the focus");
    let sync = function_body(mcr, "syncKeyedList");
    assert!(sync.contains("const focused = focusAddress(host);") && sync.contains("restoreFocus(host, focused);"), "the keyed lists drop a focused button");
    assert!(sync.contains("(prev.sig === s || underPress(prev.node))"), "a card is rebuilt under a pressed pointer");
    let live = function_body(mcr, "onLiveMessage");
    assert!(
        live.contains("if (underPress(entry.node)) return;") && live.contains("keepFocus(entry.node.parentNode, () => entry.node.replaceWith(node));"),
        "the live replace loses a press or the focus:\n{live}"
    );
    for card in ["activeCard", "deliveredCard"] {
        assert!(function_body(mcr, card).contains("'data-job': String(job.id)"), "{card} has no focus address");
    }
}

/// P12.1: one vocabulary. Every status the server sends has its words, its colour family and a
/// mark in `status.js`, and every colour family has its badge, tag and legend colour. Approval is
/// violet everywhere (it was amber on the badges, violet in the rail), a cancelled job no longer
/// shares the waiting colour, and no page keeps a status table of its own (/user's `statusClass`
/// listed statuses that do not exist, so RUNNING was grey there).
#[test]
fn every_status_has_one_word_one_colour_and_a_mark_in_status_js() {
    let assets = all_assets();
    let js = assets.get("static/status.js").expect("status.js shipped");
    let css = format!(
        "{}\n{}",
        assets.get("static/app.css").expect("app.css shipped"),
        assets.get("static/status.css").expect("status.css shipped")
    );
    // P12.7: the tones are in status.js (`NAME: 'tone',`), the words in text.el.js
    // (`status.NAME.label|short|phrase|user`, `tone.<tone>`).
    let words = desk_dictionary(&assets);
    let tones = js
        .split("export const TONES = {")
        .nth(1)
        .and_then(|s| s.split("};").next())
        .expect("status.js has a TONES table");
    let statuses = js
        .split("export const STATUS_TONE = {")
        .nth(1)
        .and_then(|s| s.split("};").next())
        .expect("status.js has a STATUS_TONE table");
    let tone_of = |name: &str| -> String {
        let head = format!("{name}: '");
        statuses
            .lines()
            .find_map(|l| l.trim_start().strip_prefix(head.as_str()))
            .and_then(|s| s.split('\'').next())
            .unwrap_or_else(|| panic!("status.js has no tone for {name}"))
            .to_string()
    };

    for status in JobStatus::ALL {
        let name = status.as_str();
        for key in ["label", "short", "phrase", "user"] {
            let k = format!("status.{name}.{key}");
            assert!(words.get(&k).is_some_and(|w| !w.is_empty()), "{name} has no `{key}` text (`{k}`)");
        }
        let tone = tone_of(name);
        let mark = tones
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{tone}: {{")))
            .and_then(|l| l.split("mark: '").nth(1))
            .and_then(|s| s.split('\'').next())
            .unwrap_or("");
        assert!(!mark.is_empty(), "tone {tone} ({name}) has no mark beside its colour");
        assert!(words.contains_key(&format!("tone.{tone}")), "tone {tone} has no legend word");
        for selector in [format!(".badge.{tone} "), format!(".tag.{tone} "), format!(".legend i.{tone} ")] {
            assert!(css.contains(&selector), "tone {tone} ({name}) has no `{selector}` colour rule");
        }
    }
    assert_eq!(tone_of("AWAITING_APPROVAL"), "approval", "approval is not its own (violet) colour");
    assert_ne!(tone_of("CANCELLED"), tone_of("PENDING"), "a cancelled job looks like a waiting one");
    assert!(css.contains(".badge.approval") && css.contains("var(--busy)"), "the approval badge is not violet");

    // Everyone reads the one table; nobody keeps a status table of their own.
    for module in ["desk.js", "inbox.js", "approval.js", "mcr.js", "user.js"] {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        assert!(src.contains("/static/status.js?v="), "{module} does not read status.js");
        let code: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
        for own in [
            "statusClass(",
            "STATUS_TEXT",
            "function statusBadge",
            "function tone(",
            "case 'CANCELLED': return",
            "'Για έγκριση'",
        ] {
            assert!(!code.contains(own), "{module} keeps its own status words or colours: {own}");
        }
    }
    for page in ["mcr.html", "user.html"] {
        let html = assets.get(page).unwrap_or_else(|| panic!("{page} shipped"));
        let app = html.find("/static/app.css?v=").expect("links app.css");
        let status = html.find("/static/status.css?v=").unwrap_or_else(|| panic!("{page} does not link status.css"));
        assert!(app < status, "{page} links status.css before app.css, so app.css would win");
    }
}

/// P15.5: a photo link the worker closed (CANCELLED with IS_PHOTO) has its own calm tone, mark
/// and words; every badge, tag and segment colour of a job goes through status.js's one override;
/// and it never counts as needing a person.
#[test]
fn a_photo_job_has_its_own_calm_tone_and_never_needs_a_person() {
    use omni_broadcast::errors::ErrorCode;
    let assets = all_assets();
    let js = assets.get("static/status.js").expect("status.js shipped");
    let css = format!("{}\n{}", assets["static/app.css"], assets["static/status.css"]);
    let words = desk_dictionary(&assets);

    // The override, keyed on the code the worker writes.
    assert_eq!(ErrorCode::IsPhoto.as_str(), "IS_PHOTO");
    assert!(
        function_body(js, "isPhoto").contains("job.status === 'CANCELLED' && job.error_code === 'IS_PHOTO'"),
        "status.js does not recognise a photo by CANCELLED + IS_PHOTO"
    );
    assert!(function_body(js, "jobInfo").contains("isPhoto(job) ? PHOTO : statusInfo(job && job.status)"));
    assert!(js.contains("const PHOTO = row('PHOTO', 'photo');"));
    for f in ["tone", "statusBadge", "statusTag"] {
        let body = function_body(js, f);
        assert!(body.contains("jobInfo(job)"), "{f} does not go through jobInfo");
        assert!(!body.contains("statusInfo("), "{f} reads the bare status and misses the photo");
    }

    // Its own mark, words and colour.
    let tones = js.split("export const TONES = {").nth(1).and_then(|s| s.split("};").next()).unwrap();
    assert!(tones.lines().any(|l| l.trim() == "photo: { mark: '▣' },"), "no photo mark");
    assert_eq!(words["status.PHOTO.label"], "Φωτογραφία");
    assert_eq!(words["status.PHOTO.phrase"], "φωτογραφία, όχι βίντεο");
    for key in ["short", "user"] {
        assert!(words.get(&format!("status.PHOTO.{key}")).is_some_and(|w| w.contains("ωτογραφία")), "{key}");
    }
    assert_eq!(words["tone.photo"], "φωτογραφία");
    assert!(words.contains_key("mail.sum.photo.one") && words.contains_key("mail.sum.photo.other"));
    for selector in [".badge.photo ", ".tag.photo ", ".seg.photo ", ".dot.photo ", ".legend i.photo "] {
        assert!(css.contains(selector), "no `{selector}` colour rule");
    }
    let photo = css_var(&css, "photo");
    for other in ["ok", "warn", "bad", "info", "busy", "text-dim"] {
        assert_ne!(photo.to_ascii_lowercase(), css_var(&css, other).to_ascii_lowercase(), "photo looks like --{other}");
    }
    assert!(contrast(&photo, "#0a1a24") >= 4.5, "the photo tag's mark is not readable");
    assert!(contrast(&photo, &css_var(&css, "bg")) >= 4.5, "the photo badge's word is not readable");

    // Not a person's work: CANCELLED is outside every «needs you» set.
    assert!(!function_body(js, "needsAttention").contains("CANCELLED"));
    let worklist = &assets["static/worklist.js"];
    let needs_you = worklist.split("const NEEDS_YOU = [").nth(1).and_then(|s| s.split("];").next()).unwrap();
    assert!(!needs_you.contains("CANCELLED"), "{needs_you}");
    assert!(!assets["static/desk.js"].contains("'MANUAL_DOWNLOAD', 'FAILED', 'CANCELLED'"));

    // The Email tab's rail, summary and card line read the job's row, not the bare status.
    let inbox = &assets["static/inbox.js"];
    let code: String = inbox.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    assert!(!code.contains("statusInfo("), "inbox.js reads a bare status and misses the photo");
    assert!(code.contains("return jobInfo(j).phrase;"));
    assert!(code.contains("left = [jobInfo(j).label];"));
    assert!(code.contains("off: 0, photo: 0, ingested: 0 };") && code.contains("part('photo', 'mail.sum.photo')"));
}

/// P12.2: the review tab is a work list grouped by what the operator has to do. «Για έγκριση»
/// first (the approval section), then cookies, no video, manual download, other; a job that will
/// retry by itself is not in it; one sentence why, one primary action, the rest folded, and the
/// code and the tool's own words only under «Τεχνικές λεπτομέρειες».
#[test]
fn the_review_tab_is_a_work_list_grouped_by_what_to_do() {
    use omni_broadcast::errors::ErrorCode;
    let assets = all_assets();
    let wl = assets.get("static/worklist.js").expect("worklist.js shipped");
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    let page = assets.get("mcr.html").expect("mcr.html shipped");

    // The groups, in order, after the approval section; their names in the dictionary (P12.7).
    let words = desk_dictionary(&assets);
    let groups = wl.split("export const GROUPS = [").nth(1).and_then(|s| s.split("];").next()).expect("GROUPS");
    let agreed = [
        ("long", "Μεγάλα βίντεο: ολόκληρο ή κομμάτι;"),
        ("cookies", "Χρειάζεται σύνδεση (cookies)"),
        ("novideo", "Δεν βρέθηκε βίντεο"),
        ("manual", "Χειροκίνητη λήψη"),
        ("other", "Άλλο"),
    ];
    let order = agreed.map(|(key, label)| {
        assert_eq!(words.get(&format!("work.group.{key}")).map(String::as_str), Some(label), "group {key} is not «{label}»");
        groups.find(&format!("key: '{key}'")).unwrap_or_else(|| panic!("no group {key}"))
    });
    assert!(order.windows(2).all(|w| w[0] < w[1]), "the groups are not in the agreed order");
    let review = page.find("id=\"tab-review\"").expect("review tab");
    let approval = page[review..].find("id=\"approval-section\"").expect("approval section in the review tab");
    let cards = page[review..].find("id=\"review-cards\"").expect("review cards");
    assert!(approval < cards, "«Για έγκριση» is not the first group");

    // Only what waits for a person; never a job that retries by itself.
    let needs = wl.split("const NEEDS_YOU = [").nth(1).and_then(|s| s.split("];").next()).expect("NEEDS_YOU");
    for status in ["'REQUIRES_REVIEW'", "'MANUAL_DOWNLOAD'", "'FAILED'"] {
        assert!(needs.contains(status), "{status} is missing from the work list");
    }
    for status in ["PENDING", "RUNNING", "AWAITING_APPROVAL", "COMPLETED", "CANCELLED"] {
        assert!(!needs.contains(status), "{status} would be in the work list");
    }
    // Every code the groups name is a real one (a typo would silently land in «Άλλο»).
    for list in ["LONG_CODES", "COOKIE_CODES", "NO_VIDEO_CODES", "MANUAL_CODES"] {
        let body = wl.split(&format!("const {list} = [")).nth(1).and_then(|s| s.split("];").next()).expect(list);
        for code in body.split(',').map(|c| c.trim().trim_matches('\'')).filter(|c| !c.is_empty()) {
            assert!(ErrorCode::from_code(code).is_some(), "{list} names {code}, which is not an error code");
        }
    }
    // P23.5: a robot check in the page's place: another link is the way on.
    let no_video = wl.split("const NO_VIDEO_CODES = [").nth(1).and_then(|s| s.split("];").next()).unwrap();
    assert!(no_video.contains("'SITE_CHECK'"), "SITE_CHECK would land in «Άλλο»");
    // The state decides before the code: a file-locker link is a manual download.
    let group_of = wl.split("export function groupOf").nth(1).and_then(|s| s.split("\n}").next()).expect("groupOf");
    let state = group_of.find("job.status === 'MANUAL_DOWNLOAD'").expect("groupOf does not look at the state");
    assert!(state < group_of.find("includes(code)").unwrap(), "groupOf reads the code before the state");
    // A job in the list never says it is being retried.
    let why = wl.split("export function whyText").nth(1).and_then(|s| s.split("\n}").next()).expect("whyText");
    assert!(
        why.contains("EL['server.retrying']") && why.contains("t('work.why.stopped')") && words["server.retrying"] == "αυτόματη επανάληψη",
        "a stopped job can say it retries by itself"
    );

    // mcr.js: the list is grouped, still reconciled in place (P12.3), with the panels kept open.
    assert!(mcr.contains("const jobs = inGroupOrder(visible('review', data.jobs || []));"), "the review list is not grouped");
    assert!(mcr.contains("heading: (job) => groupLabel(groupOf(job)) || null"), "the headings are not the groups");
    assert!(!mcr.contains("dayHeading"), "the review list is still grouped by date");
    let card = mcr.split("function reviewCard(job)").nth(1).and_then(|s| s.split("\n}\n").next()).expect("reviewCard");
    assert!(card.contains("whyText(job)") && !card.contains("job.hint"), "the card does not use the one why-sentence");
    assert!(card.contains("primaryOf(job)"), "the card has no primary action");
    // P19.6: the card's actions are the one builder's (its primary is the next step), and
    // «Περισσότερα» is the shared «Περισσότερα ▾» menu, no longer a `<details>` of its own.
    assert!(
        card.contains("const actions = jobActions(job, {") && card.contains("ctx: 'review',") && card.contains("    primary,\n"),
        "the review card does not draw its actions with jobActions and its primary:\n{card}"
    );
    assert!(!card.contains("t('review.more')") && !card.contains("'wl-more'") && words["action.more"] == "Περισσότερα", "the review card keeps a «Περισσότερα» of its own");
    assert_eq!(words["card.tech"], "Τεχνικές λεπτομέρειες");
    let tech = card
        .split("keptDetails(techOpen, job.id, 'tech', t('card.tech'),")
        .nth(1)
        .and_then(|s| s.split("    : null;").next())
        .expect("no «Τεχνικές λεπτομέρειες» that stays open on the card");
    for (shown, field) in [("t('card.code'", "job.error_code"), ("t('card.cause'", "job.error_message")] {
        assert!(tech.contains(shown) && tech.contains(field), "«Τεχνικές λεπτομέρειες» no longer shows {shown}");
        assert_eq!(card.matches(shown).count(), 1, "{shown} is shown outside «Τεχνικές λεπτομέρειες»");
    }

    // Every button a hint names by «…» is on the review card or in its «Περισσότερα ▾» (P19.6): the
    // words of the card and its history panel, plus the label of every action GATES offers on the
    // review tab (`review:` other than `never`), whatever removed_at says (the hidden ones shown).
    let history = mcr.split("function historyPanel(job)").nth(1).and_then(|s| s.split("\n}\n").next()).expect("historyPanel");
    let desk = &assets["static/desk.js"];
    let menu_words = desk.split("const ACT_WORDS = {").nth(1).and_then(|s| s.split("\n};").next()).expect("ACT_WORDS");
    let label_key = |act: &str| -> String {
        match act {
            "finish" => "action.done".into(),
            "restore" => "action.restore".into(),
            "cut" => "action.cut".into(),
            "preview" => "action.preview".into(),
            "other-link" => "mail.other_link".into(),
            _ => {
                let key = if act.contains('-') { format!("'{act}': ") } else { format!("{act}: ") };
                let line = menu_words.lines().find(|l| l.trim_start().starts_with(&key)).unwrap_or_else(|| panic!("no words for {act}"));
                line.split("t('").nth(1).and_then(|s| s.split('\'').next()).unwrap().to_string()
            }
        }
    };
    let mut panel = format!("{history}\n{card}");
    for act in ["retry", "cut", "preview", "finish", "other-link", "rename", "redownload", "undo-done", "undo-ingest", "history", "archive", "cancel", "remove", "restore"] {
        if gate(desk, act, "review") != "never" {
            panel.push_str(&format!("\nt('{}')", label_key(act)));
        }
    }
    // The review card passes the hooks its gates need.
    assert!(card.contains("history: () => history.toggle(),") && card.contains("rename: renameJob,"), "the review card's menu has no «Ιστορικό» / «Μετονομασία…»");
    // The words the card, its history panel and its actions show: the texts of the keys they look up.
    let shown: Vec<&str> = panel
        .split("t('")
        .skip(1)
        .filter_map(|s| s.split('\'').next())
        .filter_map(|key| words.get(key).map(String::as_str))
        .collect();
    let quoted = |text: &str| -> Vec<String> {
        text.split('«').skip(1).filter_map(|s| s.split('»').next()).map(str::to_string).collect()
    };
    let mut hints: Vec<String> = ErrorCode::ALL.iter().map(|c| c.hint_el().to_string()).collect();
    hints.push(omni_broadcast::errors::exhausted_hint_el(3));
    hints.push(omni_broadcast::errors::LIVE_STREAM_EXHAUSTED_EL.to_string());
    hints.extend(["work.why.locker", "work.why.stopped"].map(|k| words[k].clone()));
    for hint in &hints {
        for name in quoted(hint) {
            if name.starts_with('-') {
                continue; // an example of a link's tail, not a button
            }
            assert!(shown.iter().any(|w| w.contains(name.as_str())), "a hint names «{name}», which the review card does not have:\n{hint}");
        }
    }
}

/// P19.6: the predicate desk.js's `GATES` gives action `act` on tab `ctx` (`mail`, `queue`, `review`,
/// `completed`), as its source text: `GATES[act][ctx]`.
fn gate(desk: &str, act: &str, ctx: &str) -> String {
    let table = desk.split("const GATES = {").nth(1).and_then(|s| s.split("\n};").next()).expect("GATES");
    let key = if act.contains('-') { format!("\n  '{act}': {{\n") } else { format!("\n  {act}: {{\n") };
    let block = table.split(key.as_str()).nth(1).and_then(|s| s.split("\n  },").next()).unwrap_or_else(|| panic!("GATES has no {act}"));
    block
        .lines()
        .find_map(|l| l.trim().strip_prefix(&format!("{ctx}: ")).map(|p| p.trim_end_matches(',').to_string()))
        .unwrap_or_else(|| panic!("GATES.{act} has no {ctx}"))
}

/// The body of `function name(` in `src`, up to the next top-level `}`.
fn function_body<'a>(src: &'a str, name: &str) -> &'a str {
    src.split(&format!("function {name}(")).nth(1).and_then(|s| s.split("\n}\n").next()).unwrap_or_else(|| panic!("no function {name}"))
}

/// P12.4: no native dialogs on the desk and /user. What can be taken back acts at once with
/// «Αναίρεση» for 8 s; what puts a video on air or closes a job for good asks in the page's own
/// dialog (focus trap, Escape, focus return); «Λάθος βίντεο» is the same dialog wherever it is;
/// every action of an Email-tab card shows without selecting the card first.
#[test]
fn the_desk_uses_no_native_dialogs() {
    let assets = all_assets();
    let code = |module: &str| -> String {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    // A call of the browser's own, not `confirmDialog(` or `x.confirm(`-like names of ours.
    let calls = |src: &str, name: &str| -> bool {
        let needle = format!("{name}(");
        src.match_indices(needle.as_str()).any(|(i, _)| {
            let before = src[..i].chars().next_back();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    };
    let desk_modules = [
        "app.js", "desk.js", "mcr.js", "inbox.js", "approval.js", "notify.js", "user.js",
        "status.js", "worklist.js", "undo.js", "dialog.js", "toast.js", "keys.js", "sound.js", "board.js", "player.js", "timecode.js",
    ];
    for module in desk_modules {
        let src = code(module);
        for native in ["confirm", "prompt", "alert"] {
            assert!(!calls(&src, native), "{module} still calls the browser's {native}()");
        }
    }

    // Reversible: at once, with «Αναίρεση» for 8 seconds.
    let undo = code("undo.js");
    let words = desk_dictionary(&assets);
    assert!(
        undo.contains("export const UNDO_MS = 8000;") && undo.contains("t('undo.button')") && words["undo.button"] == "Αναίρεση",
        "no 8 s «Αναίρεση»"
    );
    let desk = code("desk.js");
    // P18.12: a removal is sent at once (a running tool stops now) and «Αναίρεση» restores it.
    assert!(function_body(&desk, "removeJob").contains("undoToast("), "removing a job is not undoable");
    assert!(function_body(&desk, "cancelJob").contains("undoToast("), "a desk cancel has no «Αναίρεση»");
    let mcr = code("mcr.js");
    for (what, call) in [("clear-finished", "'/api/jobs/clear-finished'"), ("hide-old", "'/api/jobs/review/hide-old'")] {
        let at = mcr.find(call).unwrap_or_else(|| panic!("mcr.js no longer calls {what}"));
        let before = &mcr[..at];
        let defer = before.rfind("deferAction({").unwrap_or(0);
        assert!(defer > 0 && before[defer..].matches("addEventListener").count() == 0, "{what} is not sent through deferAction");
    }
    assert!(function_body(&code("user.js"), "cancelJob").contains("deferAction({"), "a journalist's cancel has no «Αναίρεση»");
    // What is waiting to be sent is already gone from every list.
    for needle in ["visible('live',", "visible('review',", "visible('late',", "visible('completed',"] {
        assert!(mcr.contains(needle), "mcr.js does not hide what waits for its «Αναίρεση»: {needle}");
    }
    assert!(code("inbox.js").contains("d.jobs = visible('email',"), "the Email tab shows a job being removed");

    // On air or closed for good: the page's dialog.
    // «Ολοκληρώθηκε» asks only when it puts a video into Dalet by hand (no undo, P18.17).
    for name in ["finishJob", "redownloadJob"] {
        assert!(function_body(&desk, name).contains("await confirmDialog({"), "{name} does not ask in the dialog");
    }
    assert!(function_body(&desk, "finishJob").contains("finishKind(job) === 'manual_delivery' && !(await confirmDialog({"));
    assert!(function_body(&desk, "finishJob").contains("undoToast("), "closing a job has no «Αναίρεση»");

    // P19.3: every desk action with a row or card answers in its place. The anchor goes from the
    // pressed control's row through every caller to undoToast; a batch passes none (the strip).
    assert!(desk.contains("export function rowOf(node) {") && function_body(&desk, "rowOf").contains("return node && node.closest ? node.closest(ROWS) : null;"), "no anchor for an action");
    for name in ["removeJob", "cancelJob", "finishJob", "archiveJob", "ingestJob"] {
        assert!(desk.contains(&format!("export async function {name}(job, after, anchor = null) {{")), "{name} takes no anchor");
        assert!(function_body(&desk, name).contains("{ anchor });"), "{name} does not answer in its card");
    }
    // P19.6: every card button and menu line of a video acts through the one builder, which takes the
    // anchor from the pressed control (a menu line: its «Περισσότερα ▾», in the card).
    let builder = function_body(&desk, "jobActions");
    assert!(builder.contains("const anchor = rowOf(node);") && builder.contains("await fn(now, anchor);"), "the card's actions do not pass their card:\n{builder}");
    assert!(builder.contains("onClick: (ev) => perform(act, ev.currentTarget, RUN[act]),") && builder.contains("run: (b) => perform(act, b, RUN[act])"), "a card button or menu line does not pass its control");
    for call in ["finishJob(j, after, anchor)", "ingestJob(j, after, anchor)", "archiveJob(j, after, anchor)", "cancelJob(j, after, anchor)", "removeJob(j, after, anchor)"] {
        assert!(builder.contains(call), "the card does not pass its card: {call}");
    }
    // «Ολοκληρώθηκε» of a video put into Dalet by hand keeps its question and has no «Αναίρεση».
    let finish = function_body(&desk, "finishJob");
    let manual = finish.find("if (r?.kind !== 'closed') {\n    toast(t('desk.markdone.done', { name }), 'ok');\n    return;\n  }").expect("the manual delivery has an undo");
    assert!(manual < finish.find("undoToast(").unwrap(), "the manual delivery reaches the undo");
    let inbox = code("inbox.js");
    for (name, tail) in [("archiveMail", "}, answerAt(row));"), ("archiveDoneMail", "}, answerAt(row));"), ("ingestMail", "}, answerAt(row));")] {
        assert!(function_body(&inbox, name).contains(tail), "{name} does not answer in its row");
    }
    let answer = function_body(&inbox, "answerAt");
    assert!(answer.contains("anchor: c ? c.card : null") && answer.contains("c.entry.subject"), "a mail answers away from its row:\n{answer}");
    assert!(!function_body(&inbox, "cleanList").contains("answerAt("), "«Καθαρισμός λίστας» is a batch: it answers in the strip");
    // The four places draw a video's actions with the builder, never with their own buttons.
    assert!(function_body(&inbox, "moreNode").contains("jobActions(j, {"), "the Email tab's card has buttons of its own");
    for card in ["activeCard", "deliveredCard", "reviewCard", "completedRow"] {
        assert!(function_body(&mcr, card).contains("jobActions(job, {"), "{card} has buttons of its own");
    }
    for own in ["deskRemove", "deskCancel", "rowOf(ev.currentTarget)"] {
        assert!(!mcr.contains(own), "mcr.js acts on a job outside the builder: {own}");
    }
    // The receipt is a status line; the clock pauses on the pointer, the focus and a hidden tab;
    // `undoLast()` is there for the Z key (P19.8).
    let receipt = function_body(&undo, "toReceipt");
    assert!(receipt.contains("el('div', { class: 'row-receipt', role: 'status',"), "the receipt is not a status line");
    let holds = function_body(&undo, "watchHolds");
    for needle in [
        "node.addEventListener('pointerenter', () => pause(line, 'pointer'));",
        "node.addEventListener('pointerleave', () => resume(line, 'pointer'));",
        "node.addEventListener('focusin', () => pause(line, 'focus'));",
        "node.addEventListener('focusout', (ev) => { if (!node.contains(ev.relatedTarget)) resume(line, 'focus'); });",
    ] {
        assert!(holds.contains(needle), "the 8 s do not pause: {needle}");
    }
    assert!(receipt.contains("watchHolds(line, node);") && function_body(&undo, "toStrip").contains("watchHolds(line, node);"), "an answer does not pause");
    assert!(
        undo.contains("document.addEventListener('visibilitychange', () => {")
            && undo.contains("if (document.hidden) pause(line, 'hidden');\n    else resume(line, 'hidden');"),
        "a hidden tab does not stop the clock"
    );
    let start = function_body(&undo, "start");
    assert!(start.contains("if (!line.settled && !line.timer && !line.holds.size) {") && start.contains("setTimeout(() => expire(line), line.left);"), "the clock runs while held:\n{start}");
    let pause = function_body(&undo, "pause");
    assert!(pause.contains("line.left = remaining(line);\n  clearTimeout(line.timer);"), "a pause does not keep what is left:\n{pause}");
    assert!(undo.contains("export function undoLast() {") && function_body(&undo, "undoLast").contains("const line = lines[lines.length - 1];\n  return line ? undo(line) : false;"), "no undoLast() for the newest answer");
    assert!(function_body(&desk, "wrongVideoJob").contains("await confirmWrongVideo("), "«Λάθος βίντεο» (delivered) does not ask");
    let approval = code("approval.js");
    assert!(
        approval.contains("await confirmDialog({") && approval.contains("confirm: t('approval.approve')") && words["approval.approve"] == "Κατέβασμα",
        "approve does not ask in the dialog"
    );
    assert_eq!(approval.matches("await confirmWrongVideo(").count(), 2, "«Λάθος βίντεο» and «Επόμενη επιλογή» do not ask like the delivered card");
    let dialog = code("dialog.js");
    for (what, needle) in [
        ("Escape closes", "ev.key === 'Escape'"),
        ("Tab stays inside", "ev.key === 'Tab'"),
        ("the page behind is inert", "node.inert = true"),
        ("focus goes back", "opener.focus()"),
        ("focus starts on «Άκυρο»", "no.focus();"),
    ] {
        assert!(dialog.contains(needle), "the dialog lost: {what}");
    }

    // Rename is a field on the card with a live preview, from the server's own keyword and
    // file-name rules (P12.11: the slug preview, read as a rename).
    let rename = function_body(&desk, "renameForm");
    assert!(rename.contains("slugPreview({ index: job.index_str, journalist: job.journalist, keyword: input.value, for: 'rename' })"), "the rename field has no live preview");
    assert!(rename.contains("ev.key === 'Escape'") && rename.contains("ev.key === 'Enter'"), "the rename field lacks Enter/Escape");

    // Owner decision 7 (P19.6, replaces "every action always visible on the card"): the next step and
    // «Ολοκληρώθηκε» are on an Email-tab card without selecting it, and «Περισσότερα ▾» is a real
    // button (the menu helper) that opens on an unselected card: a press in it never selects the card.
    let more = function_body(&code("inbox.js"), "moreNode").to_string();
    let actions = more.split("const actions = jobActions(j, {").nth(1).and_then(|s| s.split("});").next()).expect("moreNode draws the builder's actions");
    assert!(!actions.contains("sel") && !more.contains("if (sel) box.append(actions)") && more.contains("if (actions) box.append(actions);"), "an Email-tab card hides its actions until selected:\n{more}");
    for gate in ["sel ||", "sel &&", "else if (sel)"] {
        assert!(!more.contains(gate), "an Email-tab card still hides actions until selected: {gate}");
    }
    assert!(builder.contains("let first = null;\n  if (next === 'cut') first = button('cut',") && builder.contains("end.push(button('finish', 'btn', t('action.done'), finishTitle(job)))"), "the next step or «Ολοκληρώθηκε» is not on the card:\n{builder}");
    // P19.9: a wrap with only the rail's helpers in its menu is there only while the rail is narrow.
    assert!(
        builder.contains("end.push(el('div', { class: moreActs(job, opts).length ? 'menu-wrap' : 'menu-wrap narrow-only' }, menuButton("),
        "«Περισσότερα ▾» is not the menu helper's button"
    );
    assert!(function_body(&code("inbox.js"), "jobCard").contains("if (ev.target.closest('button, input, a, summary, details, .menu, .held-view')) return;"), "a press in a card's menu selects the card");
}

/// P19.3: the answer where the click was. The acted row becomes a one-line receipt (`.row-receipt`,
/// a status line with ✓, the words, «Αναίρεση» and a bar that shrinks over the 8 s; with less
/// motion no bar, no fold, the seconds in words hidden from screen readers). The lists keep it in
/// the row's place across their refreshes, even once the server no longer lists the row; another
/// filter, search, page or tab, a folded day or a closed mail sends its «Αναίρεση» on to the strip
/// (bottom centre, right after the tab strip; it stacks the newest three lines, older ones keep
/// their own time hidden). Nothing but its own time or its «Αναίρεση» ends an answer (a deferred
/// request also goes after 30 s of pause). The timer and «Αναίρεση» never both run; «Αναίρεση» puts
/// the row back with the focus on its head, or, when it failed, the receipt without its button; the
/// focus goes to «Αναίρεση» only from the keyboard. An opened mail closes before its row answers.
/// Negative controls: drop the pointer pause in `watchHolds` → fails; drop `{ anchor }` from
/// removeJob → fails (the_desk_uses_no_native_dialogs); a move to the strip that expires the line
/// there → fails.
#[test]
fn an_action_answers_where_the_click_was() {
    let assets = all_assets();
    let code = |module: &str| -> String {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let undo = code("undo.js");
    let inbox = code("inbox.js");
    let mcr = code("mcr.js");
    let words = desk_dictionary(&assets);

    // The look, from the approved mock-up, and less motion.
    let css = assets.get("static/app.css").expect("app.css shipped");
    for rule in [".row-receipt {", ".row-receipt::before {", ".row-receipt .rc-text {", ".row-receipt.rc-fold {", ".rc-bar {", ".rc-secs {"] {
        assert!(css.contains(rule), "app.css lacks {rule}");
    }
    let receipt_rule = css.split(".row-receipt {").nth(1).and_then(|s| s.split('}').next()).unwrap();
    assert!(receipt_rule.contains("min-height: 38px;") && receipt_rule.contains("background: var(--panel);"), "the receipt is not a compact row:\n{receipt_rule}");
    // The bar's 8 s are UNDO_MS's.
    assert!(undo.contains("export const UNDO_MS = 8000;") && css.contains(".rc-bar.rc-run i { transform: scaleX(0); transition: transform calc(var(--p, 1) * 8s) linear; }"), "the bar does not shrink over the 8 s");
    let reduced = css.split("@media (prefers-reduced-motion: reduce) {\n  .row-receipt").nth(1).and_then(|s| s.split("\n}").next()).expect("no reduced-motion rule for the receipt");
    assert!(reduced.contains("{ transition: none; }") && reduced.contains(".rc-bar { display: none; }") && reduced.contains(".rc-secs { display: inline; }"), "less motion still animates the receipt:\n{reduced}");
    let expire = function_body(&undo, "expire");
    let fold = function_body(&undo, "foldAway");
    assert!(expire.contains("foldAway(line);") && fold.contains("if (line.mode === 'receipt' && node.isConnected && !lessMotion.matches) {"), "the fold ignores less motion:\n{fold}");
    // No announcement loop: the countdown and the bar are hidden from screen readers; one polite region.
    assert!(undo.contains("secs: el('span', { class: 'rc-secs', 'aria-hidden': 'true' }),") && undo.contains("el('span', { class: 'rc-bar', 'aria-hidden': 'true' }, line.fill)"), "the countdown is announced");
    assert!(function_body(&undo, "strip").contains("el('div', { class: 'undo-host', role: 'status', 'aria-live': 'polite' })"));
    assert_eq!(words.get("undo.seconds").map(String::as_str), Some("{n}″"));
    assert_eq!(words.get("undo.named").map(String::as_str), Some("«{name}» · {text}"));
    assert!(undo.contains("const words = name ? t('undo.named', { name: shorten(name), text }) : text;"), "the subject is not shown");

    // In place when the row is on screen, the strip otherwise; the strip is one at a time, early in
    // the Tab order, bottom centre.
    let line = function_body(&undo, "undoLine");
    assert!(line.contains("const row = findRow(anchor);\n  if (row && onScreen(row)) toReceipt(line, row);\n  else toStrip(line);"), "no strip without an anchor:\n{line}");
    // Review round 1: nothing ends an answer before its own time but its «Αναίρεση». The strip shows
    // the newest line; the older ones keep running behind it and show again when it ends.
    // Negative control: a move to the strip (or a new answer) that expires the line there → fails.
    let to_strip = function_body(&undo, "toStrip");
    assert!(!to_strip.contains("expire(") && to_strip.contains("showNewest();"), "a new strip line ends the one there:\n{to_strip}");
    assert_eq!(
        undo.matches("expire(").count(),
        3,
        "something other than the clock (and the 30 s cap of a deferred request) ends an answer"
    );
    assert!(undo.contains("line.timer = setTimeout(() => expire(line), line.left);"));
    let newest = function_body(&undo, "showNewest");
    // Review round 2: up to three live lines stacked (newest nearest the bottom), a fourth runs on hidden
    // and takes a place when one ends. Negative control: show only the newest → fails.
    assert!(undo.contains("export const STRIP_LINES = 3;"), "the strip does not stack three lines");
    assert!(
        newest.contains("const shown = lines.filter((l) => l.mode === 'strip');")
            && newest.contains("const hide = i < shown.length - STRIP_LINES;")
            && newest.contains("if (at && at.nextElementSibling !== l.node) at.after(l.node);")
            && newest.contains("if (!hide) paint(l);"),
        "the strip does not show the newest three lines in order:\n{newest}"
    );
    assert!(assets["static/status.css"].split(".undo-host {").nth(1).unwrap().split('}').next().unwrap().contains("gap: 6px;"));
    assert!(function_body(&undo, "settle").contains("if (i >= 0) lines.splice(i, 1);\n  showNewest();"), "an ended strip line does not hand over to the next");
    assert!(assets["static/status.css"].contains(".toast.undo[hidden] { display: none; }"), "an older strip line still shows");

    // Follow-up 2: a deferred request (not sent yet) is held by a pause 30 s at most in all; an
    // answer whose request was sent may stay while pointed at or focused.
    assert!(undo.contains("export const HOLD_MAX_MS = 30000;"));
    let tick_body = function_body(&undo, "tick");
    assert!(tick_body.contains("if (line.deferred && !line.timer && heldFor(line) >= HOLD_MAX_MS) {\n      expire(line);"), "a deferred request can be held for ever:\n{tick_body}");
    assert!(function_body(&undo, "deferAction").contains("deferred: true,") && !function_body(&undo, "undoToast").contains("deferred"), "the cap is not for the deferred requests only");
    assert!(function_body(&undo, "pause").contains("if (line.heldAt === null) line.heldAt = Date.now();") && function_body(&undo, "start").contains("if (line.heldAt !== null) line.heldMs += Date.now() - line.heldAt;"), "the paused time is not summed");

    // Follow-up 3: a failed «Αναίρεση» (the undo answers `false`, its error shown as usual) does not
    // show the row as restored: the receipt comes back without its button, then the real state.
    let back_fn = function_body(&undo, "undo");
    assert!(back_fn.contains("if (ok === false) {\n        undoFailed(line);\n        return;\n      }"), "a failed undo shows the row restored:\n{back_fn}");
    let failed = function_body(&undo, "undoFailed");
    for needle in ["restoring.delete(key);", "line.button.remove();", "failedLines.add(line);", "anchor.replaceWith(node);", "failedLines.delete(line);\n    foldAway(line);"] {
        assert!(failed.contains(needle), "undoFailed lacks {needle}:\n{failed}");
    }
    assert!(function_body(&undo, "receiptLine").contains("[...failedLines].find((l) => l.key === k)"), "the lists drop a failed receipt");
    let desk = code("desk.js");
    for name in ["removeJob", "cancelJob", "finishJob", "archiveJob"] {
        assert!(function_body(&desk, name).contains("toast(e.message, 'bad');\n      after();\n      return false;"), "{name}'s undo does not say it failed");
    }
    assert!(function_body(&desk, "uningestJob").contains("catch (e) { toast(e.message, 'bad'); after(); return false; }"));
    for name in ["archiveMail", "archiveDoneMail"] {
        assert!(function_body(&inbox, name).contains("afterAction();\n      return false;"), "{name}'s undo does not say it failed");
    }
    assert!(function_body(&inbox, "ingestMail").contains("return back + cleared > 0;"), "the mail's ingest undo does not say it failed");
    let host = function_body(&undo, "strip");
    assert!(host.contains("const tabs = document.querySelector('.tabs');") && host.contains("if (tabs) tabs.after(host);"), "the strip is not early in the Tab order");
    let status = assets.get("static/status.css").expect("status.css shipped");
    let strip_rule = status.split(".undo-host {").nth(1).and_then(|s| s.split('}').next()).unwrap();
    assert!(strip_rule.contains("left: 50%;") && strip_rule.contains("transform: translateX(-50%);"), "the strip is not at the bottom centre");
    for (what, batch) in [("clear-finished", "text: tn('queue.cleared', n),"), ("hide-old", "text: hidden === null ?")] {
        let at = mcr.find(batch).unwrap_or_else(|| panic!("{what}"));
        let call: String = mcr[at..].chars().take(300).collect();
        assert!(call.contains("after: refresh,") && !call.contains("anchor"), "the batch {what} answers in a row:\n{call}");
    }

    // (a) The timer and «Αναίρεση» at the same moment: one of the two, once.
    assert!(function_body(&undo, "settle").contains("if (line.settled) return false;\n  line.settled = true;"));
    assert!(expire.starts_with("line) {\n  if (!settle(line)) return;") && function_body(&undo, "undo").starts_with("line) {\n  if (!settle(line)) return false;"), "the timer and «Αναίρεση» can both run");
    // (c) A deferred request is sent by the same clock (so it waits while paused); leaving the page sends it.
    let defer = function_body(&undo, "deferAction");
    assert!(defer.contains("onExpire: send,") && expire.contains("if (line.onExpire) line.onExpire();"), "a deferred request does not wait for the clock");
    assert!(defer.contains("if (!settle(line)) return;") && undo.contains("window.addEventListener('pagehide', () => {\n  for (const w of [...waiting.values()]) w.send();"), "leaving the page drops a waiting request");

    // (d) Kept across refreshes: the lists draw the receipt for the row, and keep a row the server no
    // longer lists while it answers; a receipt that cannot be seen goes on in the strip.
    let with = function_body(&undo, "withReceipts");
    assert!(with.contains("if (!line || line.node === n || line.kind !== kindOf(n)) return n;") && with.contains("return line.node;"), "a list rebuilds or drops the receipt:\n{with}");
    assert!(with.contains("const keptHere = (n, key) => receiptLine(key)?.node === n || restoringNow(key)?.kind === kindOf(n);"), "another list's row is kept for a receipt:\n{with}");
    assert!(mcr.contains("reconcileChildren(host, withReceipts(wanted, host));"), "the queue and review lists drop the receipt");
    let list = function_body(&inbox, "renderList");
    for needle in [
        "const sameList = !ctxChanged && list.page === drawnPage;",
        "if (!e || !keptInPlace(id) || order.some((x) => entryId(x) === id)) continue;",
        "placeByDate(order, e, mode);",
        "for (const [box, cs] of fills) reconcile(box, withReceipts(cs.map((c) => c.card)));",
    ] {
        assert!(list.contains(needle), "the Email list drops a receipt: {needle}");
    }
    let rail = function_body(&inbox, "paintRail");
    assert!(rail.contains("const shown = d.jobs.filter((j) => !j.removed_at || kept(j));") && function_body(&inbox, "railShape").contains("keptInPlace(String(j.id))"), "the rail drops a card's receipt");
    let folds = function_body(&inbox, "applyFolds");
    // P22.2: a day folds its surfaces whole, the receipts in them with the rows.
    assert!(folds.contains("for (const node of [...g.blocks.map((b) => b.node), ...(g.box ? [g.box] : [])]) {\n      if (node.hidden === show) node.hidden = !show;"), "a folded day leaves its receipt showing");
    let tick = function_body(&undo, "tick");
    assert!(tick.contains("if (line.mode === 'receipt' && !document.hidden && (!line.node.isConnected || line.node.offsetParent === null)) move(line);"), "a receipt that cannot be seen loses its «Αναίρεση»");
    // Its end is the operator's own act on that row: drawn at once, also while the list holds still.
    assert!(function_body(&undo, "tellLists").contains("window.dispatchEvent(new CustomEvent('undo:place', { detail: { key, how } }));"));
    assert!(function_body(&inbox, "initInbox").contains("window.addEventListener('undo:place', receiptEnded);"));
    assert!(function_body(&inbox, "receiptEnded").contains("markActed(id, shownSeq - 1);\n    renderList();"), "the fold waits for the operator to leave the list");

    // (e) «Αναίρεση»: the row back in place at once (kept until the list lists it again), focus on its head.
    let back = function_body(&undo, "undo");
    let kept = back.find("restoring.set(key, { until: Infinity, kind });").expect("the row is not kept while it comes back");
    assert!(kept < back.find("running = line.onUndo();").unwrap(), "the row is kept only after the undo started");
    assert!(back.contains("node.replaceWith(line.anchor);") && back.contains("const head = headOf(line.anchor);") && back.contains("head.focus({ preventScroll: true });"), "«Αναίρεση» does not put the row back with the focus on its head");
    // An opened mail closes first, then its row answers.
    let archive = function_body(&inbox, "archiveMail");
    let closed = archive.find("if (open && open.id === row) close();").expect("«Απόρριψη» leaves the mail open");
    assert!(archive.find("markActed(row);").unwrap() < closed && closed < archive.find("undoToast(").unwrap(), "the mail closes after its receipt:\n{archive}");

    // (g) The focus moves to «Αναίρεση» only when the action came from the keyboard; when the receipt
    // goes with the focus in it, the focus goes to the row (or the next row's) head.
    assert!(undo.contains("lastPress = { key: keyOf(row), keys: ev.detail === 0, at: Date.now() };"), "a click cannot be told from a key press");
    let receipt = function_body(&undo, "toReceipt");
    assert!(receipt.contains("const fromKeys = !!lastPress && lastPress.keys && lastPress.key === key") && receipt.contains("if (fromKeys) line.button.focus({ preventScroll: true });"), "the focus moves on a click:\n{receipt}");
    assert_eq!(undo.matches("line.button.focus(").count(), 1, "the focus is moved to «Αναίρεση» elsewhere");
    assert!(fold.contains("if (hadFocus) focusNear([line.row, ...near]);"), "a receipt leaves with the focus");
}

/// `(selector, font-size in px)` of every CSS rule that sets a px font size.
/// Comments are dropped; a rule inside `@media` keeps its own selector.
fn css_font_sizes(css: &str) -> Vec<(String, f64)> {
    let mut text = String::new();
    let mut rest = css;
    while let Some(i) = rest.find("/*") {
        text.push_str(&rest[..i]);
        rest = rest[i..].find("*/").map_or("", |j| &rest[i + j + 2..]);
    }
    text.push_str(rest);
    let mut out = Vec::new();
    for chunk in text.split('}') {
        let Some((pre, body)) = chunk.rsplit_once('{') else { continue };
        let selector = pre.rsplit('{').next().unwrap_or(pre).trim().to_string();
        for decl in body.split(';') {
            let Some(value) = decl.trim().strip_prefix("font-size:") else { continue };
            if let Some(px) = value.trim().strip_suffix("px").and_then(|n| n.trim().parse::<f64>().ok()) {
                out.push((selector.clone(), px));
            }
        }
    }
    out
}

/// WCAG relative luminance of `#rrggbb`.
fn luminance(hex: &str) -> f64 {
    let hex = hex.trim().trim_start_matches('#');
    let channel = |i: usize| {
        let c = f64::from(u8::from_str_radix(&hex[i..i + 2], 16).expect("hex colour")) / 255.0;
        if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
}

fn contrast(a: &str, b: &str) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The last `--name: #rrggbb;` in `css`.
fn css_var(css: &str, name: &str) -> String {
    let needle = format!("--{name}:");
    let at = css.rfind(&needle).unwrap_or_else(|| panic!("no --{name}"));
    css[at + needle.len()..].split(';').next().unwrap().trim().to_string()
}

/// P12.5: the desk laid out for the control room. One page width on every tab (fluid to 1760 px);
/// a header with the product, one health pill, sound and account, on one line; nothing under
/// 12 px on the desk's pages and the dim text readable at 4.5:1; no static inline styles left in
/// the desk's JS and pages. P19.11: the pill counts MCR's problems; the administrator's are «· Διαχ. N».
#[test]
fn the_desk_is_laid_out_for_the_control_room() {
    let assets = all_assets();
    let app_css = assets.get("static/app.css").expect("app.css shipped");
    let desk_css = assets.get("static/status.css").expect("status.css shipped");

    // Nothing under 12 px: every smaller size of app.css is raised in status.css (which /mcr and
    // /user load after it), and status.css itself has none.
    let raised: BTreeMap<String, f64> = css_font_sizes(desk_css).into_iter().collect();
    for (selector, px) in css_font_sizes(desk_css) {
        assert!(px >= 12.0, "status.css sets {selector} to {px}px");
    }
    for (selector, px) in css_font_sizes(app_css) {
        if px >= 12.0 {
            continue;
        }
        let to = raised.get(&selector).unwrap_or_else(|| panic!("{selector} is {px}px in app.css and not raised on the desk"));
        assert!(*to >= 12.0, "{selector} is raised to only {to}px");
    }
    let base = css_font_sizes(desk_css).into_iter().find(|(s, _)| s == "body").expect("status.css sets the body size").1;
    assert!((15.0..=16.0).contains(&base), "body text is {base}px, not 15–16");

    // Contrast: text, dim and faint against the page and a card, at least 4.5:1.
    let both = format!("{app_css}\n{desk_css}");
    let background = css_var(&both, "bg");
    for name in ["text", "text-dim", "text-faint"] {
        let colour = css_var(&both, name);
        for (surface, bg) in [("the page", background.as_str()), ("a card", "#12141d")] {
            let ratio = contrast(&colour, bg);
            assert!(ratio >= 4.5, "--{name} {colour} on {surface} is {ratio:.2}:1");
        }
    }

    // One width on every tab.
    assert!(desk_css.contains(".desk-page main { max-width: 1760px;"), "the desk is not fluid to 1760 px");
    let page = assets.get("mcr.html").expect("mcr.html shipped");
    assert!(page.contains("<body class=\"desk-page\">"), "mcr.html is not a desk page");
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    assert!(!mcr.contains("desk-wide"), "one tab is still wider than the others");

    // The header: product, health pill, sound, account; on one line.
    let header = page.split("<header").nth(1).and_then(|s| s.split("</header>").next()).expect("header");
    for needle in ["OmniDownloader", "id=\"health-pill\"", "id=\"sound-slot\"", "href=\"/admin\"", "id=\"logout-btn\"", "id=\"health-panel\""] {
        assert!(header.contains(needle), "the header lost {needle}");
    }
    for old in ["mail-status", "llm-status", "queue-status", "storage-status", "temp-status"] {
        assert!(!header.contains(old), "the header still carries the old status line {old}");
    }
    assert!(desk_css.contains(".desk-page .topbar-status { flex-wrap: nowrap;"), "the header can wrap");
    let notify = assets.get("static/notify.js").expect("notify.js shipped");
    let summary = function_body(notify, "healthSummary");
    let words = desk_dictionary(&assets);
    // P19.11: the pill's words and colour count MCR's problems only (`forMcr`); the administrator's
    // are a muted «· Διαχ. N» beside them, with a tooltip in words. Nothing: «Όλα καλά», calm; MCR
    // only: «N πρόβλημα(τα)» amber or red; administrator only: «Όλα καλά · Διαχ. N», calm; both:
    // «N προβλήματα · Διαχ. M», MCR's colour. The panel's title counts them all.
    for needle in [
        "const mine = problems.filter(([name, c]) => forMcr(name, c));",
        "const count = mine.length;",
        "const admin = problems.length - count;",
        "all: total ? tn('health.pill.problems', total) : t('health.pill.ok'),",
        "adminText: admin ? t('health.pill.admin', { n: admin }) : '',",
        "adminTitle: admin ? tn('health.pill.admin.title', admin) : '',",
        "if (!count) return { ...out, tone: 'ok', text: t('health.pill.ok') };",
        "const tone = mine.some(([, c]) => c.state === 'down') ? 'bad' : 'warn';",
        "return { ...out, tone, text: tn('health.pill.problems', count) };",
    ] {
        assert!(summary.contains(needle), "the pill does not count MCR's problems apart: {needle}\n{summary}");
    }
    for (key, text) in [
        ("health.pill.ok", "Όλα καλά"),
        ("health.pill.problems.one", "1 πρόβλημα"),
        ("health.pill.problems.other", "{n} προβλήματα"),
        ("health.pill.admin", "· Διαχ. {n}"),
        ("health.pill.admin.short", "· +{n}"),
        ("health.pill.admin.title.one", "1 πρόβλημα που λύνει ο διαχειριστής"),
        ("health.pill.admin.title.other", "{n} προβλήματα που λύνει ο διαχειριστής"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    // Who is MCR's (the whole table: `every_check_has_its_place_on_the_desk`); the red follows any `down`.
    assert!(function_body(notify, "stopsVideos").contains("return !!check && check.state === 'down' && name !== 'mail';"), "«this stops videos» is not today's rule");
    // The wall board counts and colours every problem, as before P19.11 (`all`, `allTone`).
    assert!(summary.contains("allTone: !total ? 'ok' : (problems.some(([, c]) => c.state === 'down') ? 'bad' : 'warn'),"), "no colour of every problem");
    let board = &assets["static/board.js"];
    let board_status = function_body(board, "paintStatus");
    assert!(
        board_status.contains("document.getElementById('board-health-text').textContent = summary.all;")
            && board_status.contains("document.getElementById('board-health-dot').className = `dot ${summary.allTone}`;")
            && board_status.contains("document.getElementById('board-health').className = `board-health ${summary.allTone}`;")
            && !board_status.contains("summary.text") && !board_status.contains("summary.tone"),
        "the wall board counts MCR's problems only:\n{board_status}"
    );
    assert!(header.contains("<span id=\"health-text\" data-t=\"health.pill.checking\"></span><span id=\"health-admin\" class=\"pill-admin\" hidden></span>"), "the pill has no administrator part");
    let paint = function_body(mcr, "paintHealth");
    for needle in ["const adminText = s.adminText || '';", "admin.title = s.adminTitle || '';", "admin.hidden = !adminText;", "el('h2', { class: 'hp-title' }, s.all)", "const lines = Object.entries(checks).map("] {
        assert!(paint.contains(needle), "the pill or its panel lost {needle}");
    }
    assert!(desk_css.contains(".pill-admin { font-weight: 600; color: var(--text-dim); }"), "the administrator part is not muted");
    assert!(
        mcr.contains("paintHealth(data)") && mcr.contains("t('health.fact.watchfolder')") && words["health.fact.watchfolder"] == "Φάκελος παράδοσης (Dalet)",
        "the panel has no free space"
    );

    // No static inline styles: only a progress width, a CSS variable (a progress, the measured
    // sticky heights of P19.11) and a computed scroll margin.
    for module in [
        "desk.js", "mcr.js", "inbox.js", "approval.js", "notify.js", "user.js", "status.js", "worklist.js", "undo.js", "dialog.js",
        "toast.js", "keys.js", "sound.js", "board.js", "player.js", "timecode.js",
    ] {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        for (i, _) in src.match_indices("style: ") {
            let value = &src[i + "style: ".len()..];
            assert!(value.starts_with("`width:${"), "{module} has a static inline style: {}", &value[..value.len().min(60)]);
        }
        for (i, _) in src.match_indices(".style.") {
            let value = &src[i + ".style.".len()..];
            assert!(
                value.starts_with("setProperty('--p'")
                    || value.starts_with("setProperty('--header-h'")
                    || value.starts_with("setProperty('--sticky-top'")
                    || value.starts_with("setProperty('--pop-shift'")
                    || value.starts_with("setProperty('--pl-")
                    || value.starts_with("scrollMarginTop"),
                "{module} sets a style property: {}",
                &value[..value.len().min(60)]
            );
        }
    }
    for page in ["mcr.html", "user.html", "board.html"] {
        assert!(!assets.get(page).unwrap().contains("style=\""), "{page} has an inline style");
    }
}

/// P17.9b: a secret save refused because the store cannot be opened comes with
/// its own code, and a Greek page says why in Greek instead of the generic
/// server-error text (`api()` in app.js); an English page keeps the server's text.
#[test]
fn a_refused_secret_save_is_told_in_greek_on_a_greek_page() {
    let assets = all_assets();
    let app = assets.get("static/app.js").expect("app.js shipped");
    let code: String = app.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    let greek = code
        .split("if (document.documentElement.lang === 'el') {")
        .nth(1)
        .and_then(|s| s.split("\n    }\n").next())
        .expect("the Greek branch of api()");
    let message = greek
        .split("err.code === 'SECRET_STORE_UNREADABLE'")
        .nth(1)
        .and_then(|s| s.split("message = \"").nth(1))
        .and_then(|s| s.split("\";").next())
        .expect("no Greek text for SECRET_STORE_UNREADABLE in api()");
    assert_eq!(
        message,
        "Η αποθήκη κωδικών δεν ανοίγει, γι' αυτό δεν γράφτηκε τίποτα: μια εγγραφή τώρα θα έσβηνε όλους τους άλλους κωδικούς. \
         Αν το αρχείο ήρθε από άλλο μηχάνημα ή έχει χαλάσει, σταματήστε την υπηρεσία, τρέξτε «omni-ingest secrets reset», \
         ξεκινήστε την ξανά και καταχωρίστε τους κωδικούς από τον πίνακα διαχείρισης."
    );
    // The server sends that code.
    assert!(include_str!("../src/routes.rs").contains("\"SECRET_STORE_UNREADABLE\""), "the server never sends the code");
    // app.js changed in P17.50, in P19 and in P27: every page imports it at v=11.
    for (name, src) in &assets {
        for (i, _) in src.match_indices("/static/app.js?v=") {
            assert!(src[i..].starts_with("/static/app.js?v=11'"), "{name} imports an old app.js");
        }
    }
}

/// P12.6: health in plain Greek. Every check the daemon can report (the names in
/// `omni_core::health::checks`) has three Greek texts on the desk: what happened (by state), what
/// it means for the videos, what to do and who does it. The banner never shows the tool's English
/// detail, a site line is a Greek sentence, and an error message stays until closed, is announced
/// assertively, and stacks at most three.
#[test]
fn health_is_told_in_plain_greek() {
    let assets = all_assets();
    let notify = assets.get("static/notify.js").expect("notify.js shipped");
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    let greek = |s: &str| s.chars().any(|c| ('\u{0370}'..='\u{03FF}').contains(&c));

    let health_rs = include_str!("../../omni-core/src/health.rs");
    let module = health_rs.split("pub mod checks {").nth(1).and_then(|s| s.split("\n}").next()).expect("checks module");
    let names: Vec<&str> = module
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub const "))
        .filter_map(|l| l.split('"').nth(1))
        .collect();
    assert!(names.len() >= 15, "found only {names:?} in health.rs");
    // P12.7: who acts is in notify.js (`  name: 'who',`), the texts in text.el.js (`health.<name>.…`).
    let words = desk_dictionary(&assets);
    let table = notify.split("export const CHECK_WHO = {").nth(1).and_then(|s| s.split("\n};").next()).expect("CHECK_WHO");
    for name in names {
        let head = format!("  {name}: '");
        let who = table
            .lines()
            .find_map(|l| l.strip_prefix(head.as_str()))
            .and_then(|s| s.split('\'').next())
            .unwrap_or_else(|| panic!("no row for the `{name}` check in CHECK_WHO"));
        assert!(who == "mcr" || who == "admin", "`{name}` does not say who acts: {who:?}");
        assert!(words.get(&format!("health.{name}.name")).is_some_and(|w| !w.is_empty()), "`{name}` has no name");
        for key in ["degraded", "down", "means", "todo"] {
            let text = words.get(&format!("health.{name}.{key}")).map(String::as_str).unwrap_or("");
            assert!(greek(text), "`{name}` has no Greek `{key}`: {text:?}");
        }
    }

    // The banner and the panel's lines: the three texts, never the tool's detail.
    let texts = function_body(mcr, "healthTextNodes");
    for needle in ["ct.happened", "ct.means", "ct.todo", "WHO[ct.who]", "t('health.label.means')", "t('health.label.todo')"] {
        assert!(texts.contains(needle), "a health line lost {needle}");
    }
    assert_eq!((words["health.label.means"].as_str(), words["health.label.todo"].as_str()), ("Για τα βίντεο: ", "Τι κάνετε: "));
    assert!(!texts.contains(".detail"), "a health line shows the tool's own detail");
    // P19.11: «Προσοχή» is one line per problem for MCR, its words from healthTextNodes (the
    // panel's one source), never the tool's detail.
    assert!(mcr.contains("  paintHealth(data);\n  // A problem for MCR also gets «Προσοχή» above the tabs, so it is not one\n  // click away while it stops videos (P19.11: one line each).\n  paintAttention(data);"), "«Προσοχή» is not drawn from the status poll");
    let attention = function_body(mcr, "paintAttention");
    let line = function_body(mcr, "attnLine");
    let uncommented = |s: &str| s.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    assert!(
        line.contains("const [nameNode, happened, means, todo] = healthTextNodes(name, c, data);")
            && !uncommented(line).contains("detail")
            && !uncommented(attention).contains("detail"),
        "«Προσοχή» has words of its own, or the tool's detail:\n{line}"
    );
    // Only MCR's problems: an administrator's is in the pill's panel only (negative control: drop
    // this filter and an administrator-only check is in «Προσοχή» again).
    assert!(attention.contains("const listed = healthProblems(data.checks || {}).filter(([name, c]) => forMcr(name, c));"), "«Προσοχή» lists the administrator's problems:\n{attention}");
    // One line: a dot and a mark, the name and what happened with who acts, «Τι κάνετε ▸» for the two sentences under it.
    for needle in [
        "el('span', { class: `dot ${down ? 'bad' : 'warn'}`, 'aria-hidden': 'true' }),",
        "el('span', { class: 'attn-mark', 'aria-hidden': 'true' }, down ? '✕' : '!'),",
        "el('span', { class: 'visually-hidden' }, stateWord(c.state)),",
        "el('div', { class: 'attn-text' }, nameNode, happened, who),",
        "const more = el('div', { class: 'attn-more', id: `attn-more-${name}`, hidden: !open }, means, todo);",
        "'aria-expanded': String(open), 'aria-controls': more.id,",
        "}, t('health.attn.todo'), chev);",
    ] {
        assert!(line.contains(needle), "a line of «Προσοχή» lost {needle}:\n{line}");
    }
    // Folded by MCR and remembered: the key, a signature of names and states sorted (the same on
    // every poll: no text, no time), opened again when a problem is new or worse; storage in try.
    assert!(mcr.contains("const ATTN_KEY = 'omni.mcr.attention.fold';"), "no remembered fold");
    let signature = function_body(mcr, "attnSignature");
    assert!(
        signature.contains("const parts = listed.map(([name, c]) => `${name}:${c.state}`);")
            && signature.contains("return [...new Set(parts)].sort().join(',');"),
        "the fold's signature is not names and states, sorted:\n{signature}"
    );
    // A site that breaks besides another is new: each failing site's name and state, nothing else.
    assert!(
        signature.contains("if (listed.some(([name]) => name === 'sites') && Array.isArray(sites)) {")
            && signature.contains("parts.push(`site/${site.domain}:${site.state === 'broken' ? 'down' : 'degraded'}`);"),
        "a new failing site leaves «Προσοχή» folded:\n{signature}"
    );
    assert!(attention.contains("const sig = attnSignature(listed, data.sites);"), "the signature does not see the sites");
    for changing in ["detail", "since", "consecutive_fail", "last_code", "Texts", "happened", "Date"] {
        assert!(!signature.contains(changing), "the fold's signature changes with {changing}: «Προσοχή» would open on every poll");
    }
    let covers = function_body(mcr, "foldCovers");
    assert!(covers.contains("return was.has(name) && attnSeverity(p.slice(at + 1)) <= attnSeverity(was.get(name));"), "a new or worse problem stays folded:\n{covers}");
    assert!(mcr.contains("const attnSeverity = (state) => (state === 'down' ? 2 : 1);"));
    for needle in ["if (foldCovers(saved, sig)) {", "writeFold(null); // new or worse: open again", "if (readFold() !== null) writeFold(null);"] {
        assert!(attention.contains(needle), "the fold is not opened again: {needle}");
    }
    assert!(function_body(mcr, "readFold").contains("return localStorage.getItem(ATTN_KEY);\n  } catch {\n    return attnMemory;"), "the fold's storage is not in try/catch with a fallback");
    assert!(function_body(mcr, "writeFold").contains("attnMemory = sig;\n  try {"), "the fold's storage is not in try/catch with a fallback");
    // A problem that stops videos is never folded by memory: the red headline, every line open, no
    // fold button (negative control: drop `&& !stopping` and a remembered fold hides an outage).
    for needle in [
        "const stopping = listed.some(([name, c]) => stopsVideos(name, c));",
        "if (saved !== null && !stopping) {",
        "stopping ? el('strong', { class: 'attn-stop' }, t('health.banner.stopped')) : null",
        "const fold = stopping ? null : el('button', {",
        "const lines = el('ul', { class: 'attn-lines', id: 'attn-lines', hidden: folded },",
    ] {
        assert!(attention.contains(needle), "an outage can be folded away: {needle}");
    }
    assert!(line.contains("const open = stop || attnTodoOpen.has(name);") && line.contains("if (!stop) {"), "a line that stops videos is folded");
    // The fold toggle at the banner's end: «Προσοχή · N ▾», folded «Προσοχή · N προβλήματα για το MCR ▸».
    assert!(attention.contains("'aria-expanded': String(!folded), 'aria-controls': lines.id,") && attention.contains("folded ? tn('health.attn.folded', n) : t('health.attn.open', { n }),"), "no fold toggle");
    // Nothing for MCR: no «Προσοχή» at all.
    assert!(attention.contains("if (!listed.length) {\n    if (!banner.hidden) banner.hidden = true;"), "an empty «Προσοχή» is shown");
    for (key, text) in [
        ("health.banner.stopped", "Η λήψη βίντεο έχει σταματήσει"),
        ("health.banner.attention", "Προσοχή"),
        ("health.attn.open", "Προσοχή · {n}"),
        ("health.attn.folded.one", "Προσοχή · 1 πρόβλημα για το MCR"),
        ("health.attn.folded.other", "Προσοχή · {n} προβλήματα για το MCR"),
        ("health.attn.todo", "Τι κάνετε"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    assert!(mcr.contains("el('summary', {}, t('card.tech'))"), "the panel has no place for the tool's detail");
    // A site is a sentence, from the payload's `sites` rows.
    assert!(texts.contains("name === 'sites'") && texts.contains("map(siteSentence)"), "the sites line is not told per site");
    let site = function_body(notify, "siteSentence");
    for needle in ["t('site.sentence'", "domain: site.domain", "t('site.since', { at })", "tn('site.fails', n)", "'site.broken'"] {
        assert!(site.contains(needle), "the site sentence lost {needle}");
    }
    for (key, text) in [
        ("site.sentence", "Ο ιστότοπος {domain} {what}{since}{fails}."),
        ("site.since", " από τις {at}"),
        ("site.fails.other", " ({n} αποτυχίες στη σειρά)"),
        ("site.broken", "δεν δίνει βίντεο"),
    ] {
        assert_eq!(words[key], text, "the site sentence's `{key}` changed");
    }

    // Messages: an error stays until closed, is announced at once, three at most.
    let toast = assets.get("static/toast.js").expect("toast.js shipped");
    assert!(toast.contains("role: 'alert', 'aria-live': 'assertive'"), "errors are not announced assertively");
    assert!(toast.contains("export const MAX_ERRORS = 3;") && toast.contains("errors.children.length > MAX_ERRORS"), "errors can pile up");
    let bad = toast.split("if (kind === 'bad') {").nth(1).and_then(|s| s.split("\n  }\n").next()).expect("the error branch");
    assert!(bad.contains("toast-close") && !bad.contains("setTimeout") && !bad.contains("leaveAfter"), "an error message goes away by itself");
    // P19.12: news, a kind of its own. It goes before the errors are touched (never counts toward
    // their three, never takes one's place), leaves after 15 s paused while pointed at, focused or
    // hidden, is changed in place by topic, two at most; errors stay first in the host.
    let entry = function_body(toast, "toast");
    let news_at = entry.find("if (kind === 'news') {\n    showNews(text, opts);\n    return;\n  }").expect("no news kind");
    assert!(news_at < entry.find("if (kind === 'bad') {").unwrap(), "news goes through the errors' branch");
    let show = function_body(toast, "showNews");
    // Everything news does lives between `drop` and `toast`; the errors' list is named only where
    // the host is made and in the errors' own branch.
    let machinery = toast.split("function drop(").nth(1).and_then(|s| s.split("export function toast(").next()).expect("the news code");
    assert!(!machinery.contains("errors"), "news touches the errors");
    assert_eq!(toast.matches("errors.").count(), 4, "the errors' list is used somewhere new");
    for needle in [
        "const same = [...news.children].find((n) => n.dataset.topic === topic);",
        "if (same.dataset.words === words) return;",
        "if (same.leave) same.leave.restart();",
        "if (news.children.length >= MAX_NEWS) {",
        "now - Number(n.dataset.shown) >= NEWS_SEEN_MS);",
        "if (!opts.stay) leaveAfter(node, NEWS_MS);",
    ] {
        assert!(show.contains(needle), "news lacks {needle}:\n{show}");
    }
    for needle in ["export const NEWS_MS = 15000;", "export const MAX_NEWS = 2;", "export const NEWS_SEEN_MS = 5000;", "host = el('div', { class: 'toast-host desk-toasts' }, errors, news, notes);", "news = el('div', { class: 'toast-stack', role: 'status', 'aria-live': 'polite' });"] {
        assert!(toast.contains(needle), "toast.js lacks {needle}");
    }
    let leave = function_body(toast, "leaveAfter");
    for needle in ["const held = () => document.hidden || node.matches(':hover') || node.contains(document.activeElement);", "node.addEventListener('pointerenter', hold);", "node.addEventListener('focusin', hold);"] {
        assert!(leave.contains(needle), "a news line does not pause: {needle}");
    }
    assert!(toast.contains("if (document.hidden) node.leave.hold();\n    else node.leave.run();"), "a hidden page's news runs out unseen");
    for module in ["desk.js", "mcr.js", "inbox.js", "approval.js", "notify.js", "user.js", "undo.js"] {
        let src = assets.get(&format!("static/{module}")).unwrap();
        assert!(src.contains("import { toast, clearError } from '/static/toast.js?v=") || src.contains("import { toast } from '/static/toast.js?v="), "{module} does not use the desk's messages");
        let app_import = src.split("from '/static/app.js").next().and_then(|s| s.rsplit("import").next()).unwrap_or("");
        assert!(!app_import.contains("toast"), "{module} still takes toast() from app.js");
    }
}

/// P12.7: every word of the desk's modules is in one dictionary, `static/text.el.js`, read through
/// `text.js` (a lookup with a language switch, Greek by default, that the admin pages can give an
/// English dictionary). No module keeps Greek text of its own; every key a module or the desk page
/// asks for exists; the stragglers are translated; lane auto's two new checks have their words.
#[test]
fn every_word_of_the_desk_is_in_one_dictionary() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let greek = |s: &str| s.chars().any(|c| ('\u{0370}'..='\u{03FF}').contains(&c));
    let modules = [
        "desk.js", "mcr.js", "inbox.js", "approval.js", "notify.js", "user.js", "status.js", "worklist.js", "undo.js",
        "dialog.js", "toast.js", "text.js", "keys.js", "sound.js", "board.js", "player.js", "timecode.js",
    ];

    // The lookup: a language switch, Greek the default and the fallback.
    let lookup = assets.get("static/text.js").expect("text.js shipped");
    for export in [
        "export function t(", "export function tn(", "export function setLanguage(", "export function addLanguage(",
        "export function language(", "export function applyText(",
    ] {
        assert!(lookup.contains(export), "text.js lost {export}");
    }
    assert!(lookup.contains("let current = 'el';") && lookup.contains(": EL[key]"), "Greek is not the default and the fallback");

    for module in modules {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        // No Greek of its own (comments aside).
        for line in src.lines().filter(|l| !is_comment(l)) {
            assert!(!greek(line), "{module} keeps Greek text of its own: {}", line.trim());
        }
        let code = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
        let src = code.as_str();
        // Every literal key it asks for is in the dictionary (tn: both forms).
        for (call, plural) in [("t('", false), ("tn('", true)] {
            // `t('` as a call of its own, not the end of `set('` or `split('`.
            let keys = src.match_indices(call).filter(|(i, _)| {
                !src[..*i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
            });
            for key in keys.filter_map(|(i, _)| src[i + call.len()..].split('\'').next()) {
                let wanted: Vec<String> = if plural { vec![format!("{key}.one"), format!("{key}.other")] } else { vec![key.to_string()] };
                for k in wanted {
                    assert!(words.contains_key(&k), "{module} asks for `{k}`, which text.el.js does not have");
                }
            }
        }
    }
    // Keys chosen by a condition (`t(ok ? 'a.b' : 'a.c')`): any quoted `prefix.rest` whose prefix is
    // one of the dictionary's must be in it.
    let prefixes: std::collections::BTreeSet<&str> = words.keys().filter_map(|k| k.split('.').next()).collect();
    for module in modules {
        let src = assets.get(&format!("static/{module}")).unwrap();
        let code = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
        for quoted in code.split('\'').skip(1).step_by(2) {
            let looks_like_key = quoted.contains('.')
                && quoted.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_')
                && prefixes.contains(quoted.split('.').next().unwrap());
            if looks_like_key && !quoted.ends_with('.') {
                assert!(words.contains_key(quoted) || words.contains_key(&format!("{quoted}.one")), "{module} names `{quoted}`, which text.el.js does not have");
            }
        }
    }
    // The keys built from a name: every stage, every short stage, every filter, every gate check.
    for stage in ["QUEUED", "EXTRACT", "DOWNLOAD", "PROBE", "TRANSCODE", "REWRAP", "VERIFY", "DELIVER", "ARCHIVE", "DONE"] {
        assert!(words.contains_key(&format!("stage.{stage}")) && words.contains_key(&format!("user.stage.{stage}")), "no words for {stage}");
    }
    for key in ["all", "active", "attention", "done", "empty"] {
        assert!(words.contains_key(&format!("filter.{key}")), "no words for the filter {key}");
    }
    for key in ["egress", "ad", "probe", "length", "short"] {
        assert!(words.contains_key(&format!("approval.check.{key}")), "no words for the gate check {key}");
    }

    // The page's fixed words, by key (data-t), all there; the stragglers are gone.
    let page = assets.get("mcr.html").expect("mcr.html shipped");
    for attr in ["data-t=\"", "data-t-aria-label=\""] {
        for key in page.split(attr).skip(1).filter_map(|s| s.split('"').next()) {
            assert!(words.contains_key(key), "mcr.html asks for `{key}`, which text.el.js does not have");
        }
    }
    assert!(assets.get("static/mcr.js").unwrap().contains("applyText();"), "the page's fixed words are never filled");
    for straggler in ["Master Control Room", "Watchfolder:", "Temp:", "LLM:", ">Email<", "Email <span"] {
        assert!(!page.contains(straggler), "mcr.html still says {straggler}");
        for module in modules {
            assert!(!assets.get(&format!("static/{module}")).unwrap().contains(straggler), "{module} still says {straggler}");
        }
    }
    assert_eq!(words["tab.email"], "Εισερχόμενα");
    // The broadcast specification keeps its values word for word (the on-air format does not change).
    for (key, value) in [
        ("spec.video.value", "MPEG-2 (Sony XDCAM HD422)"),
        ("spec.bitrate.value", "50 Mbps CBR"),
        ("spec.size.value", "1920×1080, 16:9"),
        ("spec.scan.value", "25 fps, 1080i50, πρώτο το πάνω πεδίο"),
        ("spec.chroma.value", "4:2:2 (yuv422p)"),
        ("spec.audio_layout.value", "EBU R48 — 8 ανεξάρτητα μονοφωνικά κανάλια"),
        ("spec.audio.value", "PCM 24-bit @ 48 kHz"),
        ("spec.channels.value", "1 Αριστερό, 2 Δεξί, 3–8 σιωπή"),
        ("spec.wrap.value", "SMPTE RDD9 OP1a (bmxtranswrap)"),
    ] {
        assert_eq!(words[key], value, "the broadcast specification's `{key}` changed");
    }

    // Lane auto's two checks (P12.7 brief): words ready before the check reaches this branch.
    let notify = assets.get("static/notify.js").unwrap();
    for name in ["maintenance", "database"] {
        assert!(notify.contains(&format!("  {name}: 'admin',")), "the `{name}` check is not the administrator's");
        for key in ["name", "degraded", "down", "means", "todo"] {
            assert!(words.contains_key(&format!("health.{name}.{key}")), "the `{name}` check has no `{key}`");
        }
    }
    assert!(words["health.database.todo.down"].contains("αντίγραφο ασφαλείας"), "a damaged database does not say to restore the backup");
}

/// P12.8: keyboard and accessibility. J/K (and the arrows on a card) walk the work list, Enter
/// opens a card, R retries, A approves through the dialog, `/` searches, `?` shows the shortcuts;
/// none of it fires while typing, with a modifier, or under a dialog. Real buttons only (no
/// `role=button`, so no button inside one); the pictures that seek or open large are buttons; one
/// focus ring; less motion when the system asks for it.
#[test]
fn the_desk_works_from_the_keyboard() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let code = |module: &str| -> String {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let keys = code("keys.js");
    let handler = function_body(&keys, "onKey");
    for needle in [
        "key === 'j'", "key === 'k'", "(key === 'ArrowDown' && here)", "(key === 'ArrowUp' && here)",
        "key === 'Enter' && here.acts.open", "key === 'r'", "key === 'a'", "key === '/'", "key === '?'",
    ] {
        assert!(handler.contains(needle), "the keyboard lost {needle}");
    }
    for guard in ["ev.ctrlKey", "ev.metaKey", "ev.altKey", "dialogOpen()", "typing(ev.target)"] {
        assert!(handler.contains(guard), "a shortcut fires despite {guard}");
    }
    let typing = function_body(&keys, "typing");
    assert!(typing.contains("isContentEditable") && typing.contains("'INPUT', 'TEXTAREA', 'SELECT'"), "typing is not recognised");
    // The sheet lists every shortcut, in words from the dictionary.
    let sheet = keys.split("export const SHORTCUTS = [").nth(1).and_then(|s| s.split("];").next()).expect("SHORTCUTS");
    for (name, key) in [("J", "keys.next"), ("K", "keys.prev"), ("Enter", "keys.open"), ("R", "keys.retry"), ("A", "keys.approve"), ("/", "keys.search"), ("?", "keys.sheet")] {
        assert!(sheet.contains(&format!("'{name}")) && sheet.contains(&format!("'{key}'")) && words.contains_key(key), "the sheet lacks {name}");
    }
    // The cards take part: review cards open and retry (never a file-locker link), held videos approve via the dialog.
    let mcr = code("mcr.js");
    assert!(mcr.contains("initKeys({"), "the desk never listens to the keyboard");
    let card = function_body(&mcr, "reviewCard");
    assert!(card.contains("return navCard(card, {") && card.contains("retry: locker || job.clip_state === 'wait' ? null : () => retryJob(job),"), "a review card is not on the keyboard");
    // P19.6: Enter on a review card opens its «Περισσότερα ▾» (the menu helper: focus on its first line).
    assert!(card.contains("open: () => card.querySelector('[data-act=\"more\"]')?.click(),"), "Enter does not open the review card's menu");
    let approval = code("approval.js");
    assert!(approval.contains("navCard(node, {") && approval.contains("approve: () => { if (!approve.disabled) approve.click(); }"), "A does not go through the approve button (and its dialog)");
    assert!(code("inbox.js").contains("navCard(head, {"), "J/K do not walk the mails");

    // P19.8: E «Απόρριψη» on the focused mail head, Z «Αναίρεση» on any tab.
    // Every key after the guard (typing, Ctrl/Alt/⌘, a dialog): the guard is the handler's first line.
    // Negative control: an E line put before the guard fails here.
    let guard = "if (ev.defaultPrevented || ev.ctrlKey || ev.metaKey || ev.altKey || dialogOpen() || typing(ev.target)) return;";
    assert!(handler.starts_with(&format!("ev) {{\n  {guard}\n")), "a shortcut is bound before the guard:\n{handler}");
    assert_eq!(handler.matches("key === 'e'").count(), 2, "E is bound more than at its two places:\n{handler}");
    // One act per press: not the repeat of a held key, not with a menu open (it has the keys).
    let ez = handler.find("if (key === 'e' || key === 'z') {\n    if (ev.repeat || menuOpen()) return;").expect("E/Z fire on a held key's repeat or past an open menu");
    assert!(function_body(&keys, "menuOpen").contains("document.querySelector('[role=\"menu\"]:not([hidden])')"), "an open menu is not seen");
    // Z: the newest live undo, nothing when there is none; never Ctrl+Z (the guard).
    let z = handler.find("if (key === 'z') { if (undoLast()) ev.preventDefault(); return; }").expect("Z does not call undoLast");
    assert!(keys.contains("import { undoLast } from '/static/undo.js?v=31';"), "keys.js does not reach undoLast");
    assert!(code("undo.js").contains("export function undoLast() {"), "undo.js lost undoLast");
    // E: only on the focused card itself (not a button in its row), through the card's declared act.
    let own = handler.find("if (!here || ev.target !== here.node) return;").expect("the card keys act on any focus");
    let e = handler.find("if (key === 'e' && here.acts.reject) { ev.preventDefault(); here.acts.reject(); }").expect("E is not the card's declared reject");
    assert!(ez < z && z < own && own < e, "E acts past the focused-card check, or Z past the menu and repeat check:\n{handler}");
    // No key for «Έγινε ingest»: it moves delivered files into Ingested\, so a stray key (a Greek
    // word typed on a focused head) must never do it; it stays a deliberate click (P19.8 review).
    // Negative control: bind `key === 'i'` to an ingest act again → fails here.
    for bound in ["key === 'i'", "ingest"] {
        assert!(!handler.contains(bound), "a key is bound to «Έγινε ingest» ({bound}):\n{handler}");
    }
    assert!(!keys.contains("'keys.ingest'") && !words.contains_key("keys.ingest"), "the sheet offers a key for «Έγινε ingest»");
    assert!(!handler.contains("querySelector") && !handler.contains("getElementById"), "the handler looks for a button itself:\n{handler}");
    // Letters by their place: a Greek layout gives «ε», «ι», «ζ», «ξ», «κ», «ρ», «α» as `event.key`.
    assert!(handler.contains("const key = keyName(ev);") && !handler.contains("const key = ev.key;"), "the letters follow the layout");
    let name = function_body(&keys, "keyName");
    assert!(name.contains("/^Key([A-Z])$/.exec(ev.code || '')") && name.contains("return letter[1].toLowerCase();"), "a letter is not read by its place:\n{name}");
    // The mail's head declares E only: the slot's own button (the same click, so the same receipt
    // with «Αναίρεση», the focus on it), only when the slot shows it and it is not busy.
    let inbox_code = code("inbox.js");
    assert!(
        function_body(&inbox_code, "createCard").contains("navCard(head, { reject: () => pressKeyed(quick, 'E') });"),
        "the mail head does not declare E, or declares more"
    );
    let press = function_body(&inbox_code, "pressKeyed");
    assert!(
        press.contains("slot.querySelectorAll('button[aria-keyshortcuts]')")
            && press.contains("if (button && !button.disabled && button.offsetParent !== null) button.click();"),
        "E presses a busy, hidden or absent button:\n{press}"
    );
    let reject = function_body(&inbox_code, "rejectButton");
    assert!(
        // P22.2: one button, recommended or not; either title names the key.
        reject.contains("? t('keys.button_title', { label: t('mail.archive.button'), key: 'E', note:")
            && reject.contains(": keyTitle('mail.archive.button', 'E', 'mail.archive.title'),\n    'aria-keyshortcuts': 'E',\n    onClick: (ev) => archiveMail(ev.currentTarget, e.key, null, advised),"),
        "E is not «Απόρριψη»'s own button, or its title does not name the key:\n{reject}"
    );
    assert_eq!(inbox_code.matches("'aria-keyshortcuts': 'E'").count(), 1, "E is on another button than «Απόρριψη»");
    let ingest = function_body(&inbox_code, "ingestMailButton");
    assert!(
        ingest.contains("title: t('desk.ingest.title'), 'data-act': 'ingest',") && !ingest.contains("aria-keyshortcuts") && !ingest.contains("keyTitle("),
        "«Έγινε ingest (n)» carries a key:\n{ingest}"
    );
    assert_eq!(inbox_code.matches("'aria-keyshortcuts':").count(), 1, "a slot button other than «Απόρριψη» carries a key");
    assert!(function_body(&inbox_code, "keyTitle").contains("t('keys.button_title', { label: t(labelKey), key, note: t(noteKey) })"));
    // The receipt takes the focus for a press with no pointer (a script's click is one: `detail` 0).
    let undo_code = code("undo.js");
    assert!(undo_code.contains("lastPress = { key: keyOf(row), keys: ev.detail === 0, at: Date.now() };") && undo_code.contains("if (fromKeys) line.button.focus({ preventScroll: true });"), "E's receipt does not take the focus");
    // The sheet: move, open, act, undo, search, help.
    let order: Vec<&str> = sheet.lines().filter_map(|l| l.trim().strip_prefix("['").and_then(|s| s.split('\'').next())).collect();
    assert_eq!(order, ["J / ↓", "K / ↑", "Enter", "R", "A", "E", "Z", "/", "?", "Esc"], "the sheet's order");
    for (key, text) in [
        ("keys.reject", "Απόρριψη του email (στα Εισερχόμενα)"),
        // Z is a stack (undo.js `settle` takes the undone line off): a second Z, the one before.
        ("keys.undo", "Αναίρεση της πιο πρόσφατης ενέργειας (ξανά για την προηγούμενη, όσο φαίνεται το «Αναίρεση» της)"),
        ("keys.button_title", "{label} ({key}): {note}"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    // «?» at the end of the filter chips opens the same sheet: since P19.11 from the box it opens,
    // with the tab's sentence (one button for both); the sheet gives the focus back to «?».
    let page = &assets["mcr.html"];
    assert!(
        page.contains("<button class=\"btn btn-icon btn-more help-q\" type=\"button\" id=\"help-q-email\" data-act=\"help-email\" aria-expanded=\"false\" aria-controls=\"help-pop-email\" data-t-aria-label=\"help.tab\" data-t-title=\"help.tab\">?</button>"),
        "the Email tab has no «?» button"
    );
    assert!(
        page.contains("<button class=\"btn btn-quiet help-keys\" type=\"button\" id=\"inbox-keys\" data-act=\"keys\" data-t=\"keys.title\"></button>"),
        "«?» has no way to the keyboard's shortcuts"
    );
    assert!(mcr.contains("box.querySelector('#inbox-keys')?.addEventListener('click', () => { shut(true); showShortcuts(); });"), "«?» opens nothing");
    // P19.1: the arrows on a mail's head skip the rows of a folded day (they are `hidden`, so
    // they have no offsetParent), as J/K in keys.js `cards()` already did, and stop on a day's bar.
    let arrows = function_body(&code("inbox.js"), "moveFocus").to_string();
    assert!(
        arrows.contains("'#inbox-list .mail-head, #inbox-list .day-bar'") && arrows.contains(".filter((n) => n.offsetParent !== null)"),
        "the arrows on a mail land on the rows of a folded day, or skip the day's bar:\n{arrows}"
    );

    // Real buttons only.
    let desk_modules = [
        "desk.js", "mcr.js", "inbox.js", "approval.js", "notify.js", "user.js", "status.js", "worklist.js", "undo.js",
        "dialog.js", "toast.js", "keys.js", "text.js", "sound.js", "board.js", "player.js", "timecode.js",
    ];
    for module in desk_modules {
        let src = code(module);
        assert!(!src.contains("role: 'button'"), "{module} makes a button out of something else");
        assert!(!src.contains("behavior: 'smooth'"), "{module} scrolls smoothly whatever the person asked for");
    }
    for page in ["mcr.html", "user.html"] {
        assert!(!assets.get(page).unwrap().contains("role=\"button\""), "{page} makes a button out of something else");
    }
    let inbox = code("inbox.js");
    assert!(function_body(&inbox, "chipNode").contains("el('button', { class: 'lnk', type: 'button'"), "a link in the text is not a button");
    assert!(function_body(&inbox, "jobCard").contains("el('div', { class: 'jcard', 'data-job'"), "a video's card is still a button holding buttons");
    // Pictures: buttons, from the keyboard too.
    assert!(!approval.contains("el('img', {") || !approval.split("el('img', {").skip(1).any(|s| s.split(')').next().unwrap_or("").contains("onClick")), "a picture is clicked but is not a button");
    assert!(function_body(&approval, "figure").contains("el('button', {"), "the article picture and frame are not buttons");
    let sheet_btn = function_body(&approval, "sheetButton");
    assert!(sheet_btn.contains("ev.key !== 'ArrowRight' && ev.key !== 'ArrowLeft'") && sheet_btn.contains("aria-label"), "the contact sheet does not work from the keyboard");

    // One focus ring; less motion when asked.
    let css = assets.get("static/status.css").unwrap();
    assert!(css.contains(":focus-visible { outline: 3px solid var(--accent)"), "no focus ring");
    let motion = css.split("@media (prefers-reduced-motion: reduce) {").nth(1).expect("no reduced-motion rule");
    assert!(motion.contains("animation-duration: 0.01ms !important") && motion.contains("transition-duration: 0.01ms !important"), "motion is not reduced");
    assert!(code("desk.js").contains("matchMedia('(prefers-reduced-motion: reduce)')"), "scrolling ignores the reduced-motion setting");
}

/// P19.1: in «Εισερχόμενα» only today is open; every earlier day is a bar (a real button with
/// `aria-expanded`) that folds its rows in place. The session remembers what the operator opened
/// (storage that may be denied), a filter, a search or the open/sought mail show a day open, a day
/// that turned «Χθες» at midnight stays open, and the bars are kept across the 5 s refresh.
#[test]
fn earlier_days_start_folded() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let src = assets.get("static/inbox.js").expect("inbox.js shipped");
    let inbox = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");

    // Headers: a bar for an earlier day, a heading (no button) for today; kept by day key.
    let node = function_body(&inbox, "dayNode");
    let (today, earlier) = node.split_once("} else {").expect("dayNode has a today branch and an earlier-day branch");
    assert!(today.contains("if (isToday)") && today.contains("el('div', { class: 'ib-day ib-day-head' }"), "today is not a plain heading:\n{node}");
    assert!(!today.contains("el('button'"), "today's heading can be folded:\n{node}");
    assert!(
        earlier.contains("el('button', {") && earlier.contains("class: 'ib-day day-bar', type: 'button', 'aria-expanded': 'false'")
            && earlier.contains("onClick: () => flipDay(key)") && earlier.contains("navCard(node)"),
        "an earlier day is not a button that folds, with aria-expanded, reachable by J/K:\n{node}"
    );
    assert!(node.contains("dayNodes.get(key)") && node.contains("dayNodes.set(key, d)"), "the day headers are not kept across refreshes");
    let paint = function_body(&inbox, "paintDay");
    for needle in ["t('day.count', { n: g.n })", "tn('day.attention', g.k)", "d.att.hidden = g.k === 0", "t('day.more_pages')", "'aria-controls'"] {
        assert!(paint.contains(needle), "a day's header lacks {needle}:\n{paint}");
    }
    assert!(inbox.contains("const NEEDS_MCR = new Set(['attention', 'approval', 'failed']);"), "the bar counts the wrong mails");

    // The list: groups by day, records today for the midnight rule, folds in place. Rows and bars
    // are the same nodes from one refresh to the next (the caches are looked up first).
    let list = function_body(&inbox, "renderList");
    for needle in [
        "const today = dayKey(new Date());", "wasToday.add(today);", "foldedNow.clear();", "dayGroups = groups;",
        "const isToday = g.key === today;", "g.day = dayNode(g.key, isToday);", "let c = cards.get(id);\n    if (!c) {\n      c = createCard(id);",
    ] {
        assert!(list.contains(needle), "renderList lacks {needle}:\n{list}");
    }
    assert!(node.contains("let d = dayNodes.get(key);\n  if (d && d.today === isToday) return d;"), "a day's bar is rebuilt on every refresh:\n{node}");
    let folds = function_body(&inbox, "applyFolds");
    assert!(folds.contains("node.hidden = !show") && folds.contains("'aria-expanded'") && folds.contains("t(show ? 'day.hide' : 'day.show')"), "folding does not hide the rows in place:\n{folds}");

    // The one guard: a refresh never folds a day that is showing. Only the operator's variant
    // may, and under it a day holding the focus or the open mail still stays (remembered).
    assert!(inbox.contains("function applyFolds({ byOperator = false } = {}) {"), "applyFolds has no operator/refresh split");
    for needle in [
        "const wasShown = !g.day.today && g.day.node.isConnected && g.day.node.getAttribute('aria-expanded') === 'true';",
        "const keep = wasShown && (byOperator ? (holdsFocus(g) || holdsOpenMail(g)) : !show);",
        "openedDays.add(g.key);",
        "show = true;",
        "if (remembered) saveDays();",
    ] {
        assert!(folds.contains(needle), "a refresh can fold a showing day: applyFolds lacks {needle}:\n{folds}");
    }
    // Its callers: renderList is the operator's only when the filter or the search changed (or on
    // the first load), or when its caller says so (P19.10: a page, «↑ N νέα email»); the bar's
    // click is; every other call is the refresh variant.
    assert!(
        list.contains("const ctxChanged = ctx !== foldCtx;") && list.contains("const byOperator = asked || ctxChanged;")
            && list.contains("applyFolds({ byOperator });"),
        "renderList folds on a poll, not only after the operator's own filter or search:\n{list}"
    );
    let mut calls = 0;
    for (i, _) in inbox.match_indices("applyFolds(") {
        let rest = &inbox[i + "applyFolds(".len()..];
        if rest.starts_with("{ byOperator = false }") {
            continue; // the definition
        }
        calls += 1;
        let owner = inbox[..i].rfind("function ").map(|f| inbox[f + 9..].split('(').next().unwrap().to_string()).unwrap_or_default();
        let args = rest.split(')').next().unwrap();
        match owner.as_str() {
            "renderList" => assert_eq!(args, "{ byOperator }", "renderList's call"),
            // P19.2, P22.2: a fold's bar is the operator's click too.
            "flipDay" | "flipFold" => assert_eq!(args, "{ byOperator: true }", "the bar's click"),
            other => assert_eq!(args, "", "{other} folds as if it were the operator"),
        }
    }
    assert!(calls >= 4, "applyFolds is called from renderList, flipDay, close and openMail ({calls} calls)");

    // Closing a mail (Esc, its head) keeps its day: one that showed only for this mail is remembered
    // at once, so the next poll does not fold the row just read. Folding by the bar closes without that.
    let closing = function_body(&inbox, "close");
    for needle in [
        "function close({ keepDay = true } = {})",
        "const dayWasShown = !!day && !day.day.today && dayShown(day);",
        "if (keepDay && dayWasShown && !dayShown(day)) {\n    openedDays.add(day.key);\n    saveDays();\n    applyFolds();",
    ] {
        assert!(inbox.contains(needle) && (needle.starts_with("function") || closing.contains(needle)), "close() can let a poll fold the day: lacks {needle}:\n{closing}");
    }
    let escape = function_body(&inbox, "initInbox");
    assert!(escape.contains("ev.key !== 'Escape'") && escape.contains("    close();\n    if (c) c.head.focus();"), "Esc does not close through the day-keeping close():\n{escape}");

    // Which days show: today; the open or sought mail's day; a filter or a search (unless folded by
    // hand meanwhile); otherwise only what was opened, or was today in this page load. The default
    // is the last line: an earlier day nobody opened starts folded.
    let shown = function_body(&inbox, "dayShown");
    for needle in [
        "if (g.day && g.day.today) return true;",
        "if (holdsOpenMail(g)) return true;",
        "if (foldedNow.has(g.key)) return false;",
        "if (list.filter !== 'all' || list.q) return true;",
    ] {
        assert!(shown.contains(needle), "dayShown lacks {needle}:\n{shown}");
    }
    let last = shown.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap();
    assert_eq!(last, "return openedDays.has(g.key) || wasToday.has(g.key);", "an earlier day does not start folded:\n{shown}");

    // A bar's click: the open mail of that day is closed first; a fold under a filter or a search is
    // not remembered; an opened day is.
    assert!(
        inbox.contains("const holdsOpenMail = (g) => g.cards.some((c) => c.entry && ((open && open.id === entryId(c.entry)) || focus === entryId(c.entry)));"),
        "the open or sought mail does not keep its day open"
    );
    let flip = function_body(&inbox, "flipDay");
    for needle in ["close({ keepDay: false });", "foldedNow.add(key);", "openedDays.add(key);", "openedDays.delete(key);", "wasToday.delete(key);", "saveDays();", "applyFolds({ byOperator: true });"] {
        assert!(flip.contains(needle), "flipDay lacks {needle}:\n{flip}");
    }
    // A mail opened from a notification or a «→ email» link inside a folded day becomes visible.
    let open_mail = inbox.split("export async function openMail(").nth(1).expect("openMail");
    assert!(open_mail.contains("openedDays.add(g.key);") && open_mail.contains("applyFolds();"), "openMail leaves its mail in a folded day");

    // Session memory: its key, and every storage access in the module inside a try block.
    assert!(inbox.contains("const DAYS_KEY = 'omni.mcr.inbox.days';"), "no session key for the opened days");
    assert!(function_body(&inbox, "loadDays").contains("sessionStorage.getItem(DAYS_KEY)"), "the opened days are not read back");
    assert!(function_body(&inbox, "saveDays").contains("sessionStorage.setItem(DAYS_KEY"), "the opened days are not remembered");
    assert!(inbox.matches("sessionStorage.").count() >= 2, "the opened days are not kept in sessionStorage");
    for store in ["sessionStorage.", "localStorage."] {
        for (i, _) in inbox.match_indices(store) {
            let before = &inbox[..i];
            let tried = before.rfind("try {");
            let caught = before.rfind("} catch");
            assert!(tried.is_some_and(|t| caught.is_none_or(|c| t > c)), "a {store} access in inbox.js is outside a try block: {}", inbox[i..].chars().take(40).collect::<String>());
        }
    }

    // Words and look.
    for (key, value) in [
        ("day.show", "Εμφάνιση"),
        ("day.hide", "Απόκρυψη"),
        ("day.count", "{n} email"),
        ("day.attention.one", "1 θέλει προσοχή"),
        ("day.attention.other", "{n} θέλουν προσοχή"),
        ("day.more_pages", "συνεχίζεται στην επόμενη σελίδα"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(value), "text.el.js `{key}`");
    }
    let css = assets.get("static/app.css").expect("app.css shipped");
    assert!(css.contains(".ib-day.day-bar {") && css.contains("min-height: 36px;"), "no day bar style");
    assert!(css.contains(".day-bar:focus-visible {"), "a focused day bar is not shown");
    assert!(css.contains(".day-bar[aria-expanded=\"true\"] .db-chev { transform: rotate(90deg); }"), "the chevron does not say open or folded");
    assert!(css.contains("@media (prefers-reduced-motion: reduce) { .day-bar, .day-bar .db-chev { transition: none; } }"), "the chevron turns whatever the person asked for");
}

/// P19.10: while the pointer is over the Email list, the keyboard focus is in it or a finger is on
/// it (and 3 s after), a refresh moves nothing. New mail waits in «↑ N νέα email» (never an urgent
/// one, never for more than 30 s, and it goes in when the operator leaves), a mail that left stays
/// in place, a finished row keeps its height; the operator's own acts are drawn at once, and the
/// counts come from the data, held mail included.
#[test]
fn the_list_holds_still_while_the_operator_aims() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let src = assets.get("static/inbox.js").expect("inbox.js shipped");
    let inbox = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");

    // In the list: pointer (not a finger's hover), keyboard focus, a finger and 3 s after it.
    assert!(inbox.contains("const HOLD_NEW_MS = 30000;") && inbox.contains("const TOUCH_GRACE_MS = 3000;"));
    let aim = function_body(&inbox, "inList");
    assert!(
        aim.contains("return mouseIn || touching || Date.now() < touchUntil || !!host.querySelector(':focus-visible');"),
        "the list does not know when the operator is in it:\n{aim}"
    );
    let watch = function_body(&inbox, "watchList");
    for needle in [
        "host.addEventListener('pointerenter', (ev) => { if (ev.pointerType !== 'touch') mouseIn = true; });",
        "host.addEventListener('pointerleave', (ev) => {",
        "mouseIn = false;\n    leftSoon();",
        "touchUntil = Date.now() + TOUCH_GRACE_MS;",
        "touchTimer = setTimeout(leftSoon, TOUCH_GRACE_MS + 50);",
        "host.addEventListener('focusout', () => setTimeout(leftSoon, 0));",
    ] {
        assert!(watch.contains(needle), "watchList lacks {needle}:\n{watch}");
    }
    assert!(function_body(&inbox, "initInbox").contains("watchList(listHost());"), "nobody watches the list");
    // No listener per row: every pointer listener of the module is the list's own.
    let pointer = inbox.matches("addEventListener('pointer").count();
    assert!(pointer >= 5 && watch.matches("addEventListener('pointer").count() == pointer, "pointer listeners outside watchList (one per row leaks)");
    assert!(function_body(&inbox, "leftSoon").contains("if ((renderedFrozen || tipWaits) && !inList()) renderList();"), "leaving the list does not draw what waited");

    // The frozen render: same rows, same places; new mail held unless urgent (or the operator's own).
    let list = function_body(&inbox, "renderList");
    for needle in [
        "const frozen = !byOperator && !release && shownOrder.length > 0 && inList();",
        "const e = data.get(id) || (applied.has(id) ? null : cards.get(id)?.entry);",
        "if (e.urgent || applied.has(id)) placeByDate(order, e, mode);",
        "else waiting.push(id);",
        "held = waiting;\n  holdClock();\n  paintNewBar();",
        "c.place = placeOf(c, mode, frozen && !applied.has(id));\n    paintHead(c);",
        "if (!frozen) for (const [sec, cs] of g.secs) cs.sort(sec === 'novideo' ? byAdvice : byNewest);",
        "shownOrder = [...(above ? [above] : []), ...groups.flatMap((g) => g.cards.map((c) => c.card.dataset.id))];",
    ] {
        assert!(list.contains(needle), "renderList lacks {needle}:\n{list}");
    }
    // The 30 s cap: one clock from the first held mail, then the held mail goes in.
    let clock = function_body(&inbox, "holdClock");
    assert!(
        clock.contains("if (!holdTimer) {") && clock.contains("renderList({ release: true });") && clock.contains("}, HOLD_NEW_MS);"),
        "held mail can wait for ever:\n{clock}"
    );
    // The bar: words, a live wrapper, and its click draws the held mail with the focus on the first.
    assert!(inbox.contains("const newWrap = el('div', { class: 'new-wrap', 'aria-live': 'polite' });"));
    let bar = function_body(&inbox, "paintNewBar");
    assert!(bar.contains("el('button', { class: 'new-bar', type: 'button', 'data-act': 'new-bar', onClick: showHeld })") && bar.contains("tn('inbox.new_bar', held.length)") && bar.contains("t('inbox.new_bar.show')"));
    let show = function_body(&inbox, "showHeld");
    assert!(show.contains("renderList({ byOperator: true });") && show.contains("const stop = c ? c.head : fold && fold.bar;") && show.contains("stop.focus();"), "the bar does not show the held mail:\n{show}");
    assert_eq!(words.get("inbox.new_bar.one").map(String::as_str), Some("1 νέο email"));
    assert_eq!(words.get("inbox.new_bar.other").map(String::as_str), Some("{n} νέα email"));
    assert_eq!(words.get("inbox.new_bar.show").map(String::as_str), Some("Εμφάνιση"));

    // Counts from the data: a held mail is counted on its day's bar and in the unread badge.
    assert!(list.contains("for (const e of entries) {\n    const d = perDay.get(dayOf(e))") && list.contains("Object.assign(g, perDay.get(g.key)"), "a day's counts miss its held mail");
    let load = function_body(&inbox, "loadOnce");
    assert!(load.contains("renderList({ byOperator });") && load.find("renderList(").unwrap() < load.find("updateUnreadBadge();").unwrap());

    // A row keeps its height under a refresh: it is its section's (P22.2), which `placeOf` keeps while
    // the list holds still, and nothing about the row's own state sets one.
    let sheet = &assets["static/app.css"];
    assert!(!function_body(&inbox, "paintHead").contains("compact") && !sheet.contains(".mail.compact"), "a refresh can fold a row under the operator");
    for rule in sheet.split('}').filter(|r| r.contains("min-height") && r.contains(".mail-head {")) {
        let selector = rule.rsplit_once('{').map_or("", |(s, _)| s.rsplit("*/").next().unwrap_or(s));
        assert!(!selector.contains(".mail.") && !selector.contains("data-state"), "a row's height follows its state: {selector}");
    }

    // The operator's acts are drawn at once: a filter, a search, a page, a mail opened from elsewhere,
    // and an action on a row (with the focus handed to the next row when that row leaves).
    assert!(function_body(&inbox, "loadOnce").contains("const byOperator = operatorNext;"));
    assert!(function_body(&inbox, "renderFilters").contains("onClick: () => pickFilter(key)") && function_body(&inbox, "pickFilter").contains("operatorLoad();"), "a filter waits for the operator to leave");
    assert!(function_body(&inbox, "initInbox").contains("operatorLoad();"), "a search waits for the operator to leave");
    assert!(load.contains("paintPager(data);") && function_body(&inbox, "paintPager").contains("operatorLoad();"), "a page waits for the operator to leave");
    let open_mail = inbox.split("export async function openMail(").nth(1).unwrap();
    assert!(open_mail.contains("await operatorLoad();"));
    // The act is marked when the SERVER answered, not at the click: a poll already on its way
    // returns old data and must not use the mark up. Only a load requested later (a higher request
    // number) draws the row at once; a mark expires by itself; a failed act marks nothing.
    for action in ["archiveMail", "archiveDoneMail", "unarchiveMail", "ingestMail"] {
        let body = function_body(&inbox, action);
        assert!(body.contains(") {\n  const row = actOn(button);\n  button.disabled = true;"), "{action} does not note where the focus was:\n{body}");
        let mark = body.find("markActed(row);").unwrap_or_else(|| panic!("{action} never marks its row"));
        let answer = body.find("await api(").expect("an API call");
        let caught = body.find("} catch (").expect("a catch");
        assert!(answer < mark && caught < mark || (action == "unarchiveMail" && answer < mark && mark < caught), "{action} marks its row before the server answered:\n{body}");
        assert!(body.matches("markActed(").count() == 1, "{action} marks more than once");
        let failed = &body[caught..];
        assert!(failed.contains("button.disabled = false;"), "{action} leaves its button disabled after a failure");
    }
    let act = function_body(&inbox, "actOn");
    assert!(act.contains("actedFocus = focusAddress(listHost());") && !act.contains("acted.set("), "actOn marks the row at the click:\n{act}");
    // P19.3: a receipt's end passes a request number already drawn (its data is on screen).
    assert!(inbox.contains("function markActed(id, seq = loadSeq) {") && function_body(&inbox, "markActed").contains("acted.set(id, { seq, at: Date.now() });"));
    assert!(inbox.contains("const ACTED_MS = 15000;"), "an acted mark never expires");
    assert!(
        list.contains("for (const [id, a] of [...acted]) if (Date.now() - a.at > ACTED_MS) acted.delete(id);")
            && list.contains("const applied = new Set([...acted].filter(([, a]) => shownSeq > a.seq).map(([id]) => id));"),
        "the act is not compared by request number, or never expires:\n{list}"
    );
    assert!(load.contains("const seq = ++loadSeq;") && load.contains("shownSeq = seq;"), "the drawn data's request number is not kept");
    assert!(
        // P19.2: the no-video strips' rows are placed between the two, under the same address.
        // P19.3: rows with a live receipt are drawn as it, under the same address.
        // P22.2: every surface's rows, then the surfaces, under the same address.
        list.contains("const addr = focusAddress(host) || (applied.size ? actedFocus : null);\n  for (const [box, cs] of fills) reconcile(box, withReceipts(cs.map((c) => c.card)));\n  reconcile(host, wanted);\n  restoreFocus(host, addr);"),
        "the list drops the focus, or a removed row's focus goes nowhere:\n{list}"
    );

    let css = assets.get("static/app.css").expect("app.css shipped");
    // P19.9: its focus is the desk's one ring (status.css), no ring of its own.
    assert!(css.contains(".new-bar {") && !css.contains(".new-bar:focus-visible {"), "no new-mail bar style, or a focus ring of its own");
}

/// The comment-free source of one desk module.
fn module_code(assets: &BTreeMap<String, String>, name: &str) -> String {
    let src = assets.get(&format!("static/{name}")).unwrap_or_else(|| panic!("{name} shipped"));
    src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
}

/// P19.2, P22.2: the folds. «Χωρίς βίντεο» at the end of every day, and beside it today «Τελείωσαν»:
/// one system for both, a bar each (a button with `aria-expanded`, a J/K stop), shut until asked for,
/// kept across refreshes and remembered with the days. The server's `section` says what goes in; an
/// older server's mail by the old rule. The open or sought mail and the keyboard focus show it open; a
/// refresh never shuts one that shows. Its bar counts the rows on screen, names three senders at most
/// through `el()`, and has a dot while one is unread. A filter or a search has no folds.
#[test]
fn mail_without_video_is_folded_at_the_end_of_its_day() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let inbox = module_code(&assets, "inbox.js");

    // What goes in. Strict `=== 0`: a missing count (`undefined`) is never zero.
    assert!(
        inbox.contains("const quietMail = (e) => (e.section\n  ? e.section === 'novideo'\n  : e.state === 'empty' && noJournalist(e) && e.open_links === 0 && e.other_links === 0);"),
        "the fold takes a mail the server, or the old rule, does not call quiet"
    );
    let nobody = function_body(&inbox, "noJournalist");
    assert!(nobody.contains("return e.kind !== 'manual' && e.state !== 'failed' && (!e.journalist || e.journalist === 'MCR');"), "{nobody}");
    // Links that did not come down are said on the row, with their mark; unlikely ones are not.
    let status = function_body(&inbox, "rowStatus");
    assert!(
        status.contains("if (e.open_links > 0) return { main: [sumPart('warn', tn('mail.sum.open_links', e.open_links))], more: [t('mail.sum.open_links.hint')] };"),
        "a mail with links that did not come down does not say so:\n{status}"
    );
    assert!(!status.contains("other_links"), "a front page is announced as a missed download:\n{status}");
    assert!(function_body(&inbox, "paintHead").contains("e.to_ingest, e.ingested, e.open_links, e.other_links,"), "a new count does not repaint the row");

    // One system for both folds, after the open sections, on one surface.
    assert!(inbox.contains("const FOLDS = ['finished', 'novideo'];"));
    let list = function_body(&inbox, "renderList");
    for needle in [
        "for (const sec of FOLDS) {\n      if (!g.secs.has(sec)) continue;\n      const f = foldNode(g.key, sec);",
        "fills.push([f.rows, f.cards]);\n      paintFold(f);",
        "reconcile(g.box, g.folds.map((f) => f.node));\n      wanted.push(g.box);",
        "for (const [box, cs] of fills) reconcile(box, withReceipts(cs.map((c) => c.card)));",
    ] {
        assert!(list.contains(needle), "renderList lacks {needle}:\n{list}");
    }
    let node = function_body(&inbox, "foldNode");
    for needle in [
        "let f = blocks.get(key);\n  if (f) return f;",
        "blocks.set(key, f);",
        "el('div', { class: 'fold-rows', id: `ib-${day}-${sec}`, 'data-sec': sec, hidden: true })",
        "class: 'day-bar fold-bar', type: 'button', 'aria-expanded': 'false', 'aria-controls': rows.id,",
        "'data-act': `fold-${sec}-${day}`, onClick: () => flipFold(key),",
        "navCard(bar);",
        "t(`section.${sec}`)",
        "el('section', { class: 'ib-fold', 'aria-labelledby': title.id }, el('div', { class: 'fold-line' }, bar, act), rows)",
    ] {
        assert!(node.contains(needle), "a fold lacks {needle}:\n{node}");
    }

    // Its words, from the rows on screen: `replaceChildren(…, null)` would write "null", so only nodes go in.
    let paint = function_body(&inbox, "paintFold");
    for needle in [
        "const mails = liveCards(f).map((c) => c.entry);",
        "setText(f.count, String(mails.length));",
        "const names = [...new Set(mails.map(senderName))];",
        "const parts = names.slice(0, 3).map((n, i) => el('span', {}, i ? `, ${n}` : n));\n    if (names.length > 3) parts.push(el('span', {}, ', …'));\n    f.who.replaceChildren(...parts);",
        "const unread = mails.some(isUnread);",
        "if (f.fresh.hidden === unread) f.fresh.hidden = !unread;",
        "if (n === 0 && document.activeElement === f.act) f.bar.focus({ preventScroll: true });",
    ] {
        assert!(paint.contains(needle), "a fold's bar lacks {needle}:\n{paint}");
    }
    assert!(!paint.contains(": null") && !paint.contains("innerHTML"), "a sender's name is written as text or markup:\n{paint}");
    assert!(function_body(&inbox, "senderName").contains("return e.from_name || e.from_address || t('mail.unknown_sender');"));
    // Opening a mail of the fold is the operator's act: its dot goes at once, not at the next poll.
    let opening = function_body(&inbox, "toggle");
    let seen_at = opening.find("markSeen(id);").expect("toggle marks the mail seen");
    assert!(seen_at < opening.find("if (fold) paintFold(fold);").expect("opening a mail does not repaint its fold"), "{opening}");

    // When it shows; the last line: folded by default.
    let shown = function_body(&inbox, "foldShown");
    assert!(shown.contains("if (holdsOpenMail(f) || holdsFocus(f)) return true;"), "{shown}");
    assert_eq!(shown.lines().map(str::trim).rfind(|l| !l.is_empty()), Some("return openedDays.has(f.key);"), "a fold does not start shut:\n{shown}");
    let fold = function_body(&inbox, "applyFold");
    for needle in [
        "const wasShown = f.bar.isConnected && f.bar.getAttribute('aria-expanded') === 'true';",
        "if (wasShown && !show && !byOperator) {\n    openedDays.add(f.key);\n    remembered = true;\n    show = true;",
        "if (f.rows.hidden === show) f.rows.hidden = !show;",
    ] {
        assert!(fold.contains(needle), "a refresh can shut a showing fold: {needle}:\n{fold}");
    }
    let folds = function_body(&inbox, "applyFolds");
    let at = folds.find("for (const f of g.folds) if (applyFold(f, byOperator)) remembered = true;").expect("applyFolds never touches the folds");
    assert!(at < folds.find("if (g.day.today) continue;").unwrap(), "today's folds are never folded or shown");
    let flip = function_body(&inbox, "flipFold");
    for needle in [
        "if (open && f.cards.some((c) => c.card.dataset.id === open.id)) close({ keepDay: false });",
        "openedDays.delete(key);", "openedDays.add(key);", "saveDays();", "applyFolds({ byOperator: true });",
    ] {
        assert!(flip.contains(needle), "flipFold lacks {needle}:\n{flip}");
    }
    let closing = function_body(&inbox, "close");
    assert!(
        closing.contains("const foldWasShown = !!fold && foldShown(fold);\n  open = null;")
            && closing.contains("if (keepDay && foldWasShown && !foldShown(fold)) {\n    openedDays.add(fold.key);"),
        "closing a mail of a fold lets a poll shut it:\n{closing}"
    );
    let open_mail = inbox.split("export async function openMail(").nth(1).expect("openMail");
    assert!(open_mail.contains("if (f) {\n    openedDays.add(f.key);"), "openMail leaves its mail in a shut fold");

    for (key, value) in [
        ("section.finished", "Τελείωσαν"),
        ("section.novideo", "Χωρίς βίντεο"),
        ("mail.new", "Νέο"),
        ("mail.unknown_sender", "Άγνωστος αποστολέας"),
        ("mail.sum.open_links.one", "1 σύνδεσμος δεν κατέβηκε"),
        ("mail.sum.open_links.other", "{n} σύνδεσμοι δεν κατέβηκαν"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(value), "text.el.js `{key}`");
    }
    let css = &assets["static/app.css"];
    let line = css.split("\n.fold-line {").nth(1).and_then(|s| s.split('}').next()).expect("no fold style");
    assert!(line.contains("min-height: 44px;"), "{line}");
    assert!(css.contains(".day-bar.fold-bar > .fold-who { flex: 0 1 auto; min-width: 0;"), "the names do not take the ellipsis");
}

/// P22.2: today, under «Όλα» with no search, is grouped by what each mail needs, in the owner's order:
/// four open sections, then the two folds. The server's `section` decides; entries without it (an older
/// server) give the days of 1.3.0; a filter or a search gives plain days. The entry's `today` flag, not
/// the day of `at`, puts a mail in today, and a day is one group however its rows come in: a mail of
/// yesterday that MCR retried today would otherwise split today in two around one shared header node.
/// Negative controls: `dayOf` back to `dayKey(e.at)` → fails; 'ready' before 'active' → fails.
#[test]
fn today_is_grouped_by_what_each_mail_needs() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let inbox = module_code(&assets, "inbox.js");

    assert!(inbox.contains("const SECTIONS = ['needs', 'ask', 'active', 'ready'];"), "the sections' order");
    let mode = function_body(&inbox, "listMode");
    assert!(
        mode.contains("if (list.filter !== 'all' || list.q) return 'plain';\n  return entries.every((e) => e.section) ? 'sections' : 'days';"),
        "sections under a filter, or without the server's `section`:\n{mode}"
    );
    let home = function_body(&inbox, "homeOf");
    for needle in [
        "const day = dayOf(e);",
        "if (mode === 'plain') return { day, sec: 'all' };",
        "if (mode === 'sections' && day === dayKey(new Date())) {",
        "return { day, sec: quietMail(e) ? 'novideo' : 'all' };",
        // A section the page does not know is shown among what needs MCR, never hidden.
        "SECTIONS.includes(e.section) || FOLDS.includes(e.section) ? e.section : 'needs'",
    ] {
        assert!(home.contains(needle), "homeOf lacks {needle}:\n{home}");
    }

    // Today by the server's flag; one group, so one header, per day.
    assert!(inbox.contains("const dayOf = (e) => (e.today ? dayKey(new Date()) : dayKey(e.at));"), "a retried mail of yesterday leaves today");
    let list = function_body(&inbox, "renderList");
    for needle in [
        "const days = new Map();",
        "let g = days.get(c.place.day);\n    if (!g) {",
        "const groups = [...days.values()].sort(",
        "for (const sec of [...SECTIONS, 'all']) {\n      if (!g.secs.has(sec)) continue;",
        "if (isToday && mode === 'sections' && !g.blocks.length) wanted.push(calmNode());",
        "paintDay(g, isToday ? t('day.today') : dayLabel(g.at),",
    ] {
        assert!(list.contains(needle), "renderList lacks {needle}:\n{list}");
    }
    assert_eq!(list.matches("wanted.push(g.day.node);").count(), 1, "a day's header is drawn more than once");
    // Such a row says its day in its time: «χθες 22:10», an older one «19/12 22:10»; 24-hour, always.
    let time = function_body(&inbox, "timeIn");
    assert!(time.contains("if (key === 'none' || key === day) return hhmm(at);") && time.contains("key === yesterday ? t('day.yesterday.short')"), "{time}");
    assert!(function_body(&inbox, "paintHead").contains("const time = timeIn(e.at, c.place ? c.place.day : dayOf(e));"));
    let clock = function_body(&inbox, "hhmm");
    assert!(clock.contains("`${p(d.getHours())}:${p(d.getMinutes())}`"), "the time follows the browser's habit:\n{clock}");

    // Each section is a region named by its heading; the panel, not the row, is the surface.
    let block = function_body(&inbox, "rowsBlock");
    assert!(block.contains("el('h2', { class: 'sec-title', id: `sec-${day}-${sec}` }, t(`section.${sec}`))") && block.contains("el('section', { class: 'ib-sec', id: `ib-${day}-${sec}`, 'aria-labelledby': title.id }"), "{block}");
    let css = &assets["static/app.css"];
    assert!(css.contains(".ib-panel > * + *, .fold-rows > * { border-top: 1px solid var(--line-soft); }") && css.contains("  border-radius: 14px;"), "a section is not one surface with hairlines");
    let row = css.split("\n.mail {").nth(1).and_then(|s| s.split('}').next()).expect("the row");
    assert!(!row.contains("border") && !row.contains("background"), "a row has a box of its own again: {row}");
    // Colour is rationed: the stripe only on what needs MCR.
    assert!(css.contains("\n.mail.needs::before { background: var(--warn); }") && !css.contains(".mail.row-done"), "a row that needs nothing is coloured");
    assert!(inbox.contains("const needsMcr = (e) => (e.section ? e.section === 'needs' : NEEDS_MCR.has(e.state));"));
    // Rows of a section are as high whatever they say, so a refresh never moves the ones under them.
    assert!(css.contains("min-height: 46px;") && css.contains(".ib-panel[data-sec=\"needs\"] .mail-head { min-height: 58px; }"), "a row's height follows its state");
    // The preview is for the eye: the row's name stays short.
    assert!(function_body(&inbox, "subjectLine").contains("el('span', { class: 'mail-preview', 'aria-hidden': 'true' }, preview)"));

    for (key, value) in [
        ("section.needs", "Θέλουν εσάς"),
        ("section.ask", "Ίσως ζητούν κάτι"),
        ("section.ask.hint", "δεν βρέθηκε βίντεο, αλλά το κείμενο μιλά για υλικό"),
        ("section.active", "Σε εξέλιξη"),
        ("section.ready", "Έτοιμα για ingest"),
        ("inbox.calm", "Τίποτα δεν περιμένει εσάς."),
        ("day.yesterday.short", "χθες"),
        ("mail.need.check", "Θέλει έλεγχο"),
        ("mail.need.check.some.other", "{n} από {total} θέλουν έλεγχο"),
        ("mail.need.manual", "Κατέβασμα με το χέρι"),
        ("mail.need.approval", "Για έγκριση"),
        ("mail.sum.ready", "{n}/{total} έτοιμα"),
        ("mail.sum.in_dalet", "στο Dalet"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(value), "text.el.js `{key}`");
    }
    // The words whose keys are built at run time.
    for need in ["failed", "approval", "check", "manual"] {
        for form in ["", ".some.one", ".some.other"] {
            assert!(words.contains_key(&format!("mail.need.{need}{form}")), "no `mail.need.{need}{form}`");
        }
    }
}

/// P22.2 with P19.10 and P19.3: while the list holds still, while its receipt stands in its place and
/// while it is open, a row keeps the place it has; but a mail that needs MCR never stays hidden in a
/// shut fold.
/// Negative control: the `mustShow` line removed → fails.
#[test]
fn a_mail_that_needs_mcr_is_never_hidden_in_a_fold() {
    let assets = all_assets();
    let inbox = module_code(&assets, "inbox.js");
    let place = function_body(&inbox, "placeOf");
    let returns: Vec<&str> = place.lines().map(str::trim).filter(|l| l.contains("return ")).collect();
    assert_eq!(
        returns,
        [
            "if (!keeps || !c.place || c.place.mode !== mode) return { ...home, mode };",
            "if (fold && fold.rows.hidden && mustShow) return { ...home, mode };",
            "return c.place;",
        ],
        "{place}"
    );
    assert!(place.contains("const keeps = still || keptInPlace(id) || (!!open && open.id === id);"), "a receipt or the open mail moves:\n{place}");
    assert!(place.contains("const fold = FOLDS.includes(c.place.sec) ? blocks.get(`${c.place.day}:${c.place.sec}`) : null;"), "{place}");
    assert!(place.contains("const mustShow = c.entry.section ? needsMcr(c.entry) : !quietMail(c.entry);"), "{place}");
    // A receipt that goes with the focus in it hands it to the nearest row, also of the next section.
    let undo = module_code(&assets, "undo.js");
    let around = function_body(&undo, "around");
    assert!(around.contains("node.closest('.ib-list')") && around.contains("compareDocumentPosition"), "the focus is lost at a section's end:\n{around}");
}

/// P22.2: the recommended rejection. The row's button says it, and sends `advised: true`, only where the
/// server gave an advice; E presses the same button; the menu's line stays the operator's own act. The
/// fold's «Απόρριψη N προτεινόμενων» sends exactly the sure mails on screen, N of them; the answer says
/// how many stayed, and «Αναίρεση» lists again only the ones that went.
/// Negative controls: `.sure` dropped from `foldKeys` → fails; `advised` sent always → fails.
#[test]
fn the_recommended_rejection_says_what_it_does() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let inbox = module_code(&assets, "inbox.js");

    let button = function_body(&inbox, "rejectButton");
    for needle in [
        "const advised = !!e.advice;",
        "class: advised ? 'btn btn-advised' : 'btn btn-quiet'",
        "note: t(`mail.advice.${e.advice.code}`)",
        "onClick: (ev) => archiveMail(ev.currentTarget, e.key, null, advised),",
        "}, t(advised ? 'mail.reject.advised' : 'mail.archive.button'));",
    ] {
        assert!(button.contains(needle), "the row's «Απόρριψη» lacks {needle}:\n{button}");
    }
    assert!(function_body(&inbox, "archiveMail").contains("api('/api/mails/archive', { method: 'POST', body: { key, advised } })"));
    assert!(function_body(&inbox, "archiveMail").starts_with("button, key, rule = null, advised = false) {"), "a rejection is recorded as advised by default");
    assert_eq!(inbox.matches("null, advised)").count(), 1, "another control says it was the desk's advice");
    assert!(function_body(&inbox, "rowStatus").contains("if (e.advice) return { main: [t(`mail.advice.${e.advice.code}`)] };"), "the row does not say why");
    for code in ["bulk", "sender_history", "no_video_found", "outside_no_link"] {
        assert!(words.contains_key(&format!("mail.advice.{code}")), "no words for the advice {code}");
    }

    let keys = function_body(&inbox, "foldKeys");
    assert!(
        keys.contains("const mails = liveCards(f).map((c) => c.entry).filter((e) => e.kind === 'mail');")
            && keys.contains("return mails.filter((e) => e.advice && e.advice.sure).slice(0, MAX_ADVISED).map((e) => e.key);"),
        "the button names mail that is not on screen, or not sure:\n{keys}"
    );
    // A mail in the open fold may be ready again («Αναίρεση ingest»): it never goes with the finished ones.
    assert!(keys.contains("return mails.filter((e) => e.section === 'finished').map((e) => e.key);"), "{keys}");
    // A rejection or an archive taken back builds the row's buttons again: they were off.
    for undone in ["archiveMail", "archiveDoneMail"] {
        let body = function_body(&inbox, undone);
        assert!(body.contains("freshSlot(row);\n    afterAction();\n  }, answerAt(row));"), "{undone}: dead buttons after «Αναίρεση»");
    }
    let paint = function_body(&inbox, "paintFold");
    assert!(paint.contains("const n = foldKeys(f).length;") && paint.contains("tn('mail.advised.button', n)"), "N is not what is sent:\n{paint}");
    let all = function_body(&inbox, "dismissAdvised");
    let sent = all.find("api('/api/mails/dismiss-advised', { method: 'POST', body: { keys } })").expect("not sent");
    assert!(all.find("const keys = foldKeys(f);").is_some_and(|k| k < sent), "{all}");
    for needle in [
        "if (f.act.getAttribute('aria-busy') === 'true') return;",
        "for (const key of done) markActed(`mail:${key}`);",
        "undoBatch(done, [tn('mail.advised.done', done.length), left].filter(Boolean).join(' · '));",
    ] {
        assert!(all.contains(needle), "dismissAdvised lacks {needle}:\n{all}");
    }
    assert!(function_body(&inbox, "undoBatch").contains("api('/api/mails/unarchive-batch', { method: 'POST', body: { keys } })"));
    assert!(inbox.contains("const byAdvice = (a, b) => (b.entry.advice ? 1 : 0) - (a.entry.advice ? 1 : 0) || byNewest(a, b);"), "the advised rows are not first");

    // The record of a rejection, in «Αρχειοθετημένα».
    let record = function_body(&inbox, "archivedText");
    assert!(record.contains("if (!d) return t('mail.archived.badge');") && record.contains("if (d.advised) return t('mail.dismissed.advised',") && record.contains("return t('mail.dismissed.by', { at, who });"), "{record}");
    for (key, value) in [
        ("mail.reject.advised", "Απόρριψη · δεν είναι βίντεο"),
        ("mail.advised.button.other", "Απόρριψη {n} προτεινόμενων"),
        ("mail.advised.skipped.other", "{n} έμειναν: άλλαξαν στο μεταξύ"),
        ("mail.advice.bulk", "μαζικό email"),
        ("mail.dismissed.advised", "Απορρίφθηκε {at} · πρόταση: {why}"),
        ("mail.dismissed.by", "Απορρίφθηκε {at} από {who}"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(value), "text.el.js `{key}`");
    }
}

/// P22.2: the suggested rule is one line at most, above the sections; it never comes under the
/// operator's hands (P19.10) and makes no rule by itself. Yes: the one-click rule with its undo; what
/// would change: the rule dialog, filled in; no: the server remembers.
/// Negative control: a node per suggestion instead of `tips[0]` → fails.
#[test]
fn one_rule_is_suggested_at_most() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let inbox = module_code(&assets, "inbox.js");

    let line = function_body(&inbox, "tipNode");
    assert!(line.contains("const want = on ? tips[0] || null : null;") && !line.contains(".map("), "more than one suggestion can show:\n{line}");
    assert!(line.contains("tipWaits = inList();\n  if (!tipWaits) tip = { s: want, sig, node: makeTip(want) };"), "a suggestion comes under the pointer:\n{line}");
    let list = function_body(&inbox, "renderList");
    assert!(list.contains("const tipped = tipNode(mode === 'sections');\n  if (tipped) wanted.push(tipped);"), "{list}");
    assert_eq!(inbox.matches("makeTip(").count(), 2, "the line is made elsewhere too");

    let load = function_body(&inbox, "loadTips");
    assert!(load.contains("api('/api/mails/suggestions')"));
    assert!(function_body(&inbox, "initInbox").contains("loadTips();"));
    assert!(function_body(&inbox, "archiveMail").contains("if (!rule) offerTip(r?.suggestion);") && function_body(&inbox, "dismissAdvised").contains("offerTip(r?.suggestion);"), "a rejection's answer is not used");

    let make = function_body(&inbox, "makeTip");
    assert!(!make.contains("api(") && make.contains("el('b', { title: s.sender }, s.sender_name || s.sender)"), "{make}");
    let yes = function_body(&inbox, "acceptTip");
    assert!(yes.contains("await saveSenderRule({ key: s.last_key, from_address: s.sender }, false, s.phrase);") && yes.contains("dropTip(s);\n    ruleReceipt(saved.rule);"), "{yes}");
    let what = function_body(&inbox, "previewTip");
    assert!(what.contains("ignoreNext({ key: s.last_key, from_address: s.sender }, s.phrase || '')"), "{what}");
    let dialog = function_body(&inbox, "ignoreNext");
    assert!(dialog.contains("if (phrase !== null) subject.value = phrase;\n  preview(phrase === null);"), "the dialog asks for its own proposal over the suggestion's phrase:\n{dialog}");
    let no = function_body(&inbox, "declineTip");
    assert!(no.contains("api('/api/mails/suggestions/decline', { method: 'POST', body: { sender: s.sender, phrase: s.phrase || null } })"), "{no}");
    // It replaces the page's own count of rejections and the offer on the receipt.
    for old in ["countReject", "ruleOffer(", "ignoreSenderLater"] {
        assert!(!inbox.contains(old), "the page still counts rejections itself: {old}");
    }
    assert!(!module_code(&assets, "undo.js").contains("extra"), "a receipt still carries a second offer");
    for key in ["mail.tip", "mail.tip.phrase"] {
        let text = &words[key];
        assert_eq!(text.matches("{name}").count(), 1, "`{key}` has no one place for the bold name");
        assert!(text.contains("Απορρίψατε {n} email από {name}") && text.ends_with("Να αγνοούνται από εδώ και πέρα;"), "{text}");
    }
    assert!(words["mail.tip.phrase"].contains("με θέμα «{phrase}»"));
}

/// P22.2: the pager follows the server's `pages`. Page 1 of «Όλα» holds the whole of today, however
/// long, so «Εμφανίζονται a–b» counts from today's sections: with 35 mails today and pages of 20, page 1
/// is 1–35, page 2 is 36–55.
/// Negative control: `Math.max(today, size)` → `size` → fails.
#[test]
fn the_pager_counts_a_long_first_page() {
    let assets = all_assets();
    let inbox = module_code(&assets, "inbox.js");
    let pager = function_body(&inbox, "paintPager");
    assert!(pager.contains("pageCount = data.pages || Math.max(1, Math.ceil(total / size));"), "the pages are not the server's:\n{pager}");
    assert!(pager.contains("pageRange({ ...data, total, per_page: size, whole: list.filter === 'all' && !list.q })"), "{pager}");
    let range = function_body(&inbox, "pageRange");
    for needle in [
        "const today = whole && sections ? Object.values(sections).reduce((a, b) => a + b, 0) : 0;",
        "const before = page <= 1 ? 0 : Math.max(today, size) + (page - 2) * size;",
        "return { first: Math.min(before + 1, total), last: Math.min(before + rows.length, total) };",
    ] {
        assert!(range.contains(needle), "the shown range is wrong when page 1 is long: {needle}\n{range}");
    }
    // The last day of a page says that it goes on, by the same count.
    assert!(function_body(&inbox, "renderList").contains("const more = list.page < pageCount;"));
    let load = function_body(&inbox, "loadOnce");
    assert!(load.find("paintPager(data);").unwrap() < load.find("renderList({ byOperator });").unwrap(), "{load}");
}

/// P12.9: sound. One volume, a switch per event (delivered, needs a person, health, held video),
/// a test button per sound, and a reminder repeated every N minutes while something has waited
/// longer than N minutes; all stored in this browser. Each event plays its own sound, a switched
/// off event stays quiet, and the old on/off choice («Σίγαση») still means silence.
#[test]
fn the_desk_sounds_are_chosen_per_browser() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let code = |module: &str| -> String {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let sound = code("sound.js");
    let notify = code("notify.js");

    // The four events, each with a sound, a switch (on by default) and words.
    assert!(sound.contains("export const EVENTS = ['delivered', 'person', 'health', 'held'];"), "the events changed");
    let defaults = sound.split("const DEFAULTS = {").nth(1).and_then(|s| s.split("};").next()).expect("DEFAULTS");
    for event in ["delivered", "person", "health", "held"] {
        assert!(defaults.contains(&format!("  {event}: true,")), "the `{event}` sound is off by default");
        assert!(sound.contains(&format!("  {event}: (start) => {{")), "the `{event}` event has no sound");
        assert!(words.contains_key(&format!("sound.event.{event}")), "the `{event}` switch has no words");
    }
    assert!(sound.contains("  remind: (start) => {"), "the reminder has no sound");
    // A switched-off event, or the sound switched off, plays nothing.
    let play = function_body(&sound, "play");
    assert!(play.contains("if (!prefs.on) return false;"), "the sound plays while switched off");
    assert!(play.contains("kind === 'remind' ? !prefs.remind : !prefs[kind]"), "a switched-off event still plays");
    // Stored in this browser; a broken value is made safe; the old «Σίγαση» stays silent.
    assert!(sound.contains("localStorage.setItem(PREF_KEY, JSON.stringify(prefs))"), "the settings are not kept in this browser");
    assert!(sound.contains("sanitize({ on: localStorage.getItem(OLD_KEY) !== 'off' })"), "the old mute is forgotten");
    let sanitize = function_body(&sound, "sanitize");
    assert!(sanitize.contains("Math.min(100, Math.max(0, volume))"), "the volume is not kept within 0..100");
    assert!(sanitize.contains("Math.min(REMIND_MAX, Math.max(REMIND_MIN, mins))"), "the reminder's minutes are not bounded");
    // One volume, through one gain every note goes through.
    assert!(sound.contains("osc.connect(amp).connect(master);") && sound.matches("ctx.destination").count() == 1, "a note bypasses the volume");
    assert!(sound.contains("master.gain.value = gainOf(prefs.volume)"), "the volume is not applied");
    // The window: volume, a switch and a «Δοκιμή» per event, the reminder's minutes.
    let form = function_body(&sound, "settingsForm");
    assert!(form.contains("type: 'range'") && form.contains("type: 'number'"), "no volume or no minutes in the settings");
    assert!(form.contains("EVENTS.map((kind) => el('div', { class: 'snd-row' }, check(kind, t(`sound.event.${kind}`)), testButton(kind)))"), "an event has no switch or no test");
    assert!(form.contains("check('remind'") && form.contains("testButton('remind')"), "the reminder has no switch or no test");
    // «Δοκιμή» plays at the chosen volume even when the event is switched off.
    assert!(function_body(&sound, "testButton").contains("onClick: () => { unlock(); sound(kind); }"), "the test button obeys the switches");
    assert!(code("notify.js").contains("onClick: () => openSoundSettings(),"), "the header's sound button does not open the settings");

    // notify.js: every event plays its own sound, and has no audio of its own.
    assert!(!notify.contains("AudioContext") && !notify.contains("createOscillator"), "notify.js plays sound behind sound.js");
    let watch = function_body(&notify, "watchStatus");
    for needle in ["play('person')", "play('held')", "play('health')", "tn('notify.held', diff.newlyHeld)", "remind(data);"] {
        assert!(watch.contains(needle), "watchStatus lost {needle}");
    }
    assert!(function_body(&notify, "serviceDown").contains("play('health')"), "a silent outage");
    assert!(function_body(&notify, "announce").contains("play(allOk ? 'delivered' : 'person')"), "a finished mail plays the wrong sound");
    // A held video is its own news, not «needs a person».
    let diff = function_body(&notify, "diffStatus");
    assert!(diff.contains("personCount(next.queue) - personCount(prev.queue)") && diff.contains("next.queue.approval || 0) - (prev.queue.approval || 0)"), "held videos are not told apart");
    assert!(!function_body(&notify, "personCount").contains("approval"), "a held video counts as needing a person");

    // The reminder: due after N minutes of waiting, then again only every N minutes.
    let due = function_body(&notify, "remindDue");
    assert!(due.contains("if (oldestAt === null || !Number.isFinite(oldestAt)) return false;"), "an unknown wait reminds");
    assert!(due.contains("return now - oldestAt >= span && (!last || now - last >= span);"), "the reminder does not wait N minutes, or repeats faster");
    let remind = function_body(&notify, "remind");
    assert!(remind.contains("if (personCount(q) === 0) { lastRemind = 0; return; }"), "the reminder does not start afresh when nothing waits");
    assert!(remind.contains("if (!p.on || !p.remind) return;"), "the reminder ignores its switch");
    // P19.7b (rewritten): no list is fetched any more; the wait is today's, from the status answer
    // (`oldest_today_at`, which leaves out held videos: P12.14 gives them their own reminder).
    assert!(remind.contains("oldestAt: oldestTodayAt(q)") && !remind.contains("api("), "the reminder fetches a list:\n{remind}");
    let oldest = function_body(&notify, "oldestTodayAt");
    assert!(oldest.contains("typeof q.oldest_today_at === 'string' ? Date.parse(q.oldest_today_at) : NaN") && oldest.contains("return Number.isFinite(at) ? at : null;"), "a missing time is taken as some time");
    // P19.12 (rewritten): it says how many wait and how long the oldest has (`news_is_not_an_error`).
    assert!(words["notify.remind.other"].contains("{n} βίντεο") && words["notify.remind.other"].ends_with("{age}"), "the reminder does not say how long");
}

/// P12.10: only desk work on the desk. Four tabs; adding a link is a side panel opened by a
/// button; the broadcast specification and the shortcuts are in a «Βοήθεια» menu; the journalists
/// are not edited on the desk; every word of mcr.html and user.html comes from the dictionary; and
/// «Να το θυμάμαι για αυτή τη διεύθυνση» appears only when the server says the sender is not on
/// the roster (a server without `sender_on_roster` shows no button).
#[test]
fn only_desk_work_on_the_desk() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let greek = |s: &str| s.chars().any(|c| ('\u{0370}'..='\u{03FF}').contains(&c));
    let code = |module: &str| -> String {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    // Markup without its comments (they may span lines).
    let markup = |page: &str| -> String {
        let html = assets.get(page).unwrap_or_else(|| panic!("{page} shipped"));
        let mut out = String::new();
        let mut rest = html.as_str();
        while let Some(at) = rest.find("<!--") {
            out.push_str(&rest[..at]);
            rest = rest[at..].split_once("-->").map(|(_, r)| r).unwrap_or("");
        }
        out.push_str(rest);
        out
    };

    // Every word of both pages by key, and every key in the dictionary.
    for page in ["mcr.html", "user.html"] {
        let html = markup(page);
        for line in html.lines() {
            assert!(!greek(line), "{page} keeps Greek text of its own: {}", line.trim());
        }
        for attr in ["data-t=\"", "data-t-aria-label=\"", "data-t-placeholder=\"", "data-t-title=\""] {
            for key in html.split(attr).skip(1).filter_map(|s| s.split('"').next()) {
                assert!(words.contains_key(key), "{page} asks for `{key}`, which text.el.js does not have");
            }
        }
    }
    assert!(code("user.js").contains("\napplyText();"), "user.html's words are never filled");

    // Four tabs; no journalists and no add-a-link tab; no specification tab or modal.
    let page = markup("mcr.html");
    let tabs: Vec<&str> = page.split("data-tab=\"").skip(1).filter_map(|s| s.split('"').next()).collect();
    assert_eq!(tabs, ["email", "queue", "review", "completed"], "the desk's tabs");
    let mcr = code("mcr.js");
    assert!(mcr.contains("const TABS = ['email', 'queue', 'review', 'completed'];"), "mcr.js still knows other tabs");
    for gone in ["tab-journalists", "journalist-form", "journalists-body", "tab-manual", "specs-modal", "specs-btn"] {
        assert!(!page.contains(gone), "mcr.html still has {gone}");
        assert!(!mcr.contains(gone), "mcr.js still uses {gone}");
    }
    // The journalists are edited on the administration page, not here.
    assert!(!mcr.contains("api('/api/journalists', {") && !mcr.contains("/api/journalists/${"), "the desk still edits the journalists");

    // «+ Προσθήκη συνδέσμου»: a button that opens the side panel holding the form.
    assert!(page.contains("id=\"add-btn\" aria-expanded=\"false\" aria-controls=\"add-panel\""), "no add button for the panel");
    let panel = page.split("<aside id=\"add-panel\"").nth(1).and_then(|s| s.split("</aside>").next()).expect("the add panel");
    assert!(panel.contains("id=\"manual-form\"") && panel.contains("id=\"add-close\""), "the form or its close is not in the panel");
    assert!(function_body(&mcr, "openAdd").contains("document.getElementById('m-url').focus();"), "opening the panel leaves the focus behind");
    let close = function_body(&mcr, "closeAdd");
    assert!(close.contains("addPanel.hidden = true;") && close.contains("if (hadFocus) addButton.focus();"), "closing the panel loses the focus");
    assert!(mcr.contains("addPanel.addEventListener('keydown', (ev) => {\n  if (ev.key !== 'Escape') return;"), "Escape does not close the panel");
    let submit = mcr.split("getElementById('manual-form').addEventListener('submit'").nth(1).and_then(|s| s.split("\n});").next()).expect("submit");
    assert!(submit.contains("closeAdd();\n    switchTab('queue');"), "after adding, the panel stays and the queue is not shown");

    // «Βοήθεια»: a menu button with the specification and the shortcuts.
    assert!(page.contains("id=\"help-btn\" aria-haspopup=\"menu\" aria-expanded=\"false\" aria-controls=\"help-menu\""), "no help menu button");
    let menu = page.split("id=\"help-menu\"").nth(1).and_then(|s| s.split("</div>").next()).expect("the help menu");
    assert!(menu.contains("role=\"menu\""), "the help menu is not a menu");
    for item in ["id=\"help-specs\"", "id=\"help-keys\"", "id=\"help-board\""] {
        assert!(menu.contains(item), "the help menu lacks {item}");
    }
    assert!(menu.matches("role=\"menuitem\"").count() == 3, "the help menu's items are not menu items");
    for key in ["'ArrowDown'", "'ArrowUp'", "'Home'", "'End'", "'Escape'", "'Tab'"] {
        assert!(mcr.contains(&format!("ev.key === {key}")), "the help menu ignores {key}");
    }
    let rows = mcr.split("const SPEC_ROWS = [").nth(1).and_then(|s| s.split("];").next()).expect("SPEC_ROWS");
    for row in ["video", "bitrate", "size", "scan", "chroma", "audio_layout", "audio", "channels", "wrap"] {
        assert!(rows.contains(&format!("'{row}'")), "the specification lost its `{row}` line");
        assert!(words.contains_key(&format!("spec.{row}")) && words.contains_key(&format!("spec.{row}.value")), "no words for `{row}`");
    }
    assert!(code("keys.js").contains("export function showShortcuts()"), "the shortcuts cannot be opened from the menu");

    // «Να το θυμάμαι για αυτή τη διεύθυνση».
    let inbox = code("inbox.js");
    let offer = function_body(&inbox, "rememberOffer");
    assert!(offer.contains("if (d.sender_on_roster !== false) return null;"), "the button shows without the server saying the sender is unknown");
    assert!(offer.contains("d.kind === 'manual'") && offer.contains("d.outcome === 'FAILED'"), "a link added by hand or a failed mail offers it");
    assert!(offer.contains("d.journalist === 'MCR'") && offer.contains("!d.from_address"), "it is offered for MCR or without an address");
    assert!(offer.contains("return { surname: d.journalist, address: d.from_address };"), "the offer names the wrong journalist or address");
    let remember = function_body(&inbox, "rememberSender");
    let ask = remember.find("await confirmDialog({").expect("it does not ask first");
    let post = remember.find("api('/api/mails/remember-sender', { method: 'POST', body: { key, surname: offer.surname } })").expect("the contract's request");
    assert!(ask < post, "it remembers before asking");
    assert!(remember.contains("e.code === 'ADDRESS_TAKEN' ? t('mail.remember.taken', offer)"), "an address of another journalist is not explained");
    assert!(remember.contains("r.already ? 'mail.remember.already' : 'mail.remember.done'"), "an address already known is announced as new");
    assert!(function_body(&inbox, "metaNode").contains("const offer = rememberOffer(d);"), "the open mail never offers it");
    assert_eq!(words["mail.remember.button"], "Να το θυμάμαι για αυτή τη διεύθυνση");
}

/// P12.11: no page builds a file name itself. Every preview (the add panel, /user, the rename)
/// asks `/api/slug-preview`, debounced, dropping an answer to older fields; the article offers
/// show the name the server composed for them.
#[test]
fn every_file_name_preview_comes_from_the_server() {
    let assets = all_assets();
    let code = |module: &str| -> String {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    // Nothing joins the parts in the page: `${…}_${…}_${…}` is how a page guessed a name.
    for module in ["desk.js", "mcr.js", "inbox.js", "approval.js", "user.js"] {
        let src = code(module);
        assert!(!src.contains("}_${"), "{module} builds a file name of its own");
        assert!(!src.contains(".toUpperCase()}"), "{module} guesses the upper-case form of a name");
    }
    let desk = code("desk.js");
    assert!(function_body(&desk, "slugPreview").contains("api(`/api/slug-preview?${params}`)"), "the desk's preview is not the server's");
    let mcr = code("mcr.js");
    let manual = function_body(&mcr, "showManualPreview");
    assert!(manual.contains("await slugPreview({ index, journalist, keyword })"), "the add panel's preview is not the server's");
    assert!(manual.contains("setTimeout(") && manual.contains("if (mine === manualAsked)"), "the add panel's preview is not debounced or keeps stale answers");
    assert!(mcr.contains("(job.offer_slugs || {})[offer.index_str]"), "the offers do not show the composed name");
    let user = code("user.js");
    let preview = function_body(&user, "showSlugPreview");
    assert!(preview.contains("api(`/api/slug-preview?${params}`)") && preview.contains("if (mine !== previewAsked) return;"), "/user has no server preview");
    assert!(preview.contains("index: many ? `${index}A` : index"), "/user's preview of several links is not the first one's name");
    assert!(assets.get("user.html").unwrap().contains("id=\"slug-preview\" aria-live=\"polite\""), "/user has no place for the preview");
}

/// P12.12: /user. The progress bar only while the system works on a job (never on one that
/// waits for MCR); PROBE and VERIFY read differently; the 20-link limit is the server's and is
/// checked in the page before anything is sent; Escape closes the password window; no
/// «Ανανέωση» button (the list follows the server by itself).
#[test]
fn the_journalists_page_says_what_is_true() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let src = assets.get("static/user.js").expect("user.js shipped");
    let user: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");

    let card = function_body(&user, "jobCard");
    assert!(card.contains("const working = job.status === 'PENDING' || job.status === 'RUNNING';"), "the bar's condition changed");
    assert!(card.contains("working && el('div', { class: 'progress' },"), "a job waiting for MCR shows a progress bar");

    assert_ne!(words["user.stage.PROBE"], words["user.stage.VERIFY"], "two steps read the same");

    let server = include_str!("../src/user_jobs.rs");
    let max = server.split("const MAX_LINKS: usize = ").nth(1).and_then(|s| s.split(';').next()).expect("the server's limit");
    assert!(user.contains(&format!("const MAX_LINKS = {max};")), "the page's link limit is not the server's ({max})");
    let submit = user.split("getElementById('submit-form').addEventListener('submit'").nth(1).expect("submit");
    let check = submit.find("if (multi.checked && linksOf().length > MAX_LINKS) {").expect("the limit is not checked before sending");
    assert!(check < submit.find("await postSubmit(body)").unwrap(), "the list is sent before the limit is checked");
    assert!(words["user.links.over"].contains("{max}"), "the message does not say the limit");

    let close = function_body(&user, "closePassword");
    assert!(close.contains("passwordButton.focus();") && close.contains("getElementById('password-form').reset();"), "closing the password window keeps what was typed or loses the focus");
    assert!(user.contains("if (e.key !== 'Escape' || modal.hidden) return;"), "Escape does not close the password window");
    assert!(function_body(&user, "openPassword").contains("getElementById('pw-current').focus();"), "the password window opens without the focus");

    let page = assets.get("user.html").unwrap();
    assert!(!page.contains("refresh-btn") && !user.contains("refresh-btn"), "the «Ανανέωση» button is still there");
    assert!(page.contains("id=\"urls-count\" aria-live=\"polite\""), "the link count has no place");
}

/// P12.13: the wall board. Read-only (it only asks: no button, no POST, no action of the
/// desk); what is running, what waits for a person and the health, in the desk's own words;
/// the held count from `/api/held/waiting`, where a 404 shows no number; a count the server
/// could not make is blank, never 0; every word by key; large type.
#[test]
fn the_wall_board_only_shows() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let greek = |s: &str| s.chars().any(|c| ('\u{0370}'..='\u{03FF}').contains(&c));
    let src = assets.get("static/board.js").expect("board.js shipped");
    let board: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");

    // Read-only.
    for action in ["method:", "el('button'", "onClick", "addEventListener('click'", "deferAction", "confirmDialog"] {
        assert!(!board.contains(action), "the board acts: {action}");
    }
    let page = assets.get("board.html").expect("board.html shipped");
    assert!(!page.contains("<button") && !page.contains("<form") && !page.contains("<input"), "the board has controls");

    // What it reads, every 5 s.
    for source in ["api('/api/system/status')", "api(`/api/jobs?view=live&page=1&per_page=${RUNNING_SHOWN + 1}&counts=0`)", "api('/api/held/waiting')"] {
        assert!(board.contains(source), "the board does not read {source}");
    }
    assert!(board.contains("setInterval(poll, POLL_MS);") && board.contains("const POLL_MS = 5000;"), "the board does not refresh");

    // The held count: a 404 is no number, not an error; anything else stays an error for that part only.
    let held = function_body(&board, "heldWaiting");
    assert!(held.contains("if (e.status === 404) return null;"), "a server without the held route shows an error or a zero");
    assert!(function_body(&board, "paintHeld").contains("held && typeof held.count === 'number' ? held.count : null"), "an unknown held count shows a number");
    // Unknown is blank, never 0.
    assert!(function_body(&board, "setNumber").contains("n === null || n === undefined ? '' : String(n)"), "an unknown count shows as 0");
    let status = function_body(&board, "paintStatus");
    assert!(status.contains("setNumber('board-review', q ? personCount(q) : null);"), "a failed count shows zeros");
    assert!(!function_body(&board, "personCount").contains("approval"), "held videos are counted twice");
    assert!(board.contains("Promise.allSettled(["), "one failed answer blanks the whole board");

    // The desk's own words and health, by key; the page is all keys.
    assert!(board.contains("healthSummary(data.checks)") && board.contains("checkTexts(name, check)"), "the board words health its own way");
    assert!(board.contains("stageLine(job)"), "the board words a step its own way");
    for line in page.lines() {
        assert!(!greek(line), "board.html keeps Greek text of its own: {}", line.trim());
    }
    for attr in ["data-t=\"", "data-t-aria-label=\""] {
        for key in page.split(attr).skip(1).filter_map(|s| s.split('"').next()) {
            assert!(words.contains_key(key), "board.html asks for `{key}`, which text.el.js does not have");
        }
    }
    assert!(board.contains("\napplyText();"), "the board's words are never filled");

    // Large type for across the room.
    let css = assets.get("static/status.css").unwrap();
    assert!(css.contains(".board-number { font-size: 96px;"), "the numbers are not large");
    assert!(css.contains(".board-page { font-size: 22px; }"), "the board's text is not large");
}

/// P12.14, the desk side of P11.10 and P11.12. Only the desk marks its event stream `desk=1`
/// (the held videos' clock runs while a desk is open); the held reminder comes 15 min after the
/// oldest was held, then every `remind_every_mins`, with the held sound and the reminder switch;
/// one card per site whose login holds videos, at the top of the cookies group; a server
/// without either route (404) shows nothing and no error; every word by key.
#[test]
fn the_desk_counts_itself_reminds_held_videos_and_names_the_login_sites() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let code = |module: &str| -> String {
        let src = assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };

    // Desk presence: the desk, and nothing else.
    for (path, src) in &assets {
        if !path.ends_with(".js") && !path.ends_with(".html") {
            continue;
        }
        let marks = src.matches("desk=1").count();
        if path == "static/mcr.js" {
            assert!(code("mcr.js").contains("new EventSource('/api/events?desk=1')"), "the desk does not count itself");
            assert_eq!(src.matches("EventSource(").count(), 1, "the desk opens a second stream");
        } else {
            assert_eq!(marks, 0, "{path} counts itself as a desk");
        }
    }
    assert!(code("app.js").contains("new EventSource('/api/events')"), "the admin panel's stream changed");

    // The held reminder: pure timing, then the switches.
    let notify = code("notify.js");
    let due = function_body(&notify, "heldReminderDue");
    assert!(due.contains("if (now - oldestAt < firstMins * 60000) return false;"), "the first reminder does not wait 15 minutes");
    assert!(due.contains("return !last || now - last >= everyMins * 60000;"), "the reminder does not repeat at the server's interval");
    assert!(due.contains("oldestAt === null || !Number.isFinite(oldestAt)"), "an unknown time reminds");
    assert!(notify.contains("const HELD_FIRST_MINS = 15;"), "the first reminder is not at 15 minutes");
    let check = function_body(&notify, "checkHeld");
    assert!(check.contains("api('/api/held/waiting')"), "the reminder does not read the held videos");
    assert!(check.contains("if (e.status === 404) heldGone = true;"), "a server without the held route errs or keeps asking");
    assert!(check.contains("if (!p.on || !p.remind) return;"), "the held reminder ignores the reminder switch");
    assert!(check.contains("play('held')") && check.contains("tn('notify.held.waiting', held.count)"), "the held reminder has the wrong sound or words");
    assert!(check.contains("Number(held.remind_every_mins) || 30"), "the server's interval is not used");
    assert!(words["notify.held.waiting.other"] == "{n} βίντεο περιμένουν έγκριση", "the held reminder's words");

    // The cookie sites.
    let mcr = code("mcr.js");
    let cards = function_body(&mcr, "cookieWaitCards");
    assert!(cards.contains("tn('cookies.wait.title', s.count, { site: s.site })"), "the card does not say how many wait where");
    assert!(cards.contains("t(JAR_REASON[s.jar] || 'cookies.wait.failed', { site: s.site })") && cards.contains("t('cookies.wait.todo'"), "the card does not say why or what to do");
    for (jar, key) in [("missing", "cookies.wait.missing"), ("expired", "cookies.wait.expired"), ("failed", "cookies.wait.failed")] {
        assert!(mcr.contains(&format!("  {jar}: '{key}',")) && words.contains_key(key), "no reason for a jar that is {jar}");
    }
    assert!(words["cookies.wait.todo"].contains("Διαχείριση → Cookies"), "the card does not send the administrator to the cookies");
    let load = function_body(&mcr, "loadCookieWaits");
    assert!(load.contains("api('/api/cookies/waiting')") && load.contains("if (e.status === 404) { cookieWaits.replaceChildren();"), "a server without the route shows an error or an old card");
    assert!(mcr.contains("afterHeading: (label) => (label === groupLabel('cookies') && cookieWaits.childElementCount ? cookieWaits : null),"), "the cards are not in the cookies group");

    // «Βοήθεια» → the board, in a tab of its own.
    let page = assets.get("mcr.html").unwrap();
    assert!(page.contains("id=\"help-board\" tabindex=\"-1\" href=\"/board\" target=\"_blank\" rel=\"noopener\""), "no way to the board from the desk");
}

/// P17.24: a server that takes the connection but never answers shows the board's banner
/// instead of freezing it; every request of a poll has the 15 s deadline.
#[test]
fn the_board_gives_every_request_a_deadline() {
    let assets = all_assets();
    let src = assets.get("static/board.js").expect("board.js shipped");
    let board: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    assert!(board.contains("const DEADLINE_MS = 15000;"), "the board has no 15 s deadline");
    let poll = function_body(&board, "poll");
    for wrapped in [
        "withDeadline(api('/api/system/status'))",
        "withDeadline(api(`/api/jobs?view=live&page=1&per_page=${RUNNING_SHOWN + 1}&counts=0`))",
        "withDeadline(heldWaiting())",
    ] {
        assert!(poll.contains(wrapped), "a board request has no deadline: {wrapped}");
    }
    let deadline = function_body(&board, "withDeadline");
    assert!(deadline.contains("Promise.race("), "the deadline does not race the request");
    assert!(deadline.contains("code: 'NETWORK'"), "a late answer does not count as not answering");
    assert!(deadline.contains("clearTimeout"), "the deadline's timer is left running");
}

/// P17.24: a desk stream the server closed (a restart, a 503, a 403) is opened again on the
/// desk's own back-off (5 s, at most 30 s), one stream at a time.
#[test]
fn the_desk_opens_its_stream_again_after_an_error() {
    let assets = all_assets();
    let src = assets.get("static/mcr.js").expect("mcr.js shipped");
    let mcr: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    let open = function_body(&mcr, "openLive");
    assert!(open.contains("onmessage = onLiveMessage"), "the reopened stream handles no events");
    let onerror = open.lines().find(|l| l.contains("liveSource.onerror")).expect("the desk's stream has no error handler");
    assert!(onerror.contains(".close()"), "the failed stream is not closed (a second one could open)");
    assert!(onerror.contains("scheduleLive()"), "a closed stream is never opened again");
    let schedule = function_body(&mcr, "scheduleLive");
    assert!(schedule.contains("setTimeout(openLive"), "the retry does not open the stream");
    assert!(schedule.contains("Math.min(") && schedule.contains("30000"), "the retry back-off is unbounded");
    assert_eq!(mcr.matches("new EventSource(").count(), 1, "the desk opens its stream in more than one place");
}

/// P17.24: /api/events is the desk's (RequireMcr); a journalist is refused it, so /user polls.
#[test]
fn the_journalist_page_opens_no_event_stream() {
    let assets = all_assets();
    let src = assets.get("static/user.js").expect("user.js shipped");
    let user: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    assert!(!user.contains("EventSource"), "the journalist page opens an event stream");
    assert!(!user.contains("live("), "the journalist page opens the stream through app.js live()");
    assert!(user.contains("setInterval(loadMyJobs, 8000)"), "the journalist page does not poll its jobs");
}

#[test]
fn the_user_panel_posts_to_its_own_endpoint_and_is_imported_at_v21() {
    let assets = all_assets();
    let page = assets.get("user.html").expect("user.html shipped");
    assert!(page.contains("/static/user.js?v=42"), "user.html does not import user.js?v=42");
    assert!(!page.contains("/static/user.js?v=41"), "user.html still imports the old user.js");

    let js = assets.get("static/user.js").expect("user.js shipped");
    let code: Vec<&str> = js.lines().filter(|l| !is_comment(l)).collect();
    let code = code.join("\n");
    // The MCR route answers 403 to a plain user; the panel must not post there.
    assert!(!code.contains("'/api/jobs'"), "user.js posts to the MCR-only /api/jobs");
    assert!(code.contains("/api/user/jobs"));
    assert!(code.contains("/api/user/prefs"));
    assert!(!code.contains("innerHTML"));
}

/// P18.29b: our own `#omni-item=K` (the K-th video of one X post) stays in the stored URL, the
/// link target and the «Άλλος σύνδεσμος» field, but the text a person reads does not show it.
#[test]
fn post_item_fragment_is_not_shown_to_people() {
    let assets = all_assets();
    let get = |module: &str| assets.get(&format!("static/{module}")).unwrap_or_else(|| panic!("{module} shipped")).clone();
    let (mcr, inbox, user) = (get("mcr.js"), get("inbox.js"), get("user.js"));
    for (name, src) in [("mcr.js", &mcr), ("inbox.js", &inbox), ("user.js", &user)] {
        assert!(src.contains(r"replace(/#omni-item=\d{1,2}$/, '')"), "{name} has no shownUrl helper");
    }
    for (name, body) in [
        ("activeCard", function_body(&mcr, "activeCard")),
        ("reviewCard", function_body(&mcr, "reviewCard")),
        ("completedRow", function_body(&mcr, "completedRow")),
        ("user jobCard", function_body(&user, "jobCard")),
    ] {
        assert!(body.contains("shownUrl(job.url))"), "{name} shows the link without shownUrl");
        assert!(!body.contains("}, job.url)"), "{name} still shows the raw link with #omni-item");
    }
    assert!(function_body(&inbox, "shortUrl").contains("shownUrl(url)"), "inbox shortUrl keeps #omni-item");
    assert!(!function_body(&inbox, "originLine").contains("title: j.url"), "originLine's hover shows #omni-item");
    let review = function_body(&mcr, "reviewCard");
    assert!(review.contains("value: job.url"), "the «Άλλος σύνδεσμος» field lost the stored URL");
    // P19.6: every card's «Άνοιγμα συνδέσμου» is the builder's: the stored URL as its target, the
    // shown one as its hover.
    let desk = get("desk.js");
    let builder = function_body(&desk, "jobActions");
    assert!(builder.contains("const href = safeHref(job.url);") && builder.contains("title: shownUrl(job.url),"), "the card's link target or hover lost the URL rule:\n{builder}");
    assert!(desk.contains(r"const shownUrl = (url) => String(url ?? '').replace(/#omni-item=\d{1,2}$/, '');"), "desk.js has no shownUrl helper");
}

/// P17.64: /user has «Αποσύνδεση από όλες τις συσκευές»: the dictionary's words, asked first in
/// the page's own dialog, then the existing POST /api/auth/logout-all through `api()` (the CSRF
/// header), then /login; nothing is sent when the question is declined.
#[test]
fn the_journalist_page_signs_out_of_every_device_after_asking() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let page = assets.get("user.html").expect("user.html shipped");
    assert!(
        page.contains("<button class=\"btn\" type=\"button\" id=\"logout-all-btn\" data-t=\"user.page.logout_all\"></button>"),
        "/user has no «Αποσύνδεση από όλες τις συσκευές» button"
    );
    assert_eq!(words["user.page.logout_all"], "Αποσύνδεση από όλες τις συσκευές");
    assert_eq!(words["user.logout_all.ask"], "Θα αποσυνδεθείτε από όλες τις συσκευές, και από αυτή. Συνέχεια;");

    let src = assets.get("static/user.js").expect("user.js shipped");
    let user: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    assert!(user.contains("document.getElementById('logout-all-btn').addEventListener('click', logoutAll);"), "the button does nothing");
    let body = function_body(&user, "logoutAll");
    let ask = body.find("if (!await confirmDialog({").expect("it does not ask first");
    assert!(body[ask..].contains("body: t('user.logout_all.ask')"), "it asks something else");
    let post = body.find("await api('/api/auth/logout-all', { method: 'POST' });").expect("it does not call the route through api()");
    let away = body.find("location.href = '/login';").expect("it does not go to /login");
    assert!(ask < post && post < away, "the order is not ask, sign out, /login");

    // The route the page calls is the server's.
    let server = include_str!("../src/server.rs");
    assert!(server.contains(".route(\"/api/auth/logout-all\", post(api_logout_all))"), "no POST /api/auth/logout-all");
}

#[test]
fn the_first_run_password_card_ships_with_admin_v46_and_login_v7() {
    let assets = all_assets();
    let admin = assets.get("admin.html").expect("admin.html shipped");
    assert!(admin.contains("/static/admin.js?v=73"), "admin.html does not import admin.js?v=73");
    assert!(!admin.contains("/static/admin.js?v=72"), "admin.html still imports the old admin.js");
    let login = assets.get("login.html").expect("login.html shipped");
    assert!(login.contains("/static/login.js?v=12"), "login.html does not import login.js?v=12");
    assert!(!login.contains("/static/login.js?v=11\""), "login.html still imports the old login.js");

    let js = assets.get("static/admin.js").expect("admin.js shipped");
    assert!(js.contains("password_change_required"), "admin.js ignores the first-run flag");
    let login_js = assets.get("static/login.js").expect("login.js shipped");
    assert!(login_js.contains("password_change_required"), "login.js ignores the first-run flag");
}

/// The Autonomy card (P11.0) is on the Overview (P13.5) and its loader asks
/// the admin endpoint, building nodes rather than writing HTML.
#[test]
fn the_autonomy_card_is_on_the_overview_and_loads_the_report() {
    let assets = all_assets();
    let admin = assets.get("admin.html").expect("admin.html shipped");
    let overview = admin.find(r#"data-section="overview""#).expect("the Overview section");
    let next = admin[overview + 10..].find("data-section=").map(|i| overview + 10 + i).expect("the next section");
    assert!(admin[overview..next].contains(r#"<section class="card stack" id="autonomy">"#), "the Autonomy card is not on the Overview");
    // P13.6: the words are in the admin dictionaries, by key.
    let en = dictionary(&assets, "static/admin-text.en.js");
    assert!(admin.contains(r#"data-t="admin.autonomy.intro""#));
    assert!(en["admin.autonomy.intro"].contains("A video later marked as wrong counts as touched."));
    for id in ["autonomy-days", "autonomy-refresh", "autonomy-figures", "autonomy-tables"] {
        assert!(admin.contains(&format!(r#"id="{id}""#)), "{id} missing");
    }
    let js = assets.get("static/admin-overview.js").expect("admin-overview.js shipped");
    let code: Vec<&str> = js.lines().filter(|l| !is_comment(l)).collect();
    let code = code.join("\n");
    assert!(code.contains("/api/admin/autonomy-report?days="), "the Overview does not load the autonomy report");
    assert!(code.contains("t('admin.autonomy.untouched'") && en["admin.autonomy.untouched"].starts_with("Delivered untouched"));
    assert!(code.contains("t('admin.autonomy.empty')") && en["admin.autonomy.empty"] == "No finished jobs in this period yet.");
    assert!(code.contains("'queued'") && en["admin.touch.queued"] == "Queued by MCR from an offer or a skipped link");
    assert!(!code.contains("innerHTML"));
}

/// P13.2: the restart button asks in the page (no browser dialog), calls the
/// restart route through `api()`, and shows the pending watchfolder.
#[test]
fn the_restart_button_asks_in_the_page_and_the_pending_watchfolder_is_shown() {
    let assets = all_assets();
    let html = assets.get("admin.html").expect("admin.html shipped");
    for id in ["restart-box", "restart-warn", "restart-btn", "restart-result", "watchfolder-pending"] {
        assert!(html.contains(&format!(r#"id="{id}""#)), "{id} missing");
    }
    // P13.6: the button's name is in the Greek dictionary, by key.
    assert!(html.contains(r#"id="restart-btn" data-t="admin.restart.button""#));
    assert_eq!(dictionary(&assets, "static/admin-text.el.js")["admin.restart.button"], "Επανεκκίνηση υπηρεσίας");
    let js = assets.get("static/admin-settings.js").expect("admin-settings.js shipped");
    let code: String = js.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    // The restart block runs up to the next section heading of the raw file.
    let raw = &js[js.find("restart_available").expect("the restart block")..];
    let raw = &raw[..raw.find("/* ----").expect("the next section")];
    let block: String = raw.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    assert!(block.contains("api('/api/admin/restart-service'"), "the button calls the route");
    assert!(block.contains("warn.hidden"), "the first click only asks");
    assert!(!block.contains("confirm(") && !block.contains("innerHTML"));
    assert!(code.contains("watchfolder_pending"));
}

/// P13.3: the wizard is the one setup path. No first-run page ships, and nothing
/// points at one or at the endpoints it used.
#[test]
fn no_first_run_page_ships_and_nothing_points_at_it() {
    let assets = all_assets();
    assert!(!assets.contains_key("setup.html") && !assets.contains_key("static/setup.js"));
    for (name, text) in &assets {
        for gone in ["/setup\"", "/setup'", "<strong>/setup</strong>", "/api/setup/state", "'/api/setup'", "setup-hint"] {
            assert!(!text.contains(gone), "{name} still mentions {gone}");
        }
    }
}

/// P11.11c/d: the wizard and the admin's Mailbox card both ask for the secret's
/// expiry date, and the card saves the mailbox (used from the next poll).
#[test]
fn the_wizard_and_the_mailbox_card_ask_for_the_secret_expiry() {
    let assets = all_assets();
    let code = |name: &str| -> String {
        let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let wizard = code("static/wizard.js");
    assert!(wizard.contains("client_secret_expires: expires.value"), "the wizard does not send the expiry");
    let admin = code("static/admin-settings.js");
    assert!(admin.contains("'/api/admin/settings/mail'"), "the Mailbox card does not save");
    assert!(admin.contains("client_secret_expires: document.getElementById('test-mail-expires').value"));
    assert!(!admin.contains("/api/setup/state"), "the Mailbox card must not read the first-run endpoint");
    let html = assets.get("admin.html").expect("admin.html shipped");
    assert!(html.contains(r#"<input type="date" id="test-mail-expires">"#));
    assert!(html.contains(r#"id="save-mail-btn""#));
}

/// P7.12: the wizard is one module under one URL, built with el() only, and the
/// admin page still hands the first-run session to it.
#[test]
fn the_setup_wizard_is_one_module_with_no_innerhtml_and_no_external_origin() {
    let assets = all_assets();
    let wizard = assets.get("static/wizard.js").expect("wizard.js shipped");
    let code: String = wizard.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    for banned in ["innerHTML", "outerHTML", "document.write", "insertAdjacentHTML", "http://", "https://", "service install --account"] {
        assert!(!code.contains(banned), "wizard.js contains {banned}");
    }
    // P13.1f: the account is changed in place by Setup, not by re-registering the service
    // (P13.6: the hints are in the dictionaries, in both languages).
    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        let words = dictionary(&assets, dict);
        for key in ["wizard.wf.denied", "wizard.net.account_help"] {
            assert!(words[key].contains("/change-account"), "{dict} `{key}` does not point to Setup");
            assert!(code.contains(&format!("t('{key}')")), "the wizard does not show `{key}`");
        }
    }
    assert!(code.contains("/api/setup/wizard/account"), "the account step is not wired");
    assert!(code.contains("/api/admin/settings/watchfolder/test"), "the watchfolder test is not wired");
    assert!(code.contains("/api/admin/settings/complete"), "Finish does not complete setup");

    // One URL per ES module: admin.js imports it, nothing else does.
    let mut versions = std::collections::BTreeSet::new();
    for s in assets.values() {
        for (i, _) in s.match_indices("/static/wizard.js?v=") {
            let rest = &s[i + "/static/wizard.js?v=".len()..];
            versions.insert(rest.chars().take_while(|c| c.is_ascii_digit()).collect::<String>());
        }
    }
    assert_eq!(versions, ["42".to_string()].into(), "wizard.js is imported under different versions");
    let admin = assets.get("static/admin.js").expect("admin.js shipped");
    assert!(admin.contains("runWizard"), "admin.js never starts the wizard");
    let page = assets.get("admin.html").expect("admin.html shipped");
    assert!(page.contains("id=\"setup-rerun\""), "the Setup card is missing");
}

/// P13.4: the wizard ends with a delivered test video. Mail's Next needs a
/// passing «Δοκιμή σύνδεσης»; journalists and tools steps are wired; Finish
/// sends the test job or an explicit skip; no browser dialogs.
#[test]
fn the_wizard_ends_with_a_test_download_and_mail_needs_a_passing_test() {
    let assets = all_assets();
    let wizard = assets.get("static/wizard.js").expect("wizard.js shipped");
    let code: String = wizard.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    assert!(code.contains("ids.push('check', 'testdl')"), "the test download is not the last step");
    assert!(code.contains("valid: () => complete() && passed()"), "mail's Next does not need a passing test");
    assert!(code.contains("copyable('Mail.Read')"), "the exact permission has no copy button");
    assert!(code.contains("/api/admin/journalists/import"), "the journalists step is not wired");
    assert!(code.contains("/api/admin/tools"), "the tools step is not wired");
    assert!(code.contains("/api/admin/setup/test-download"), "the test download is not wired");
    assert!(code.contains("test_job_id: T.jobId") && code.contains("skip_test: true"), "Finish sends no proof");
    assert!(code.contains("valid: () => Boolean(T.status && T.status.delivered)"), "Finish is open before delivery");
    // P13.6: the words are in the dictionaries, by key.
    let en = dictionary(&assets, "static/admin-text.en.js");
    let el = dictionary(&assets, "static/admin-text.el.js");
    assert!(code.contains("t('wizard.wf.skip_warn'") && en["wizard.wf.skip_warn"].contains("playout never reads"), "the watchfolder skip does not say where files go");
    // P13.4b: a failed status request retries instead of ending the test.
    assert!(code.contains("setTimeout(() => poll(gen), 3000)"), "a failed poll is not retried");
    assert!(code.contains("t('wizard.testdl.reconnect'") && el["wizard.testdl.reconnect"].starts_with("Επανασύνδεση"), "a failed poll does not say it reconnects");
    // P13.4c: only a lost connection or a 5xx is retried; a 404/403 re-enables Start.
    assert!(code.contains("if (err.code === 'NETWORK' || err.status >= 500)"), "every failed poll is retried");
    for banned in ["confirm(", "prompt(", "alert("] {
        assert!(!code.contains(banned), "wizard.js uses {banned}");
    }
}

/// P13.5: the admin panel is five hash-routed sections, each a module imported
/// when first opened (one URL each); no browser dialog in any admin module;
/// the Benchmarks card no longer refetches on every server event.
#[test]
fn the_admin_panel_is_five_sections_with_one_module_each_and_no_browser_dialogs() {
    let assets = all_assets();
    let html = assets.get("admin.html").expect("admin.html shipped");
    let sections = ["overview", "settings", "people", "sites", "maintenance"];
    for s in sections {
        assert!(html.contains(&format!(r#"data-section="{s}""#)), "section {s} missing");
        assert!(html.contains(&format!(r##"href="#{s}" data-nav="{s}""##)), "sidebar link {s} missing");
    }
    assert!(html.contains(r#"id="admin-search""#), "no search box");
    for id in ["needs-list", "health-list", "shadow-body", "wf-path", "op-repair", "op-poll", "op-write", "op-gap", "op-age", "net-port"] {
        assert!(html.contains(&format!(r#"id="{id}""#)), "{id} missing");
    }

    let shell = assets.get("static/admin.js").expect("admin.js shipped");
    for s in sections {
        let module = format!("static/admin-{s}.js");
        assert!(assets.contains_key(&module), "{module} not shipped");
        assert!(shell.contains(&format!("import('/static/admin-{s}.js?v=")), "{s} is not imported on demand");
        let src = &assets[&module];
        assert!(src.contains("export function init()"), "{module} has no init");
    }
    // One URL per module.
    for m in ["admin-overview.js", "admin-settings.js", "admin-people.js", "admin-sites.js", "admin-maintenance.js", "admin-common.js", "dialog.js"] {
        let needle = format!("/static/{m}?v=");
        let versions: std::collections::BTreeSet<String> = assets
            .values()
            .flat_map(|s| s.match_indices(needle.as_str()).map(|(i, _)| s[i + needle.len()..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>()).collect::<Vec<_>>())
            .collect();
        assert_eq!(versions.len(), 1, "{m} is imported under {versions:?}");
    }

    for (name, src) in assets.iter().filter(|(n, _)| n.starts_with("static/admin") || *n == "static/dialog.js") {
        let code: String = src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
        for banned in ["confirm(", "prompt(", "alert(", "innerHTML"] {
            let hits = code.match_indices(banned).filter(|(i, _)| !code[..*i].ends_with("Dialog") && !code[..*i].ends_with('.')).count();
            assert_eq!(hits, 0, "{name} uses {banned}");
        }
    }
    // P13.9: the Cookies card names the Start-menu entry (P13.6b: in both languages, by key).
    assert!(assets["static/admin-sites.js"].contains("t('admin.cookies.signin_start')"), "the Cookies card does not show the Start-menu entry");
    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        assert!(dictionary(&assets, dict)["admin.cookies.signin_start"].contains("«OmniIngest – Σύνδεση σε ιστότοπο»"), "{dict}: the Cookies card does not point to the Start-menu entry");
    }
    // P13.5b: unfinished setup is listed with a way back into the wizard.
    let overview = &assets["static/admin-overview.js"];
    assert!(overview.contains("sessionStorage.removeItem('omni.setup.leave')"), "no way back into the wizard");
    let maint = &assets["static/admin-maintenance.js"];
    assert!(!maint.contains("live(loadBenchmarks"), "the Benchmarks card still refetches on every event");
    assert!(maint.contains("if (going && sectionShown('maintenance'))"), "the Benchmarks card is not polled only while a run goes");
}

/// P13.6/P13.6b: the setup wizard and the whole admin panel are Greek by default, with an English
/// switch, through the desk's lookup (text.js). The two admin dictionaries hold the same keys with
/// the same `{names}`; every key the pages ask for is in both; no admin module and no part of
/// admin.html keeps words of its own; the jargon (CIDR, proxy headers, recipes, canaries) has its
/// one-line explanation; the Sites note names its buttons as they read; one URL per module.
#[test]
fn the_admin_panel_and_the_wizard_are_greek_by_default_with_an_english_switch() {
    let assets = all_assets();
    let el = dictionary(&assets, "static/admin-text.el.js");
    let en = dictionary(&assets, "static/admin-text.en.js");
    let desk = desk_dictionary(&assets);
    let greek = |s: &str| s.chars().any(|c| ('\u{0370}'..='\u{03FF}').contains(&c) || ('\u{1F00}'..='\u{1FFF}').contains(&c));
    let code = |name: &str| -> String {
        let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };

    // Same keys; English also has the desk dialog's words, which the admin pages use.
    for key in el.keys() {
        assert!(en.contains_key(key), "admin-text.en.js lacks `{key}`");
    }
    for key in en.keys() {
        assert!(el.contains_key(key) || desk.contains_key(key), "admin-text.en.js has `{key}`, which no Greek dictionary has");
    }
    for key in ["dialog.cancel", "page.close"] {
        assert!(en.contains_key(key), "the in-page dialog has no English `{key}`");
    }
    // English is English (the switch names Greek in Greek; the Start-menu entry has its Greek
    // name, and «για …» is the word the parser reads in a mail); the same names are filled in both.
    for (key, text) in &en {
        let text = text.replace("«OmniIngest – Σύνδεση σε ιστότοπο»", "").replace("“για …”", "");
        assert!(key == "lang.switch" || !greek(&text), "English `{key}` has Greek: {text}");
    }
    let names = |s: &str| -> std::collections::BTreeSet<String> {
        s.split('{').skip(1).filter_map(|p| p.split('}').next()).map(String::from).collect()
    };
    for (key, text) in &el {
        assert_eq!(names(text), names(&en[key]), "`{key}` fills different names in Greek and English");
    }

    // Greek by default: text.js starts in Greek; the page says so; English is added, never forced.
    let reg = code("static/admin-text.js");
    assert!(reg.contains("addLanguage('el', { ...DESK, ...ADMIN_EL });") && reg.contains("addLanguage('en', ADMIN_EN);"));
    assert!(!reg.contains("setLanguage('en')"), "the admin pages force English");
    let html = &assets["admin.html"];
    assert!(html.contains(r#"<html lang="el">"#) && html.contains(r#"id="lang-btn""#), "no Greek page or no switch");
    assert!(code("static/admin.js").contains("mountLanguageSwitch();"), "the panel does not fill its words");
    assert!(code("static/wizard.js").contains("onLanguageChange(() => show());"), "the switch does not redraw the wizard");
    for m in ["admin-text.js", "admin-text.el.js", "admin-text.en.js", "text.js", "text.el.js"] {
        let needle = format!("/static/{m}?v=");
        let versions: std::collections::BTreeSet<String> = assets
            .values()
            .flat_map(|s| s.match_indices(needle.as_str()).map(|(i, _)| s[i + needle.len()..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>()).collect::<Vec<_>>())
            .collect();
        assert_eq!(versions.len(), 1, "{m} is imported under {versions:?}");
    }

    // Every key asked for, in both languages: t('…') in the modules, data-t* in admin.html, and
    // the keys the modules build from a name.
    // P13.6b: every admin module, People, Sites, Maintenance and the shared helpers included.
    let modules = [
        "static/admin.js", "static/admin-overview.js", "static/admin-settings.js", "static/admin-people.js", "static/admin-sites.js",
        "static/admin-maintenance.js", "static/admin-common.js", "static/wizard.js", "static/admin-text.js",
    ];
    let mut asked: Vec<String> = Vec::new();
    for m in modules {
        let src = code(m);
        for (i, _) in src.match_indices("t('") {
            if src[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                continue;
            }
            asked.push(src[i + 3..].split('\'').next().unwrap().to_string());
        }
    }
    for attr in ["data-t=\"", "data-t-aria-label=\"", "data-t-title=\"", "data-t-placeholder=\""] {
        for (i, _) in html.match_indices(attr) {
            asked.push(html[i + attr.len()..].split('"').next().unwrap().to_string());
        }
    }
    for mode in ["beginner", "intermediate", "it"] {
        asked.push(format!("wizard.mode.{mode}"));
        asked.push(format!("wizard.mode.{mode}.about"));
    }
    for touch in ["retry", "override", "rename", "redownload", "manual_done", "approve", "reject", "next", "wrong_video", "cancel", "now", "discard", "queued"] {
        asked.push(format!("admin.touch.{touch}"));
    }
    for state in ["ok", "degraded", "down"] {
        asked.push(format!("admin.state.{state}"));
    }
    for section in ["overview", "settings", "people", "sites", "maintenance"] {
        asked.push(format!("admin.nav.{section}"));
    }
    for secret in ["graph_client_secret", "llm_api_key", "teams_webhook_url", "web_tls_password"] {
        asked.push(format!("admin.secret.{secret}"));
    }
    for mode in ["off", "shadow", "hold"] {
        asked.push(format!("wizard.check.repair.{mode}"));
        asked.push(format!("admin.op.mode.{mode}"));
    }
    // P13.6b: the server codes People, Sites and Maintenance put into words.
    let families: [(&str, &[&str]); 8] = [
        ("admin.role", &["admin", "open_mcr", "user"]),
        ("admin.groups.kind", &["news", "show", "desk", "other"]),
        ("admin.sites.state", &["healthy", "degraded", "broken"]),
        ("admin.recipes.state", &["candidate", "active", "suspended", "retired"]),
        ("admin.recipes.import", &["inserted", "merged", "revived", "refused", "over_cap"]),
        ("admin.selfheal", &["found", "nothing", "skipped", "outage"]),
        ("admin.tasks.outcome", &["ok", "skipped", "failed"]),
        ("admin.bench.state", &["running", "done", "failed", "abandoned"]),
    ];
    for (prefix, codes) in families {
        for code in codes {
            asked.push(format!("{prefix}.{code}"));
        }
    }
    // Keys chosen by a condition (`t(ok ? 'a.b' : 'a.c')`): every quoted admin/wizard key, except a
    // prefix that a module completes with a code (`word('admin.sites.state', …)`).
    for m in modules {
        let src = code(m);
        for quoted in src.split('\'').skip(1).step_by(2) {
            let looks_like_key = (quoted.starts_with("admin.") || quoted.starts_with("wizard."))
                && quoted.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
                && !quoted.ends_with('.');
            let prefix = en.keys().any(|k| k.starts_with(&format!("{quoted}.")));
            if looks_like_key && !(prefix && !en.contains_key(quoted)) {
                asked.push(quoted.to_string());
            }
        }
    }
    assert!(asked.len() > 700, "too few keys found ({}): the scan is broken", asked.len());
    for key in &asked {
        assert!(el.contains_key(key) || desk.contains_key(key), "`{key}` has no Greek");
        assert!(en.contains_key(key), "`{key}` has no English");
    }

    // The converted modules keep no Greek of their own (comments aside)…
    for m in modules.iter().filter(|m| **m != "static/admin-text.js") {
        for line in code(m).lines() {
            assert!(!greek(line), "{m} keeps Greek text of its own: {}", line.trim());
        }
    }
    // …and admin.html no text outside data-t, in every section and the account dialog (P13.6b).
    let mut text = String::new();
    let mut rest = html.as_str();
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        text.push('\n');
        let tail = &rest[start..];
        let end = if tail.starts_with("<!--") {
            tail.find("-->").map(|e| e + 3)
        } else if tail.starts_with("<style") {
            tail.find("</style>").map(|e| e + 8)
        } else {
            tail.find('>').map(|e| e + 1)
        };
        rest = &tail[end.expect("a closed tag")..];
    }
    text.push_str(rest);
    for word in text.lines().map(str::trim).filter(|w| !w.is_empty()) {
        assert!(["OmniDownloader", "A"].contains(&word), "admin.html has a word of its own: {word:?}");
    }

    // Jargon, one line each, shown where the term is used.
    for (key, term) in [("admin.help.cidr", "CIDR"), ("admin.help.proxy", "X-Forwarded-For"), ("admin.help.recipe", "recipe"), ("admin.help.canary", "canary")] {
        assert!(el[key].contains(term) && en[key].to_lowercase().contains(&term.to_lowercase()), "`{key}` does not explain {term}");
        assert!(html.contains(&format!("data-t=\"{key}\"")), "admin.html does not show `{key}`");
    }
    let wizard = code("static/wizard.js");
    assert!(wizard.contains("t('admin.help.cidr')") && wizard.contains("t('admin.help.proxy')"), "the wizard does not explain CIDR and the proxy header");
    // P13.10b: the People examples follow the language, and no page names a real-looking domain.
    for id in ["g-name", "g-keywords", "pf-name", "pf-emails", "pf-aliases"] {
        let at = html.find(&format!("id=\"{id}\"")).unwrap_or_else(|| panic!("{id} missing"));
        let tag = &html[at..at + html[at..].find('>').unwrap()];
        assert!(tag.contains("data-t-placeholder=") && !tag.contains(" placeholder="), "{id} keeps a fixed example");
    }
    for (name, src) in &assets {
        assert!(!src.contains("station.gr") && !src.contains("radio.gr"), "{name} names a real-looking domain");
    }
    // P13.6b: the Sites note names the buttons as they read, in each language.
    for words in [&el, &en] {
        for button in ["admin.sites.run_now", "admin.refresh"] {
            assert!(words["admin.sites.about"].contains(&words[button]), "the Sites note does not name «{}»", words[button]);
        }
    }
}

/// P15.17: the import step says a JSON list with aliases is accepted, in both
/// languages, and its preview shows the aliases each new person brings.
#[test]
fn the_journalist_import_explains_json_and_aliases() {
    let assets = all_assets();
    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        let d = dictionary(&assets, dict);
        let help = &d["wizard.people.paste_help"];
        assert!(help.contains("JSON") && help.contains("\"aliases\"") && help.contains("journalists.seed.json"), "{dict}: {help}");
        assert!(d["wizard.people.file_help"].contains("JSON"), "{dict}: the file help does not name JSON");
        assert!(d.contains_key("wizard.people.aliases"), "{dict}: no aliases label");
    }
    let wizard = &assets["static/wizard.js"];
    assert!(wizard.contains("t('wizard.people.aliases'"), "the preview does not show aliases");
    assert!(wizard.contains(".json,"), "the file picker does not offer JSON files");
    // A JSON list's problems are numbered as people («Άτομο n»), a text's as lines.
    assert!(wizard.contains("q.person ? 'wizard.people.person' : 'wizard.people.line'"), "JSON problems are shown as lines");
    assert!(dictionary(&assets, "static/admin-text.el.js")["wizard.people.person"].starts_with("Άτομο {line}"));
}

/// P18.10: the People tab's «Εισαγωγή» sends a plain journalist list (a JSON
/// array, or a CSV/text file) to the wizard's insert-only import, never as a
/// taxonomy, and reads the file as the wizard does.
#[test]
fn the_people_tab_imports_a_plain_list_as_journalists() {
    let assets = all_assets();
    let people = &assets["static/admin-people.js"];
    let list = function_body(people, "importList");
    assert!(list.contains("api('/api/admin/journalists/import', { method: 'POST', body: { text, dry_run: false } })"), "a list does not go to the journalist import");
    assert!(!list.contains("replace,") && !list.contains("/api/admin/taxonomy"), "a plain list may replace");
    assert!(list.contains("loadTaxonomy();") && list.contains("showTaxonomy("), "the result is not shown or the list not reloaded");
    let change = people.split("fileInput.addEventListener('change'").nth(1).expect("the import handler");
    let array = change.find("if (Array.isArray(taxonomy)) {").expect("an array is not recognised");
    let taxonomy = change.find("api('/api/admin/taxonomy'").expect("the taxonomy import is gone");
    assert!(array < taxonomy && change[array..taxonomy].contains("importList(file, text);\n    return;"), "an array still goes to /api/admin/taxonomy");
    assert!(change.contains("text = await readText(file);") && function_body(people, "readText").contains("read('windows-1253')"), "the file is not read as the wizard reads it");
    assert!(assets["admin.html"].contains(r#"id="taxonomy-file" accept=".json,.csv,.txt,"#), "the file picker does not offer CSV");
}

/// P15.12a: the Email tab's card of a photo link (P15.5) offers «Άλλος
/// σύνδεσμος» and «Δοκιμή ξανά», as a review card does; a photo still never
/// needs a person.
#[test]
fn a_photo_card_takes_another_link() {
    let assets = all_assets();
    let inbox = &assets["static/inbox.js"];
    let more = function_body(inbox, "moreNode");
    // P19.6: the card's actions are desk.js's builder; its gates give a photo (CANCELLED + IS_PHOTO)
    // «Άλλος σύνδεσμος…» and «Δοκιμή ξανά» as its next step, and the Email tab passes the field.
    let desk = &assets["static/desk.js"];
    assert_eq!(
        gate(desk, "other-link", "mail"),
        "(j, o) => !!o.otherLink && working(j) && (isPhoto(j) || j.status === 'REQUIRES_REVIEW' || j.status === 'FAILED')",
        "the photo card does not take another link"
    );
    assert!(
        desk.contains("const RETRYABLE = ['REQUIRES_REVIEW', 'FAILED', 'CANCELLED'];")
            && gate(desk, "retry", "mail") == "(j) => working(j) && RETRYABLE.includes(j.status)"
            && function_body(desk, "nextStep").ends_with("return offers('retry', job, opts) ? 'retry' : null;"),
        "the photo card does not offer a retry"
    );
    assert!(more.contains("otherLink: { open: overrideOpen.has(j.id), toggle: () => toggleOtherLink(j.id) },") && more.contains("actions.querySelector('[data-act=\"other-link\"]')"), "the Email tab's card has no «Άλλος σύνδεσμος…» field");
    assert!(more.contains("overrideJob(j, input.value, afterAction)"), "the field does not override");
    let status = &assets["static/status.js"];
    assert_eq!(
        function_body(status, "needsAttention").trim(),
        "job) {\n  return job.status === 'REQUIRES_REVIEW' || job.status === 'MANUAL_DOWNLOAD' || job.status === 'FAILED';",
        "a photo must not need a person"
    );
}

/// P17.32: a hidden desk tab fetches no list, and refreshes when it is shown again.
#[test]
fn a_hidden_desk_fetches_no_list_and_refreshes_when_shown() {
    let assets = all_assets();
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    let code = |src: &str| src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    let refresh = code(function_body(mcr, "refresh"));
    assert!(refresh.contains("if (document.hidden) return;"), "refresh() fetches while hidden:\n{refresh}");
    let all = code(mcr);
    let listener = all
        .lines()
        .find(|l| l.contains("addEventListener('visibilitychange'"))
        .expect("no visibilitychange listener on the desk");
    assert!(listener.contains("refresh()"), "the visibilitychange listener does not refresh: {listener}");
}

/// P17.35b: the offers card, the health panel and the banner are redrawn only when what
/// they show changed, so focus on a button and a text selection survive the 5 s poll.
#[test]
fn the_desk_skips_unchanged_redraws() {
    let assets = all_assets();
    let mcr = assets.get("static/mcr.js").expect("mcr.js shipped");
    let code = |src: &str| src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n");
    let compares = |src: &str| -> Vec<usize> {
        src.match_indices("dataset.sig ===").chain(src.match_indices("dataset.sig !==")).map(|(i, _)| i).collect()
    };
    let renders = |src: &str| -> Vec<usize> { src.match_indices("render(").map(|(i, _)| i).collect() };

    // renderOffers: the compare comes before any render.
    let offers = code(function_body(mcr, "renderOffers"));
    let first_render = *renders(&offers).first().expect("renderOffers renders");
    assert!(compares(&offers).iter().any(|&c| c < first_render), "renderOffers redraws without comparing its signature:\n{offers}");

    // paintHealth: the service-down branch and the full panel each compare before rendering.
    let health = code(function_body(mcr, "paintHealth"));
    let r = renders(&health);
    assert!(r.len() >= 2, "paintHealth has its two renders:\n{health}");
    let c = compares(&health);
    assert!(c.iter().any(|&i| i < r[0]), "paintHealth's down branch redraws every poll:\n{health}");
    assert!(c.iter().any(|&i| i > r[0] && i < r[r.len() - 1]), "paintHealth redraws the panel every poll:\n{health}");

    // The banner, «Προσοχή» (in paintAttention since P19.11), with the focus kept across a redraw.
    let status = code(function_body(mcr, "paintAttention"));
    let at = status.find("keepFocus(banner, () => render(banner,").expect("paintAttention renders the banner");
    assert!(compares(&status).iter().any(|&i| i < at), "the health banner redraws every poll:\n{status}");

    // P19.10: the filter chips are built once; a poll changes a count or the pressed chip in place,
    // so a chip with the focus keeps it.
    let inbox = assets.get("static/inbox.js").expect("inbox.js shipped");
    let filters = code(function_body(inbox, "renderFilters"));
    let build = filters.find("if (!chips.size || ![...chips.values()].every((x) => x.chip.isConnected)) {").expect("renderFilters builds the chips only once");
    let render_at = filters.find("render('inbox-filters'").expect("renderFilters builds the chips");
    assert!(build < render_at && filters.matches("render(").count() == 1, "renderFilters replaces the chips on a count change:\n{filters}");
    assert!(filters.contains("setText(count, String(counts[key] ?? 0));") && filters.contains("chip.setAttribute('aria-pressed', pressed);"), "the counts are not changed in place:\n{filters}");
    assert!(!inbox.contains("filtersSig"), "the old rebuild-on-signature is still there");
}

/// P18.12: «Αφαίρεση» on the desk is cancel and hide, never the hard delete; both lists use it,
/// a removed job is restored from the desk, and every word is in the dictionary.
#[test]
fn the_desk_removes_jobs_without_deleting_them() {
    let assets = all_assets();
    let desk = assets.get("static/desk.js").expect("desk.js shipped");
    assert!(!desk.contains("/discard"), "desk.js still calls the hard delete");
    assert!(desk.contains("/api/jobs/${job.id}/remove") && desk.contains("/api/jobs/${job.id}/restore"), "desk.js does not remove and restore");
    // «Αναίρεση» runs a video again only when the server said it was live, never from the
    // page's own (possibly stale) status.
    let remove = function_body(desk, "removeJob");
    assert!(
        remove.contains("const wasLive = removed?.was === 'PENDING' || removed?.was === 'RUNNING';"),
        "the undo does not use the server's `was`:\n{remove}"
    );
    assert!(!remove.contains("job.status"), "the undo still reads the page's status:\n{remove}");
    // Every touch reason has its words in the admin report (the removal's is `remove`).
    assert!(assets["static/admin-overview.js"].contains("'remove',"), "TOUCH_REASONS has no `remove`");
    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        assert!(dictionary(&assets, dict).contains_key("admin.touch.remove"), "{dict} has no admin.touch.remove");
    }
    // P19.6: both lists act through desk.js's card builder, whose «Αφαίρεση» is removeJob and whose
    // «Επαναφορά» (a removed video's) is restoreJob.
    let builder = function_body(desk, "jobActions");
    assert!(builder.contains("remove: (j, anchor) => removeJob(j, after, anchor),") && builder.contains("restore: (j) => restoreJob(j, after),"), "the card's «Αφαίρεση» / «Επαναφορά» are not removeJob / restoreJob");
    assert!(builder.contains("if (offers('restore', job, opts)) end.push(button('restore', 'btn', t('action.restore')));"), "a removed video has no «Επαναφορά»");
    // Where each tab restored a removed video before: the opened mail and the review card.
    assert_eq!(gate(desk, "restore", "mail"), "(j) => isGone(j)");
    assert_eq!(gate(desk, "restore", "review"), "(j) => isGone(j)");
    assert_eq!(gate(desk, "remove", "review"), "(j) => !isGone(j)");
    for module in ["static/inbox.js", "static/mcr.js"] {
        let src = assets.get(module).expect("shipped");
        assert!(src.contains("jobActions("), "{module} does not use the card builder");
        assert!(!src.contains("discardJob"), "{module} still uses discardJob");
    }
    let words = desk_dictionary(&assets);
    for key in ["desk.remove.done", "desk.restore.done", "action.restore", "mail.removed.show", "mail.removed.hide", "mail.removed.tag"] {
        assert!(words.contains_key(key), "text.el.js has no `{key}`");
    }
    assert!(!words.contains_key("desk.discard.done"), "the old discard text is unused");
}

/// P18.13: the Email tab's «Αγνοημένα» filter and «Αγνόηση και των επόμενων»,
/// the /admin card, and every word they use in the dictionaries.
#[test]
fn the_mail_ignore_rules_are_wired_and_worded() {
    let assets = all_assets();
    let code = |name: &str| assets.get(&format!("static/{name}")).unwrap_or_else(|| panic!("{name} shipped")).clone();
    let inbox = code("inbox.js");
    assert!(inbox.contains("const FILTERS = [") , "no filters");
    let filters = inbox.split("const FILTERS = [").nth(1).and_then(|s| s.split("];").next()).expect("FILTERS");
    assert!(filters.trim_end().ends_with("'archived', 'ignored'"), "«Αγνοημένα» is not the last filter");
    assert!(function_body(&inbox, "isUnread").contains("if (e.state === 'ignored') return false;"), "an ignored mail counts as unread");
    let ignore = function_body(&inbox, "ignoreNext");
    assert!(ignore.contains("api('/api/mails/ignore-rule', { method: 'POST'"), "the rule is never saved");
    assert!(ignore.contains("api('/api/mails/ignore-rule/preview', { method: 'POST'"), "no preview count");
    assert!(ignore.contains("readonly: true"), "the sender can be typed");
    assert!(ignore.contains("await formDialog({"), "not the in-page dialog");
    // P19.4: the mail's own view says which mail (the dialog also opens from a row that is not open).
    assert!(ignore.contains("const key = d.key;") && !ignore.contains("open.key") && !ignore.contains("if (!open) return;"), "the rule needs the mail open:\n{ignore}");
    // Reachable from the quiet «κανόνας…» beside the sender, where it is offered…
    let meta = function_body(&inbox, "metaNode");
    assert!(
        meta.contains("ignoreOffered(d) ? el('button', {\n        class: 'rule-link', type: 'button', title: t('mail.ignore.button'), 'data-act': 'rule-link',\n        onClick: () => ignoreNext(d),\n      }, t('mail.rule.link')) : null"),
        "the open mail has no «κανόνας…», or offers it where it did not:\n{meta}"
    );
    assert!(!meta.contains("remember-btn', type: 'button',\n        onClick: () => ignoreNext(d)"), "the lone «Αγνόηση και των επόμενων» button is still there");
    // …and from the row's «⋯», only where the open mail would offer it.
    let menu = function_body(&inbox, "rejectMenuItems");
    assert!(
        menu.contains("if (ruleOffered(e)) {\n    items.push('sep', { act: 'reject-rule', label: t('mail.reject.rule'), note: t('mail.ignore.title'), run: whenStill(id, ruleOffered, ruleFromRow) });"),
        "the menu has no «Κανόνας για τα επόμενα…», or offers it everywhere:\n{menu}"
    );
    assert!(inbox.contains("const ruleOffered = (e) => e.state !== 'failed' && ignoreOffered(e);"), "the row's rule is offered on other terms than the open mail's");
    let row = function_body(&inbox, "ruleFromRow");
    assert!(row.contains("if (ignoreOffered(d)) await ignoreNext(d);"), "the row's line does not open the same dialog:\n{row}");
    assert!(function_body(&inbox, "ignoredNode").contains("'mail.ignored.reprocess.done'"), "«Επεξεργασία κανονικά» says nothing");
    let offered = function_body(&inbox, "ignoreOffered");
    assert!(offered.contains("d.kind !== 'manual'") && offered.contains("d.outcome !== 'FAILED'"), "offered for a link added by hand or a failed mail");
    assert!(code("dialog.js").contains("export function formDialog({ title, content, confirm, onConfirm })"), "no form dialog");
    let admin = code("admin-maintenance.js");
    for call in ["api('/api/admin/mail-rules')", "/api/admin/mail-rules/${r.id}/enabled", "/api/admin/mail-rules/${r.id}/delete", "t(`admin.mailrules.b.${r.builtin}`)"] {
        assert!(admin.contains(call), "admin-maintenance.js lacks {call}");
    }
    let page = assets.get("admin.html").expect("admin.html shipped");
    let card = page.find("data-keywords=\"mail ignore rules κανόνες αγνόηση\"").expect("no rules card");
    assert!(card < page.find("data-keywords=\"recent mail reprocess\"").unwrap(), "the rules card is not above the recent mail");
    assert!(page.contains("id=\"mailrules-body\"") && page.contains("id=\"mailrules-add\""));

    let desk = desk_dictionary(&assets);
    for key in [
        "filter.ignored", "mail.ignored.by", "mail.ignored.reprocess", "mail.ignored.reprocess.done",
        "mail.ignore.button", "mail.ignore.title", "mail.ignore.sender", "mail.ignore.domain", "mail.ignore.subject",
        "mail.ignore.body", "mail.ignore.name", "mail.ignore.preview.one", "mail.ignore.preview.other",
        "mail.ignore.preview_jobs.one", "mail.ignore.preview_jobs.other", "mail.ignore.save", "mail.ignore.done", "mail.ignore.note",
    ] {
        assert!(desk.contains_key(key), "text.el.js has no `{key}`");
    }
    assert_eq!(desk["filter.ignored"], "Αγνοημένα");
    assert_eq!(desk["mail.ignore.button"], "Αγνόηση και των επόμενων");
    assert_eq!(desk["mail.reject.rule"], "Κανόνας για τα επόμενα…");
    assert_eq!(desk["mail.rule.link"], "κανόνας…");
    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        let words = dictionary(&assets, dict);
        for key in [
            "title", "about", "col.name", "col.sender", "col.subject", "col.body", "col.matches", "col.last", "col.on",
            "builtin", "never", "add", "edit", "delete", "delete_ask", "whole_domain",
            "b.transfer_receipts", "b.ad_delivery", "b.social_bulk", "b.alert_services",
        ] {
            assert!(words.contains_key(&format!("admin.mailrules.{key}")), "{dict} has no `admin.mailrules.{key}`");
        }
    }
}

/// P18.14: «Απόρριψη» on every mail row (P19.4: once, in the row's slot, which the
/// open mail shares; a neutral split button whose word is still one click with no
/// question and whose menu's first line is the same archive), «Επαναφορά» on an
/// archived one, the «Αρχειοθετημένα» filter, the undo that runs again only what
/// the server said was live, and every word in the dictionary.
#[test]
fn the_mail_archive_is_wired_and_worded() {
    let assets = all_assets();
    let inbox = assets.get("static/inbox.js").expect("inbox.js shipped");
    let filters = inbox.split("const FILTERS = [").nth(1).and_then(|s| s.split("];").next()).expect("FILTERS");
    assert!(filters.contains("'archived'"), "no «Αρχειοθετημένα» filter");
    assert!(function_body(inbox, "isUnread").contains("if (e.state === 'archived') return false;"), "an archived mail counts as unread");
    assert!(function_body(inbox, "createCard").contains("class: 'mail-quick'"), "no quick button beside the mail head");
    assert!(function_body(inbox, "paintHead").contains("quickButtons(e)"), "the row has no quick button");
    // P18.17: «Απόρριψη» on a mail not finished, «Επαναφορά» on one MCR archived.
    let quick = function_body(inbox, "quickButtons");
    assert!(quick.contains("return [rejectButton(e), moreButton(e)];") && quick.contains("if (e.state === 'archived') return e.mail_archived ? [restoreButton(e.key)] : [];"), "the row has no «Απόρριψη» / «Επαναφορά»");
    // P19.4: the open mail shows them once, in the slot at its top right (the same `.mail-quick`).
    assert!(!function_body(inbox, "detailNode").contains("archiveNode(") && !inbox.contains("function archiveNode("), "the open mail shows «Απόρριψη» a second time");
    let buttons = function_body(inbox, "rejectButton");
    assert!(buttons.contains("'mail.archive.button'") && function_body(inbox, "restoreButton").contains("t('action.restore')"), "«Απόρριψη» / «Επαναφορά» missing");
    // P22.2: a quiet word of its own (its menu is the row's «⋯»): one click, the same call; neutral.
    assert!(
        // P19.8: its title also names its key («Απόρριψη (E): …»), with the same explanation.
        buttons.contains(": keyTitle('mail.archive.button', 'E', 'mail.archive.title'),") && buttons.contains("onClick: (ev) => archiveMail(ev.currentTarget, e.key, null, advised),"),
        "«Απόρριψη» no longer archives in one click:\n{buttons}"
    );
    assert!(!buttons.contains("btn-danger"), "«Απόρριψη» is red again");
    // The menu's first line goes through the same archive call (the same receipt, P19.3), on the row as it is then.
    let menu = function_body(inbox, "rejectMenuItems");
    let first = menu.find("{ act: 'reject-this', label: t('mail.reject.this'), note: t('mail.archive.title'), run: whenStill(id, rejectable, (b, now) => archiveMail(b, now.key)) },").expect("the menu's first line is not «Απόρριψη αυτού του email» through archiveMail");
    assert!(menu.find("'sep'").is_some_and(|sep| first < sep), "«Απόρριψη αυτού του email» is not the first line:\n{menu}");
    let archive = function_body(inbox, "archiveMail");
    assert!(archive.contains("api('/api/mails/archive', { method: 'POST', body: { key, advised } })"), "the mail is never archived");
    assert!(archive.contains("await unarchiveWhenStopped(key);"), "the undo does not unarchive");
    // A video that ran a moment ago may still be stopping: the undo asks again every second for 10 s.
    let retry = function_body(inbox, "unarchiveWhenStopped");
    assert!(retry.contains("api('/api/mails/unarchive', { method: 'POST', body: { key } })"), "the undo does not unarchive");
    assert!(retry.contains("e.code !== 'STILL_STOPPING'"), "the undo does not wait for a stopping video");
    assert!(retry.contains("Date.now() + 10000") && retry.contains("setTimeout(resolve, 1000)"), "not every 1 s for 10 s");
    assert!(archive.contains("(r?.jobs || []).filter((j) => j.was === 'PENDING' || j.was === 'RUNNING')"), "the undo does not use the server's `was`");
    assert!(archive.contains("undoToast("), "no «Αναίρεση»");
    // P19.3: it answers in the mail's row.
    assert!(archive.contains("}, answerAt(row));"), "«Απόρριψη» answers away from its row");
    assert!(!archive.contains("confirmDialog") && !archive.contains("formDialog"), "«Απόρριψη» asks first");
    assert!(function_body(inbox, "unarchiveMail").contains("api('/api/mails/unarchive', { method: 'POST', body: { key } })"));

    let words = desk_dictionary(&assets);
    for key in [
        "filter.archived", "mail.archive.button", "mail.archive.title", "mail.archive.done", "mail.archive.done_jobs.one",
        "mail.archive.done_jobs.other", "mail.archive.delivering.one", "mail.archive.delivering.other", "mail.archive.undone",
        "mail.archived.badge", "mail.archived.text", "mail.unarchive.title", "mail.unarchive.done", "action.restore",
    ] {
        assert!(words.contains_key(key), "text.el.js has no `{key}`");
    }
    assert_eq!(words["filter.archived"], "Αρχειοθετημένα");
    assert_eq!(words["mail.archive.button"], "Απόρριψη");
    assert_eq!(words["mail.reject.this"], "Απόρριψη αυτού του email");
    assert_eq!(words["action.more"], "Περισσότερα");
    assert_eq!(
        words["mail.archive.title"],
        "Σταματά όλα τα βίντεο του email και το μεταφέρει στα Αρχειοθετημένα. Δεν διαγράφεται τίποτα."
    );
    assert_eq!(words["action.restore"], "Επαναφορά");
}

/// «Καθαρισμός λίστας» (P18.15): a button beside the search; the server counts
/// first, MCR confirms that count, only the counted mails are sent, and
/// «Αναίρεση» unarchives exactly the batch the server archived.
/// Negative control: sending the archive without `keys` (everything finished
/// at that moment, not the confirmed list) fails the body check.
#[test]
fn clearing_the_mail_list_is_wired_and_worded() {
    let assets = all_assets();
    let inbox = assets.get("static/inbox.js").expect("inbox.js shipped");
    // P22.2: the last line of «Περισσότερα ▾» (it was a button of the tab), with its explanation.
    assert!(
        function_body(inbox, "renderFilters").contains("{ act: 'clean-list', label: t('mail.clean.button'), note: t('mail.clean.title'), run: (b) => cleanList(b) },"),
        "no «Καθαρισμός λίστας»"
    );
    // «Αρχειοθέτηση όλων» on the «Τελείωσαν» line: the same route, count and question, for that
    // line's mails only. The route counts every ended mail, also one that waits for «Έγινε ingest»
    // or that asks for something: the line's button must not take those along.
    // Negative control: the `only` filter removed → fails.
    assert!(inbox.contains("const cleanFold = (f) => cleanList(f.act, foldKeys(f));"), "the line has no «Αρχειοθέτηση όλων»");
    let clean = function_body(inbox, "cleanList");
    assert!(clean.contains("const keys = (p?.keys || []).filter((key) => !only || only.includes(key));"), "the line's button archives mail of other sections:\n{clean}");
    let preview = clean.find("body: { preview: true }").expect("no count first");
    let confirm = clean.find("confirmDialog(").expect("no confirmation");
    let archive = clean.find("api('/api/mails/archive-finished', { method: 'POST', body: { keys } })").expect("the confirmed list is not what is sent");
    assert!(preview < confirm && confirm < archive, "the confirmation does not come between the count and the archive");
    assert!(clean.contains("tn('mail.clean.confirm', keys.length)"), "the confirmation does not show the count");
    assert!(clean.contains("const archived = r?.keys || [];"), "the undo does not use the server's batch");
    let undo = function_body(inbox, "undoBatch");
    assert!(clean.contains("undoBatch(archived, tn('mail.clean.done', archived.length));") && undo.contains("undoToast(") && undo.contains("api('/api/mails/unarchive-batch', { method: 'POST', body: { keys } })"), "the undo does not unarchive the batch");

    let words = desk_dictionary(&assets);
    for key in [
        "mail.clean.button", "mail.clean.title", "mail.clean.none", "mail.clean.confirm.one", "mail.clean.confirm.other",
        "mail.clean.kept.one", "mail.clean.kept.other", "mail.clean.done.one", "mail.clean.done.other", "mail.clean.undone",
    ] {
        assert!(words.contains_key(key), "text.el.js has no `{key}`");
    }
    assert_eq!(words["mail.clean.button"], "Καθαρισμός λίστας");
    assert_eq!(words["mail.clean.fold"], "Αρχειοθέτηση όλων");
}

/// P18.17: «Ολοκληρώθηκε» and «Αρχειοθέτηση» beside «Αφαίρεση» on the Email
/// tab's cards; archive is never offered for a job in work; the polled
/// signatures carry the new fields (P12.3); the one-line rules are in app.css;
/// the admin report has words for the new touch reasons. P19.6: the same gates
/// in the one builder; «Αρχειοθέτηση» and «Αφαίρεση» in «Περισσότερα ▾», in its
/// one order (MORE_ORDER), each with its line of explanation; one button size.
/// Negative control: two lines of MORE_ORDER swapped → fails.
#[test]
fn job_cards_offer_done_and_archive_beside_remove() {
    let assets = all_assets();
    let inbox = &assets["static/inbox.js"];
    let desk = &assets["static/desk.js"];
    let more = function_body(inbox, "moreNode");
    assert!(more.contains("jobActions(j, {"), "the card does not draw the builder's actions");
    // P19.6: «Ολοκληρώθηκε» and «Αρχειοθέτηση» are offered for the same states as before (the gates
    // canFinish / canArchive); «Ολοκληρώθηκε» on the card, «Αρχειοθέτηση» and «Αφαίρεση» in
    // «Περισσότερα ▾», in its one order, «Αφαίρεση» last after a separator, each with its line.
    assert_eq!(gate(desk, "finish", "mail"), "(j) => canFinish(j) && j.status !== 'AWAITING_APPROVAL'", "finish has another gate");
    for ctx in ["mail", "queue", "review", "completed"] {
        assert_eq!(gate(desk, "archive", ctx), "(j) => canArchive(j)", "archive has another gate on {ctx}");
    }
    let order = desk.split("export const MORE_ORDER = [").nth(1).and_then(|s| s.split("];").next()).expect("MORE_ORDER");
    assert_eq!(
        order,
        "'retry', 'cut', 'rename', 'redownload', 'undo-done', 'undo-ingest', 'history', 'archive', 'cancel', 'remove'",
        "the menu's lines are not in the agreed order"
    );
    assert!(desk.contains("const DANGER = ['cancel', 'remove'];"), "«Ακύρωση» / «Αφαίρεση» are not the red lines");
    let builder = function_body(desk, "jobActions");
    assert!(
        builder.contains("if (danger && lines.length && !lines.some((l) => l !== 'sep' && l.danger)) lines.push('sep');")
            && builder.contains("for (const act of moreActs(j, opts)) {"),
        "the menu has no separator before what throws work away, or is not in MORE_ORDER:\n{builder}"
    );
    assert!(function_body(desk, "moreActs").contains("return MORE_ORDER.filter((act) => offers(act, job, opts) &&"), "the menu's lines are not taken in MORE_ORDER");
    // P19.3: the pressed control's card is the anchor of the answer.
    assert!(builder.contains("finish: (j, anchor) => finishJob(j, after, anchor),") && builder.contains("archive: (j, anchor) => archiveJob(j, after, anchor),"));
    let words = desk_dictionary(&assets);
    for (key, text) in [
        ("card.note.archive", "Κρύβει το βίντεο. Δεν σταματά και δεν διαγράφει τίποτα."),
        ("card.note.cancel", "Η λήψη σταματά και δεν ξαναρχίζει μόνη της. Το βίντεο μένει στη λίστα ως ακυρωμένο."),
        ("card.note.remove_live", "Σταματά τη λήψη και κρύβει το βίντεο. Τα ημιτελή αρχεία του σβήνονται."),
        ("card.note.remove", "Κρύβει το βίντεο. Τα ημιτελή αρχεία του σβήνονται."),
        ("card.note.redownload", "Κατεβάζει ξανά το ίδιο βίντεο."),
        ("action.redownload", "Νέα λήψη…"),
        ("card.undo_done", "Αναίρεση ολοκλήρωσης"),
        ("card.undo_ingest", "Αναίρεση ingest"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    let menu_words = desk.split("const ACT_WORDS = {").nth(1).and_then(|s| s.split("\n};").next()).expect("ACT_WORDS");
    for act in ["retry", "rename", "redownload", "'undo-done'", "'undo-ingest'", "history", "archive"] {
        let line = menu_words.lines().find(|l| l.trim_start().starts_with(&format!("{act}: () => ["))).unwrap_or_else(|| panic!("no words for {act}"));
        assert!(line.matches("t('").count() == 2, "the line {act} has no explanation: {line}");
    }
    // «Αφαίρεση» says «Σταματά τη λήψη» only for a video that waits or runs (the gates' isLive).
    assert!(
        menu_words.contains("  remove: (j) => [t('action.remove'), t(isLive(j) ? 'card.note.remove_live' : 'card.note.remove')],")
            && function_body(desk, "jobActions").contains("const [label, note] = ACT_WORDS[act](j, opts);"),
        "«Αφαίρεση»'s explanation does not follow the video's state:\n{menu_words}"
    );
    // P19.8 (from the P19.6 review): «Ακύρωση» says what is true on its tab, chosen by the context
    // GATES uses. In the mail the cancelled video stays listed; the queue lists only what waits or
    // runs (GATES.cancel.queue is isLive), and its mail in «Εισερχόμενα» still shows it.
    assert!(
        menu_words.contains("  cancel: (j, o) => [t('action.cancel'), t(o.ctx === 'queue' ? 'card.note.cancel_queue' : 'card.note.cancel')],"),
        "«Ακύρωση» says the same on every tab:\n{menu_words}"
    );
    assert_eq!(gate(desk, "cancel", "queue"), "(j) => isLive(j)", "the queue offers «Ακύρωση» on another job");
    assert_eq!(gate(desk, "cancel", "review"), "never");
    assert_eq!(gate(desk, "cancel", "completed"), "never");
    assert_eq!(
        words.get("card.note.cancel_queue").map(String::as_str),
        Some("Η λήψη σταματά και δεν ξαναρχίζει μόνη της. Το βίντεο φεύγει από το «Σε εξέλιξη»· το βρίσκετε στα «Εισερχόμενα»."),
    );
    assert_eq!(words.get("tab.queue").map(String::as_str), Some("Σε εξέλιξη"), "the note names a tab that is not there");
    assert_eq!(words.get("tab.email").map(String::as_str), Some("Εισερχόμενα"), "the note names a tab that is not there");
    // One small size on a card, 24 px on a one-line card; groups 16 px apart, 8 px inside.
    let app = &assets["static/app.css"];
    for rule in [
        ".jc-actions { margin-top: 10px; display: flex; flex-wrap: wrap; align-items: center; gap: 8px 16px; }",
        ".act-next, .act-help, .act-end { display: flex; flex-wrap: nowrap; align-items: center; gap: 8px; }",
        ".act-end { margin-left: auto; }",
        ".jc-actions .btn { min-height: 28px; padding: 4px 10px; font-size: 12.5px;",
        ".jcard.compact .jc-actions .btn { min-height: 24px; padding: 2px 8px; }",
        ".menu .menu-item.danger { color: var(--bad); }",
    ] {
        assert!(app.contains(rule), "app.css lacks {rule}");
    }
    assert!(function_body(desk, "finishJob").contains("`/api/jobs/${job.id}/done`"), "«Ολοκληρώθηκε» does not call /done");
    assert!(function_body(desk, "archiveJob").contains("`/api/jobs/${job.id}/archive`"));
    assert!(!desk.contains("/mark-done") && !inbox.contains("/mark-done") && !assets["static/mcr.js"].contains("/mark-done"), "the desk still calls /mark-done");
    let archivable = desk.split("const ARCHIVABLE = [").nth(1).and_then(|s| s.split("];").next()).expect("ARCHIVABLE");
    for live in ["PENDING", "RUNNING", "AWAITING_APPROVAL"] {
        assert!(!archivable.contains(live), "archive is offered for {live}");
    }
    let sig = inbox.split("const jobSig = (j) =>").nth(1).and_then(|s| s.split(";\n").next()).expect("jobSig");
    for field in ["j.done_at", "j.removed_kind", "j.same_video_as"] {
        assert!(sig.contains(field), "jobSig misses {field}: a poll would not redraw the card");
    }
    assert!(function_body(inbox, "railShape").contains("j.removed_kind"), "railShape misses removed_kind");
    let css = &assets["static/app.css"];
    assert!(css.contains(".jcard.compact "), "no one-line rules");
    let overview = &assets["static/admin-overview.js"];
    let reasons = overview.split("const TOUCH_REASONS = [").nth(1).and_then(|s| s.split("];").next()).unwrap();
    assert!(reasons.contains("'marked_done'") && reasons.contains("'archive'"), "{reasons}");
    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        let words = dictionary(&assets, dict);
        for key in ["admin.touch.marked_done", "admin.touch.archive"] {
            assert!(words.contains_key(key), "{dict} has no {key}");
        }
    }
    let words = desk_dictionary(&assets);
    assert_eq!(words["action.done"], "Ολοκληρώθηκε");
    assert_eq!(words["action.archive"], "Αρχειοθέτηση");
    assert_eq!(words["desk.done.title_manual"], "Το βίντεο μπήκε στο Dalet με το χέρι.");
    assert_eq!(words["desk.done.title_closed"], "Κλείσιμο: το σύστημα δεν θα δώσει αρχείο για αυτό το βίντεο.");
    assert_eq!(words["desk.same_video"], "Ίδιο βίντεο με #{n}");
    // The one button replaces «Το έβαλα στο Dalet» everywhere (lead decision 2).
    for module in ["desk.js", "inbox.js", "mcr.js", "approval.js"] {
        assert!(!assets[&format!("static/{module}")].contains("desk.markdone.button"), "{module} still draws «Το έβαλα στο Dalet»");
    }
}

/// P18.17 UI: the state of a row comes from one function in status.js that
/// names all six states (P18.28 added `ingested`), every list uses it, and
/// app.css colours each one (with a dark-only palette, the tints are in the
/// one scheme).
#[test]
fn every_row_takes_its_colour_from_one_state_function() {
    let assets = all_assets();
    let status = &assets["static/status.js"];
    let states = status.split("export const ROW_STATES = [").nth(1).and_then(|s| s.split("];").next()).expect("ROW_STATES");
    let body = function_body(status, "rowState");
    let css = &assets["static/app.css"];
    for state in ["done", "ingested", "failed", "mcr", "work", "off"] {
        assert!(states.contains(&format!("'{state}'")), "ROW_STATES lacks {state}");
        assert!(body.contains(&format!("return '{state}'")) || body.contains(&format!("? '{state}'")) || body.contains(&format!(": '{state}'")), "rowState never says {state}");
        assert!(css.contains(&format!(".row-{state}")), "app.css has no .row-{state}");
    }
    assert!(!css.contains("prefers-color-scheme"), "a second colour scheme needs its own tints");
    // Used by every list that draws a job row.
    let inbox = &assets["static/inbox.js"];
    assert!(function_body(inbox, "paintJob").contains("rowState(j)") && function_body(inbox, "entryRowState").contains("map(rowState)"));
    let mcr = &assets["static/mcr.js"];
    for card in ["activeCard", "deliveredCard", "reviewCard"] {
        assert!(function_body(mcr, card).contains("rowClass(rowState(job))"), "{card} is not tinted by rowState");
    }
    // The row's state before the signature check, so it does not wait for a change (P12.3). P22.2: a
    // mail's row is one line in every state, so none folds; a video's card still does (paintJob).
    let head = function_body(inbox, "paintHead");
    assert!(head.find("classList.toggle(rowClass(s), s === row)").unwrap() < head.find("if (sig === c.sig) return;").unwrap());
    assert!(function_body(inbox, "close").contains("paintHead(c)"), "a closed mail's row stays drawn as open");
}

/// P18.30: the assist journal card in /admin «Συντήρηση»: after the recent
/// mail, wired to its two routes, every code worded in both languages.
#[test]
fn the_assist_journal_is_wired_and_worded() {
    let assets = all_assets();
    let admin = assets.get("static/admin-maintenance.js").expect("admin-maintenance.js shipped");
    assert!(admin.contains("api('/api/admin/assist-journal?"), "the card never asks the server");
    let load = function_body(admin, "loadAssistJournal");
    assert!(!load.contains("innerHTML"), "markup from a string");
    assert!(function_body(admin, "init").contains("loadAssistJournal();"), "not loaded with the section");

    let page = assets.get("admin.html").expect("admin.html shipped");
    let card = page.find("id=\"assist-journal\"").expect("no assist journal card");
    assert!(card > page.find("data-keywords=\"recent mail reprocess\"").unwrap(), "the card is not after the recent mail");
    for id in ["href=\"/api/admin/assist-journal.csv\"", "id=\"assist-body\"", "id=\"assist-counts\"", "id=\"assist-trigger\"", "id=\"assist-outcome\"", "id=\"assist-refresh\""] {
        assert!(page[card..].contains(id), "the card lacks {id}");
    }

    // The codes the page offers are the server's.
    for (list, js) in [
        (omni_core::models::ASSIST_TRIGGERS, "const ASSIST_TRIGGERS = ["),
        (omni_core::models::ASSIST_CALLS, "const ASSIST_CALLS = ["),
        (omni_core::models::ASSIST_JOURNALIST_OUTCOMES, "const ASSIST_JOURNALIST = ["),
    ] {
        let line = admin.split(js).nth(1).and_then(|s| s.split("];").next()).unwrap_or_else(|| panic!("no {js}"));
        let quoted: Vec<String> = list.iter().map(|c| format!("'{c}'")).collect();
        assert_eq!(line, quoted.join(", "), "{js}");
    }

    let mut keys: Vec<String> = [
        "title", "about", "csv", "all", "empty", "filter_trigger", "filter_outcome", "col.when", "col.triggers",
        "col.rules", "col.call", "col.model", "col.word", "col.ms", "col.mcr", "counts.days", "counts.triggers",
        "counts.calls", "counts.journalist", "counts.words", "counts.renames", "counts.median", "counts.none", "usage.today",
        "usage.month", "usage.line", "usage.cost",
    ]
    .iter()
    .map(|k| format!("admin.assist.{k}"))
    .collect();
    keys.extend(omni_core::models::ASSIST_TRIGGERS.iter().map(|c| format!("admin.assist.trigger.{c}")));
    keys.extend(omni_core::models::ASSIST_CALLS.iter().map(|c| format!("admin.assist.call.{c}")));
    keys.extend(omni_core::models::ASSIST_JOURNALIST_OUTCOMES.iter().map(|c| format!("admin.assist.j.{c}")));
    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        let words = dictionary(&assets, dict);
        for key in &keys {
            assert!(words.contains_key(key), "{dict} has no `{key}`");
        }
    }
    assert_eq!(dictionary(&assets, "static/admin-text.el.js")["admin.assist.title"], "Ημερολόγιο βοηθού (LLM)");
    assert_eq!(dictionary(&assets, "static/admin-text.en.js")["admin.assist.title"], "Assist journal (LLM)");
}

/// P18.28 «Έγινε ingest»: the button on a delivered card and on a mail's
/// line, its undo, the blue state (one line like done), the polled
/// signatures, and the words. Negative control: drop the `ingest` next step
/// from `jobActions` → the first assertion fails.
#[test]
fn ingest_done_is_wired_coloured_and_worded() {
    let assets = all_assets();
    let inbox = &assets["static/inbox.js"];
    let desk = &assets["static/desk.js"];
    let status = &assets["static/status.js"];
    let more = function_body(inbox, "moreNode");
    // P19.6: «Έγινε ingest» is a delivered card's next step on every tab, a state outline in its done
    // colour; «Αναίρεση ingest» (the lasting undo) is in the Email tab card's «Περισσότερα ▾».
    let builder = function_body(desk, "jobActions");
    assert!(
        function_body(desk, "nextStep").contains("if (isDelivered(job)) return offers('ingest', job, opts) ? 'ingest' : null;")
            && ["mail", "queue", "completed"].iter().all(|ctx| gate(desk, "ingest", ctx) == "(j) => !isGone(j) && canIngest(j)")
            && builder.contains("else if (next === 'ingest') first = button('ingest', 'btn btn-state', t('action.ingest'), t('desk.ingest.title'));"),
        "the delivered card has no «Έγινε ingest» as its next step:\n{builder}"
    );
    assert!(more.contains("ctx: 'mail',") && gate(desk, "undo-ingest", "mail") == "(j) => !isGone(j) && !!j.ingested_at", "an ingested card has no «Αναίρεση ingest»");
    assert!(builder.contains("'undo-ingest': (j) => uningestJob(j, after),"), "«Αναίρεση ingest» does not take the mark back");
    // P19.3: the pressed control's card is the anchor of the answer.
    assert!(builder.contains("ingest: (j, anchor) => ingestJob(j, after, anchor),"));
    assert!(function_body(desk, "ingestJob").contains("`/api/jobs/${job.id}/ingested`"));
    assert!(function_body(desk, "ingestJob").contains("undoToast(") && function_body(desk, "ingestJob").contains("uningestJob(job, after)"));
    assert!(function_body(desk, "uningestJob").contains("`/api/jobs/${job.id}/uningested`"));
    let can = desk.split("export const canIngest = (job) =>").nth(1).and_then(|s| s.split(";\n").next()).expect("canIngest");
    assert!(can.contains("job.status === 'COMPLETED'") && can.contains("job.file_path") && can.contains("!job.ingested_at"), "{can}");
    // The mail's line: one button for every delivered video not yet marked. P19.4: the row's next
    // step, an outline in its done colour, never the filled cyan of «+ Προσθήκη συνδέσμου».
    assert!(function_body(inbox, "quickButtons").contains("if (e.to_ingest > 0) return [ingestMailButton(e),"));
    let line = function_body(inbox, "ingestMailButton");
    assert!(line.contains("class: 'btn btn-state', type: 'button'") && !line.contains("btn-primary"), "«Έγινε ingest (n)» is not a state outline:\n{line}");
    assert!(function_body(inbox, "ingestMail").contains("api('/api/mails/ingested', { method: 'POST', body: { key: e.key } })"));
    assert!(function_body(inbox, "ingestMail").contains("`/api/jobs/${id}/uningested`"), "the mail's undo does not take each mark back");
    // P18.28 F1: the mail's undo counts only a file moved back as back; a refusal
    // (the file kept in Ingested) is reported in its own words, never as done.
    // Negative control: count every answer as `back` → fails.
    let undo = function_body(inbox, "ingestMail");
    assert!(undo.contains("if (r && r.kind === 'moved_back') back += 1;"), "the mail's undo counts a kept file as moved back");
    assert!(undo.contains("else if (r && r.kind === 'left') cleared += 1;"));
    assert!(undo.contains("catch (err) { stayed.push(`#${id}: ${err.message}`); }"), "a refused undo is not reported");
    assert!(undo.contains("if (stayed.length) toast(stayed.join(' · '), 'warn');"));
    assert!(undo.contains("tn('mail.ingest.undone.back', back)") && !undo.contains("t('mail.ingest.undone')"));
    // A poll redraws what changed.
    let sig = inbox.split("const jobSig = (j) =>").nth(1).and_then(|s| s.split(";\n").next()).expect("jobSig");
    assert!(sig.contains("j.ingested_at") && sig.contains("j.ingested_by"), "jobSig misses the ingest fields");
    let head = function_body(inbox, "paintHead");
    assert!(head.contains("e.to_ingest") && head.contains("e.ingested"), "the mail's signature misses the ingest counts");
    // Its own state, row and tone: blue, one line like done, never green.
    assert!(status.contains("const INGESTED = row('INGESTED', 'ingested');"));
    assert!(function_body(status, "jobInfo").contains("if (job && job.ingested_at) return INGESTED;"));
    assert!(function_body(status, "rowState").contains("if (job.ingested_at) return 'ingested';"));
    assert!(function_body(status, "isCompactState").contains("state === 'ingested'"));
    let tones = status.split("export const TONES = {").nth(1).and_then(|s| s.split("};").next()).unwrap();
    assert!(tones.lines().any(|l| l.trim() == "ingested: { mark: '⇲' },"), "no ingested mark");
    let css = format!("{}\n{}", assets["static/app.css"], assets["static/status.css"]);
    for selector in [".row-ingested", ".badge.ingested ", ".tag.ingested ", ".seg.ingested ", ".legend i.ingested "] {
        assert!(css.contains(selector), "no `{selector}` rule");
    }
    assert!(css.contains(".jcard.row-ingested, .card.row-ingested { border-left: 4px solid var(--info); }"));
    let info = css_var(&css, "info");
    assert!(contrast(&info, &css_var(&css, "bg")) >= 4.5, "the ingested badge's word is not readable");
    assert!(contrast(&info, "#061631") >= 4.5, "the ingested tag's mark is not readable");
    let words = desk_dictionary(&assets);
    assert_eq!(words["action.ingest"], "Έγινε ingest");
    assert_eq!(words["status.INGESTED.label"], "Έγινε ingest");
    assert_eq!(words["action.undo_ingest"], "Αναίρεση");
    for key in [
        "status.INGESTED.short", "status.INGESTED.phrase", "status.INGESTED.user", "tone.ingested", "desk.ingest.title",
        "desk.ingest.moved", "desk.ingest.missing", "desk.ingest.pending", "desk.ingest.undone", "desk.ingest.left",
        "mail.ingest.button", "mail.sum.ready", "mail.sum.in_dalet", "mail.ingest.done.one", "mail.ingest.done.other",
        "mail.ingest.missing.one", "mail.ingest.missing.other", "mail.ingest.undone.back.one", "mail.ingest.undone.back.other",
        "mail.ingest.undone.cleared.one", "mail.ingest.undone.cleared.other", "mail.job.ingested_by",
    ] {
        assert!(words.get(key).is_some_and(|w| !w.is_empty()), "text.el.js has no `{key}`");
    }
}

/// P19.4: the mail row's action slot has one colour logic and one menu. Nothing in it is red or
/// filled cyan; it holds one text button and one icon button at most, never touching; «Απόρριψη» is
/// a quiet word (P22.2: no second half); «Έγινε ingest (n)» is a state outline. The menu is one helper in
/// desk.js: made when it opens, in the button's row (a redraw that drops the button drops it, the
/// pointer on it is on the list), one at a time, from the keyboard, shut by Escape/Tab (focus back
/// to its button) and by a press elsewhere, turned up near the window's bottom, never under the
/// sticky header. The 5 s refresh leaves an open menu alone unless the slot is rebuilt (then it
/// shuts first), a redraw that removes or hides the row shuts it, and an open menu keeps the list
/// still. A line acts on the row as it is at the click. The status words carry their marks.
/// Negative controls: `btn-danger` back on «Απόρριψη» → fails (colour); Escape dropped from
/// `menuKeys` → fails (menu).
#[test]
fn the_row_slot_has_one_colour_logic() {
    let assets = all_assets();
    let src = |name: &str| -> String {
        let s = assets.get(&format!("static/{name}")).unwrap_or_else(|| panic!("{name} shipped"));
        s.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let inbox = src("inbox.js");
    let desk = src("desk.js");
    let css = assets.get("static/app.css").expect("app.css shipped");
    let words = desk_dictionary(&assets);

    // One colour logic: no red and no filled cyan anywhere in the slot or its menus.
    for name in ["quickButtons", "rejectButton", "restoreButton", "ingestMailButton", "moreButton", "secondItems", "rejectMenuItems"] {
        let body = function_body(&inbox, name);
        for class in ["btn-danger", "btn-primary"] {
            assert!(!body.contains(class), "{name} puts {class} in the row's slot:\n{body}");
        }
    }
    assert!(function_body(&inbox, "ingestMailButton").contains("class: 'btn btn-state'"), "«Έγινε ingest (n)» is not the state outline");
    assert!(css.contains(".btn.btn-state { color: var(--ok); border-color: var(--ok); background: transparent; }"), "no state outline style");
    // One text button and one icon button at most: beside «Έγινε ingest (n)» the second action is «⋯».
    assert!(
        function_body(&inbox, "quickButtons").contains("if (e.to_ingest > 0) return [ingestMailButton(e), secondItems(e).length ? moreButton(e) : null].filter(Boolean);"),
        "the slot can hold two text buttons"
    );
    let more = function_body(&inbox, "moreButton");
    assert!(more.contains("{ class: 'btn btn-icon btn-more', 'aria-label': t('action.more'), title: t('action.more'), 'data-act': 'more' }"), "«⋯» has no name:\n{more}");
    assert!(css.contains(".mail .mail-quick .btn.btn-more, .btn.btn-more { min-width: 28px; width: 28px; height: 28px;"), "«⋯» is under 28 px");
    // Never touching: a flex row with a gap; every target at least 28 px, every menu line 36 px.
    assert!(css.contains(".mail-quick { flex: none; display: flex; align-items: center; justify-content: flex-end; gap: 8px;"), "the slot's buttons touch");
    assert!(css.contains(".mail-quick .btn { min-height: 28px;") && css.contains(".menu-item { min-height: 36px;"), "a target is too small");
    // P22.2: one menu per row, «⋯»: «Απόρριψη» has no second half; each row that can be rejected has both.
    assert!(!inbox.contains("btn-split") && !css.contains("btn-split"), "the row has a second menu");
    assert!(function_body(&inbox, "quickButtons").contains("return [rejectButton(e), moreButton(e)];"), "a row that can be rejected has no menu");

    // The menu helper: one, in desk.js, exported for the video cards (P19.6).
    for export in [
        "export function menuButton(attrs, content, items, { onClose = null } = {})",
        "export function closeMenu(refocus = false)",
        "export function menuOpenIn(container)",
        "export function closeMenuIn(container)",
        "export function reapMenu()",
    ] {
        assert!(desk.contains(export), "desk.js lacks {export}");
    }
    assert!(!inbox.contains("role: 'menu'") && !inbox.contains("role: 'menuitem'"), "inbox.js builds a menu of its own");
    let button = function_body(&desk, "menuButton");
    assert!(button.contains("'aria-haspopup': 'menu', 'aria-expanded': 'false'"), "the menu's button does not say it opens one");
    assert!(button.contains("if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp') return;"), "↓/↑ on the button do not open it");
    assert!(button.contains("if (shownMenu && shownMenu.button === button) closeMenu(true);"), "a second press does not shut it");
    let open = function_body(&desk, "openMenu");
    assert!(open.starts_with("button, items, last, onClose) {\n  closeMenu(false);"), "two menus can be open at once:\n{open}");
    for needle in [
        "const lines = (items() || []).filter(Boolean);",
        "class: 'menu menu-notes', role: 'menu',",
        "class: 'menu-item', type: 'button', role: 'menuitem', tabindex: '-1', 'data-act': `menu-${line.act}`,",
        "onClick: () => {\n        closeMenu(true);\n        line.run(button);\n      },",
        "el('span', { class: 'mi-label' }, line.label), line.note ? el('span', { class: 'mi-note' }, line.note) : null",
        "wrap.append(menu);",
        "button.setAttribute('aria-expanded', 'true');",
        "document.addEventListener('pointerdown', outsideMenu, true);",
        "window.addEventListener('scroll', placeMenu, { capture: true, passive: true });",
        "if (first) first.focus({ preventScroll: true });",
    ] {
        assert!(open.contains(needle), "openMenu lacks {needle}:\n{open}");
    }
    // The menu goes into its button's own `.menu-wrap` (in the row), never elsewhere: a redraw of the
    // row takes it along.
    assert!(open.contains("const wrap = button.closest('.menu-wrap');") && open.matches(".append(menu)").count() == 1, "the menu is put somewhere other than its button's wrap:\n{open}");
    // The row with the menu is above the others, and its panel clips nothing (P22.2: its rows carry
    // its corners), so the menu opens over the next section.
    let panel = css.split("\n.ib-panel {").nth(1).and_then(|s| s.split('}').next()).expect("the panel");
    assert!(!panel.contains("overflow") && !panel.contains("backdrop-filter") && !panel.contains("z-index"), "a panel cuts or covers a row's menu: {panel}");
    assert!(css.contains(".mail.menu-open { overflow: visible; z-index: 30; }"), "a row's open menu is under the rows after it");
    // One menu per desk: a tab switch (click or keyboard) and a page put out of view shut it.
    assert!(function_body(&src("mcr.js"), "switchTab").starts_with("name) {\n  closeMenu(false);\n  currentTab = name;"), "a menu stays open in a hidden tab");
    assert!(desk.contains("document.addEventListener('visibilitychange', () => {\n  if (document.hidden) closeMenu(false);\n});"), "a menu stays open in a hidden page");
    let keys = function_body(&desk, "menuKeys");
    for needle in [
        "if (ev.key === 'ArrowDown') to = (at + 1) % all.length;",
        "else if (ev.key === 'ArrowUp') to = (at - 1 + all.length) % all.length;",
        "else if (ev.key === 'Home') to = 0;",
        "else if (ev.key === 'End') to = all.length - 1;",
        "else if (ev.key === 'Escape' || ev.key === 'Tab') {\n    ev.preventDefault();\n    ev.stopPropagation();\n    closeMenu(true);",
    ] {
        assert!(keys.contains(needle), "the menu's keys lack {needle}:\n{keys}");
    }
    let outside = function_body(&desk, "outsideMenu");
    assert!(outside.contains("if (shownMenu.menu.contains(ev.target) || shownMenu.button.contains(ev.target)) return;\n  closeMenu(false);"), "a press elsewhere does not shut it:\n{outside}");
    let close = function_body(&desk, "closeMenu");
    for needle in [
        "document.removeEventListener('pointerdown', outsideMenu, true);",
        "menu.remove();",
        "button.setAttribute('aria-expanded', 'false');",
        "if (refocus && button.isConnected && button.offsetParent !== null) button.focus({ preventScroll: true });",
        "if (onClose) onClose();",
    ] {
        assert!(close.contains(needle), "closeMenu lacks {needle}:\n{close}");
    }
    // Placed under its button, right edges aligned; up near the bottom; never under the header.
    let place = function_body(&desk, "placeMenu");
    assert!(place.contains("document.querySelector('.topbar')") && place.contains("if (box.top < top || box.top >= bottom) {"), "a scrolled menu goes under the header:\n{place}");
    assert!(place.contains("const up = need > bottom - box.bottom - 8 && need <= box.top - top - 8;") && place.contains("menu.classList.toggle('up', up);"), "the menu does not turn up:\n{place}");
    assert!(css.contains(".menu.up { top: auto; bottom: calc(100% + 6px); }") && css.contains(".mail.menu-open { overflow: visible; z-index: 30;"), "the row clips its menu");
    assert!(assets["static/status.css"].contains(".menu {\n  position: absolute; right: 0; top: calc(100% + 6px); z-index: 50;"), "the menu does not align to its button's right edge");

    // (a) The 5 s refresh: the slot is rebuilt only when its set of buttons changes, and then its menu shuts
    // first; a row redrawn as a receipt, gone or folded shuts its menu (no orphan).
    let head = function_body(&inbox, "paintHead");
    assert!(head.contains("if (quickSig !== c.quickSig) {\n    c.quickSig = quickSig;\n    closeMenuIn(c.quick);\n    keepFocus(c.card, () => c.quick.replaceChildren(...quickButtons(e)));"), "a rebuilt slot leaves its menu open:\n{head}");
    let list = function_body(&inbox, "renderList");
    assert!(list.find("restoreFocus(host, addr);").unwrap() < list.rfind("reapMenu();").unwrap(), "a redrawn list leaves a menu without its row:\n{list}");
    assert!(function_body(&inbox, "applyFolds").contains("reapMenu();"), "a folded row keeps its menu open");
    let reap = function_body(&desk, "reapMenu");
    assert!(reap.contains("(!shownMenu.button.isConnected || shownMenu.button.offsetParent === null)"), "{reap}");
    // (i) An open menu holds the list still, wherever the pointer is; its shutting lets it go.
    let aim = function_body(&inbox, "inList");
    assert!(aim.find("if (menuOpenIn(host)) return true;").is_some_and(|m| m < aim.find("return mouseIn").unwrap()), "an open menu does not hold the list:\n{aim}");
    assert!(inbox.contains("const menuClosed = () => setTimeout(leftSoon, 0);") && more.contains("{ onClose: menuClosed },"), "a shut menu leaves the list held");
    // (b) A line acts on the row as it is at the click, from the newest data.
    assert!(inbox.contains("const liveEntry = (id) => entries.find((x) => entryId(x) === id) || cards.get(id)?.entry || null;"));
    let still = function_body(&inbox, "whenStill");
    assert!(still.contains("const now = liveEntry(id);\n    if (now && applies(now)) return act(button, now);") && still.contains("paintHead(c);"), "a line acts on a stale row:\n{still}");
    assert!(more.contains("() => secondItems(liveEntry(id) || e),"), "a menu is made from the entry its button was drawn with");
    assert!(inbox.contains("const rejectable = (e) => e.kind !== 'manual' && e.state !== 'archived' && e.state !== 'done';"));
    // (e) The rule from a folded row: its view loaded first (the call that opens a mail), the button
    // busy meanwhile, the mail not opened.
    let rule = function_body(&inbox, "ruleFromRow");
    assert!(rule.contains("api(`/api/mails/view?${new URLSearchParams({ kind: e.kind, key: e.key })}`)") && function_body(&inbox, "loadDetail").contains("api(`/api/mails/view?${new URLSearchParams({ kind: want.kind, key: want.key })}`)"), "the row's rule does not load the mail's view:\n{rule}");
    assert!(rule.contains("button.setAttribute('aria-busy', 'true');") && rule.contains("} finally {\n      button.removeAttribute('aria-busy');"), "the button is not busy while the view loads:\n{rule}");
    assert!(!rule.contains("toggle(") && !rule.contains("open = "), "the rule opens the mail:\n{rule}");
    assert!(button.matches("button.getAttribute('aria-busy') !== 'true'").count() == 2, "a busy button opens its menu again");
    // (f) «Επαναφορά» of an archived mail stays in the slot (beside «Έγινε ingest (n)», under «⋯»).
    let second = function_body(&inbox, "secondItems");
    assert!(second.contains("{ act: 'restore', label: t('action.restore'), note: t('mail.unarchive.title'), run: whenStill(id, archived, (b, now) => unarchiveMail(b, now.key)) }"), "«Επαναφορά» is out of reach:\n{second}");
    assert!(second.contains("return rejectMenuItems(e);"), "«⋯» lacks «Απόρριψη»");
    // …and an opened archived mail still says what archived means: a notice line, no second button.
    let body = function_body(&inbox, "detailNode");
    assert!(
        body.contains("if (d.archived_at) {\n    root.append(el('div', { class: 'md-notes md-archived' }, el('div', { class: 'note-line' }, icon('info'), el('span', {}, t('mail.archived.text')))));\n  }"),
        "an opened archived mail does not say what that means:\n{body}"
    );
    assert!(!body.contains("mailButtons(") && !body.contains("unarchiveMail("), "the open mail's body has a second «Επαναφορά»");
    // (d) One request per press: an action started from «Απόρριψη», from its menu, from
    // «⋯» or «Έγινε ingest (n)» turns off the whole slot while it runs, and turns it on again on failure.
    let busy = function_body(&inbox, "slotBusy");
    assert!(
        busy.contains("const slot = button.closest('.mail-quick');\n  for (const b of slot ? slot.querySelectorAll('button') : [button]) b.disabled = on;"),
        "only the pressed button is turned off: the other half sends a second request:\n{busy}"
    );
    for action in ["archiveMail", "archiveDoneMail", "unarchiveMail", "ingestMail"] {
        let body = function_body(&inbox, action);
        assert!(body.contains("button.disabled = true;\n  slotBusy(button, true);"), "{action} leaves the rest of its slot live:\n{body}");
        let caught = body.find("} catch (").expect("a catch");
        assert!(body[caught..].contains("button.disabled = false;\n") && body[caught..].contains("slotBusy(button, false);"), "{action} leaves its slot off after a failure:\n{body}");
    }

    // (g) The status words (P22.2: the one thing to read, the rest dim under it): each part with its
    // tone's mark; what needs MCR, most urgent first, in the row's own tone.
    let sum = function_body(&inbox, "rowStatus");
    for needle in [
        "const part = (name, key) => (c[name] ? [sumPart(name, tn(key, c[name]))] : []);",
        "part('run', 'mail.sum.run')",
        "part('wait', 'mail.sum.wait')",
        "part('ok', 'mail.sum.done')",
        "part('ingested', 'mail.sum.ingested')",
        "sumPart(name, total === 1 ? t(key) : tn(`${key}.some`, n, { total }))",
        "if (NEEDS_MCR.has(e.state)) {",
        "return { main: [need[0]], more: joined([...need.slice(1),",
    ] {
        assert!(sum.contains(needle), "the status lacks {needle}:\n{sum}");
    }
    let needs = inbox.split("const NEEDS = [").nth(1).and_then(|s| s.split("];").next()).expect("NEEDS");
    let order: Vec<&str> = needs.split('\'').filter(|s| s.starts_with("mail.need.")).collect();
    assert_eq!(order, ["mail.need.failed", "mail.need.approval", "mail.need.check", "mail.need.manual"], "the most urgent is not said first");
    assert!(function_body(&inbox, "sumPart").contains("markNode(name), text)"), "a status part has no mark");
    for rule in [
        ".mail.needs .mail-sum .sum-part { font-weight: 650; color: var(--warn); }",
        ".mail.needs .mail-sum .sum-part.bad { color: var(--bad); }",
        ".mail.needs .mail-sum .sum-part.approval { color: var(--busy); }",
        ".mail.ready .mail-sum .sum-part { font-weight: 600; color: var(--ok); }",
    ] {
        assert!(css.contains(rule), "what needs MCR does not stand out: {rule}");
    }
    let both = format!("{css}\n{}", assets["static/status.css"]);
    for name in ["warn", "bad", "busy", "ok", "text-dim", "text-faint"] {
        assert!(contrast(&css_var(&both, name), "#12141d") >= 4.5, "--{name} is under 4.5:1 on a panel");
    }
    assert!(src("status.js").contains("export function markNode(name)"), "the marks are not the legend's");

    for (key, text) in [
        ("mail.reject.this", "Απόρριψη αυτού του email"),
        ("mail.reject.rule", "Κανόνας για τα επόμενα…"),
        ("mail.rule.link", "κανόνας…"),
        ("action.more", "Περισσότερα"),
        ("mail.archive.button", "Απόρριψη"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
}

/// P19.5b: «Απόρριψη και αγνόηση του {address}» / «…όλου του {domain}» in the row's «⋯». Offered only
/// where the mail offers its rule; the rule first, then the one archive call; a mail not archived takes
/// its rule back at once; «Αναίρεση» brings the mail back first, then the rule (200 / 404 / 409); a
/// refused rule (400) rejects nothing and opens the dialog.
/// Negative controls: the compensation `if (rule) await ruleNotKept(rule);` removed → fails; the rule's
/// undo moved before the mail's → fails.
#[test]
fn a_sender_is_rejected_and_ignored_in_one_click() {
    let assets = all_assets();
    let src = |name: &str| -> String {
        let s = assets.get(&format!("static/{name}")).unwrap_or_else(|| panic!("{name} shipped"));
        s.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let inbox = src("inbox.js");
    let words = desk_dictionary(&assets);

    // The two lines: right after «Απόρριψη αυτού του email», before the separator, only under `ruleOffered`
    // (so `ignoreOffered`), and acting on the row as it is at the click.
    let menu = function_body(&inbox, "rejectMenuItems");
    let this = menu.find("act: 'reject-this'").expect("no «Απόρριψη αυτού του email»");
    let gate = menu.find("if (oneClickRule(e)) {\n    const { address, domain } = senderOf(e);").expect("the two lines are not behind `oneClickRule`");
    // Review round 1: never for a mail with a roster journalist; the one «Χωρίς δημοσιογράφο» test
    // of P19.2 (the badge's and the strip's), not a second one. Such a mail keeps «Απόρριψη αυτού του
    // email» and «Κανόνας για τα επόμενα…» (the dialog with its preview).
    assert!(inbox.contains("const oneClickRule = (e) => ruleOffered(e) && noJournalist(e);"), "a roster journalist's mail gets a rule in one click");
    assert!(function_body(&inbox, "noJournalist").contains("return e.kind !== 'manual' && e.state !== 'failed' && (!e.journalist || e.journalist === 'MCR');"));
    assert!(function_body(&inbox, "whoSub").contains("if (noJournalist(e)) {") && inbox.contains(": e.state === 'empty' && noJournalist(e)"), "the row and the fold ask another question");
    assert_eq!(inbox.matches("e.journalist === 'MCR'").count(), 1, "a second test of «has a journalist»");
    assert!(menu.contains("if (ruleOffered(e)) {\n    items.push('sep', { act: 'reject-rule',"), "a journalist's mail loses the dialog line:\n{menu}");
    let sender = menu.find("act: 'reject-sender'").expect("no «Απόρριψη και αγνόηση του …»");
    let domain = menu.find("act: 'reject-domain'").expect("no «Απόρριψη και αγνόηση όλου του …»");
    let sep = menu.find("'sep'").expect("no separator");
    assert!(this < gate && gate < sender && sender < domain && domain < sep, "the two lines are not between the first line and the separator:\n{menu}");
    assert_eq!(menu.matches("act: 'reject-sender'").count() + menu.matches("act: 'reject-domain'").count(), 2, "{menu}");
    assert!(menu.contains("const both = (x) => rejectable(x) && oneClickRule(x) && senderOf(x).address === address;"), "the line acts on a row that no longer offers it (a journalist found meanwhile):\n{menu}");
    assert!(menu.contains("run: whenStill(id, both, (b, now) => rejectAndIgnore(b, now, false)) }") && menu.contains("run: whenStill(id, both, (b, now) => rejectAndIgnore(b, now, true)) }"), "the address line and the domain line are not the two rules:\n{menu}");
    // (e) A long address: shortened in the middle for the line, the whole of it in `title`; through el().
    assert!(menu.contains("label: t('mail.reject.sender', { address: middle(address) }), title: address,") && menu.contains("label: t('mail.reject.domain', { domain: middle(domain) }), title: `@${domain}`,"), "{menu}");
    let mid = function_body(&inbox, "middle");
    assert!(mid.contains("if (s.length <= max) return s;") && mid.contains("`${s.slice(0, head)}…${s.slice(s.length - (max - 1 - head))}`"), "not shortened in the middle:\n{mid}");
    assert!(src("desk.js").contains("'data-act': `menu-${line.act}`, title: line.title,"), "a menu line has no `title`");
    assert!(assets["static/app.css"].contains(".menu-item { min-height: 36px; white-space: normal; overflow-wrap: anywhere; }"), "a long word breaks the menu's width");

    // The rule first (sender only, no phrase), then the same archive as «Απόρριψη»; (c) the slot off meanwhile.
    let save = function_body(&inbox, "saveSenderRule");
    // Review round 2: the one-click save carries `quick: true` (the server refuses a protected sender, 400
    // E_PROTECTED, which takes the refused path: nothing rejected, its words, the dialog); the dialog's does not.
    // P22.2: a suggested rule may have a phrase of its own; the two menu lines give none.
    assert!(save.starts_with("e, wholeDomain, phrase = null) {") && save.contains("api('/api/mails/ignore-rule', { method: 'POST', body: { key: e.key, whole_domain: wholeDomain, subject_phrase: phrase, quick: true } })"), "{save}");
    assert_eq!(inbox.matches("quick: true").count(), 1, "another call sends `quick`");
    let dialog = function_body(&inbox, "ignoreNext");
    assert!(!dialog.contains("quick") && dialog.contains("api('/api/mails/ignore-rule', { method: 'POST', body: ask(false) })"), "the dialog's save sends `quick`:\n{dialog}");
    assert!(save.contains("who: wholeDomain ? `@${domain}` : address") && save.contains("return { refused: err.status === 400 };"), "{save}");
    // Review round 1: no HTTP answer (api() throws code NETWORK) → "the rule may have been saved"; an
    // HTTP refusal keeps the server's own words.
    assert!(save.contains("toast(err.code === 'NETWORK' ? t('mail.rule.no_answer') : err.message, 'bad');"), "a lost answer is not told:\n{save}");
    assert!(assets["static/app.js"].contains("throw new ApiError('NETWORK',"), "api() no longer tells a lost answer apart");
    let both = function_body(&inbox, "rejectAndIgnore");
    let busy = both.find("if (button.disabled) return;\n  slotBusy(button, true);").expect("a second press sends a second rule");
    let rule = both.find("const saved = await saveSenderRule(e, wholeDomain);").expect("no rule");
    let not_saved = both.find("if (!saved.rule) {\n    slotBusy(button, false);\n    if (saved.refused) await ruleFromRow(button, e);\n    return;\n  }").expect("(d) a refused rule rejects the mail, or opens no dialog");
    let archive_at = both.find("await archiveMail(button, e.key, saved.rule);").expect("not the one archive call");
    assert!(busy < rule && rule < not_saved && not_saved < archive_at, "not the rule first, then the archive:\n{both}");
    assert!(!both.contains("/api/mails/archive"), "a second archive call");

    // (a) A mail not archived takes its rule back at once, before the slot is on again, and says so.
    let archive = function_body(&inbox, "archiveMail");
    assert!(archive.starts_with("button, key, rule = null, advised = false) {"), "{archive}");
    let caught = archive.find("} catch (e) {").unwrap();
    let back = archive[caught..].find("if (rule) await ruleNotKept(rule);").expect("a rule stays for a mail that was not rejected") + caught;
    assert!(back < archive.find("slotBusy(button, false);").unwrap(), "the slot is on again before the rule was taken back:\n{archive}");
    let not_kept = function_body(&inbox, "ruleNotKept");
    assert!(not_kept.contains("const back = await takeBackRule(rule.id);") && not_kept.contains("t('mail.reject.rule_back')") && not_kept.contains("t('mail.reject.rule_stuck', { name: rule.name || rule.who, message: back.message })"), "{not_kept}");
    assert!(archive.contains("if (r?.already) {\n    if (rule) ruleReceipt(rule, answerAt(row));"), "an already archived mail hides the rule just made:\n{archive}");
    let take = function_body(&inbox, "takeBackRule");
    assert!(take.contains("api('/api/mails/ignore-rule/undo', { method: 'POST', body: { id } })") && take.contains("if (e.status === 404) return { gone: true, matched: 0 };") && take.contains("return { gone: false, message: e.message };"), "{take}");

    // (g) The receipt says both, and stays true: the archive's own words, then the rule's.
    assert!(archive.contains("if (rule) text += ` ${t('mail.reject.done_rule', { who: rule.who })}`;"), "{archive}");
    // (b) «Αναίρεση»: the mail first; only when it is back, the rule. A mail still archived keeps its rule and says so.
    let undo_at = archive.find("await unarchiveWhenStopped(key);").unwrap();
    let failed = archive.find("toast(rule ? `${e.message} ${t('mail.reject.rule_kept')}` : e.message, 'bad');").expect("a failed undo does not say the rule stays");
    let rule_back = archive.find("if (rule) await ruleAfterMail(rule);").expect("«Αναίρεση» leaves the rule");
    assert!(undo_at < failed && failed < archive.find("return false;").unwrap() && archive.find("return false;").unwrap() < rule_back, "not the mail first, then the rule:\n{archive}");
    assert!(archive.contains("else if (!rule) toast(t(live.length ? 'mail.archive.undone' : 'mail.unarchive.done'), 'ok');"), "two messages for one undo");
    let after = function_body(&inbox, "ruleAfterMail");
    // Review round 1: a rule not known to be gone (409, no answer, 5xx) is named, said to hold, and the
    // message stays until closed ('bad').
    assert!(after.contains("if (back.gone) toast(ruleGone('mail.reject.undone_rule', back), 'ok');") && after.contains("else toast(`${t('mail.unarchive.done')} ${t('mail.rule.holds', { name: rule.name || rule.who, message: back.message })}`, 'bad');"), "200/404 or a rule that still holds not told:\n{after}");
    assert!(take.contains("if (e.status === 404) return { gone: true, matched: 0 };\n    return { gone: false, message: e.message };"), "only 404 counts as gone:\n{take}");
    assert!(inbox.contains("const ruleGone = (done, back) => [t(done), back.matched ? tn('mail.reject.undone_matched', back.matched) : ''].filter(Boolean).join(' ');"));

    // (f) A rule's own receipt: its «Αναίρεση» takes back only the rule. (The offer of a rule after
    // repeated rejections is the server's since P22.2: `one_rule_is_suggested_at_most`.)
    let receipt = function_body(&inbox, "ruleReceipt");
    assert!(receipt.contains("undoToast(t('mail.rule.saved'), async () => {") && receipt.contains("const back = await takeBackRule(rule.id);") && receipt.contains("return false;") && !receipt.contains("unarchive"), "{receipt}");

    for (key, text) in [
        ("mail.reject.sender", "Απόρριψη και αγνόηση του {address}"),
        ("mail.reject.sender.note", "Και τα επόμενα email από αυτή τη διεύθυνση πηγαίνουν στα «Αγνοημένα»."),
        ("mail.reject.domain", "Απόρριψη και αγνόηση όλου του {domain}"),
        ("mail.reject.domain.note", "Κάθε διεύθυνση που τελειώνει σε @{domain}."),
        ("mail.reject.done_rule", "Και τα επόμενα από {who} θα αγνοούνται."),
        ("mail.reject.undone_rule", "Το email επέστρεψε και ο κανόνας αφαιρέθηκε."),
        ("mail.reject.undone_matched.other", "{n} email που αγνοήθηκαν στο μεταξύ έμειναν στα «Αγνοημένα»."),
        ("mail.rule.saved", "Ο κανόνας αποθηκεύτηκε."),
        ("mail.rule.no_answer", "Δεν ήρθε απάντηση από την υπηρεσία. Ο κανόνας μπορεί να αποθηκεύτηκε: ελέγξτε τα «Αγνοημένα» ή ρωτήστε τον διαχειριστή."),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    for key in ["mail.reject.undone_matched.one", "mail.reject.rule_kept", "mail.reject.rule_back", "mail.reject.rule_stuck", "mail.rule.undone", "mail.rule.holds"] {
        assert!(words.contains_key(key), "text.el.js has no `{key}`");
    }
}

/// P19.7b: the sound, the reminder and the numbers are for today only. `personCount` reads the
/// server's `waiting_today` (an older server: the old sum); the reminder reads `oldest_today_at` from
/// the same answer and fetches no list; the review badge and the «Θέλουν προσοχή» chip show today's
/// number with the older ones muted beside it; the «needs you» chime of a settled mail is today's only.
/// Negative controls: `personCount` back to the old sum → fails; the `today` check dropped from the
/// settled chimes → fails.
#[test]
fn only_todays_videos_ring() {
    let assets = all_assets();
    let src = |name: &str| -> String {
        let s = assets.get(&format!("static/{name}")).unwrap_or_else(|| panic!("{name} shipped"));
        s.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let notify = src("notify.js");
    let words = desk_dictionary(&assets);

    // (b) Today's from the server; an older server's answer (no field) behaves as before, never as "nothing waits".
    let person = function_body(&notify, "personCount");
    let today = person.find("if (typeof q.waiting_today === 'number') return q.waiting_today;").expect("the sound counts every day");
    let fallback = person.find("return (q.review || 0) + (q.manual || 0) + (q.failed || 0);").expect("an older server's answer counts nothing");
    assert!(today < fallback && !person.contains("approval") && !person.contains("waiting_older"), "{person}");
    // (a) The diff compares today's counts, and the first answer after a load is silent.
    let diff = function_body(&notify, "diffStatus");
    assert!(diff.contains("if (!prev || !next) return out;") && diff.contains("out.needsPerson = Math.max(0, personCount(next.queue) - personCount(prev.queue));"), "{diff}");
    let watch = function_body(&notify, "watchStatus");
    assert!(watch.starts_with("data) {\n  const diff = diffStatus(lastStatus, data);\n  lastStatus = data;"), "a reload rings:\n{watch}");
    // The message counts today's; the older ones are a quiet second line, with no sound of their own.
    // P19.12: as news (not an error), with the same quiet second line.
    assert!(watch.contains("const older = olderCount(data.queue);") && watch.contains("toast(text, 'news', { topic: 'review', sub: older > 0 ? t('notify.review.older', { n: older }) : null, action: view(() => onOpenReview()) });"), "{watch}");
    assert_eq!(watch.matches("play('person')").count(), 2, "the older ones ring (one for today's, one for late videos)");
    assert!(notify.contains("const olderCount = (q) => (q && typeof q.waiting_older === 'number' ? q.waiting_older : 0);"));
    let toast = src("toast.js");
    // (P19.12: the second line also comes in the options' `sub`.)
    assert!(toast.contains("export function toast(message, kind = '', sub = null)") && toast.contains("const opts = sub && typeof sub === 'object' ? sub : { sub };") && toast.contains("el('span', { class: 'toast-sub' }, String(opts.sub))"), "no quiet second line");

    // (c) The reminder: today's oldest wait from the status answer; null or unreadable is never due;
    // nothing today resets it; (d) no list fetched any more, and nothing else wanted it.
    let remind = function_body(&notify, "remind");
    assert!(remind.contains("if (personCount(q) === 0) { lastRemind = 0; return; }") && remind.contains("remindDue({ now: Date.now(), oldestAt: oldestTodayAt(q), lastRemind, mins: p.remindMins })"), "{remind}");
    assert!(!notify.contains("view=review") && !notify.contains("oldestWaitAt") && !notify.contains("REMIND_CHECK_MS") && !notify.contains("per_page=100"), "the per-minute review list fetch is still there");
    let oldest = function_body(&notify, "oldestTodayAt");
    assert!(oldest.contains("typeof q.oldest_today_at === 'string' ? Date.parse(q.oldest_today_at) : NaN") && oldest.contains("return Number.isFinite(at) ? at : null;"), "{oldest}");
    assert!(function_body(&notify, "remindDue").contains("if (oldestAt === null || !Number.isFinite(oldestAt)) return false;"), "an unknown time reminds");
    assert!(!notify.contains("today_since"), "the browser decides with its own clock");

    // (g) Settled mail: «videos ready» for all as before; «needs you» only when `today` (absent = today).
    let poll = function_body(&notify, "poll");
    assert!(poll.contains("filter((s) => s.settled && previous.get(s.id) === false && (s.ok || s.today !== false))"), "a mail of an older day rings «needs you»:\n{poll}");
    assert!(function_body(&notify, "announce").contains("play(allOk ? 'delivered' : 'person')"));

    // (e) The review tab: today's number, the older ones muted beside it, in place; an older server: the old sum.
    let mcr = src("mcr.js");
    let counts = function_body(&mcr, "showCounts");
    assert!(counts.contains("const split = typeof counts.review_today === 'number';") && counts.contains("set('review-count', split ? counts.review_today : (counts.review || 0) + (counts.approval || 0));"), "{counts}");
    assert!(counts.contains("showOlder(document.getElementById('review-older'), split ? counts.review_older : 0, 'counts.older.title.videos');"), "{counts}");
    let page = assets.get("mcr.html").unwrap();
    assert!(page.contains("<span id=\"review-count\" class=\"badge warn\" hidden>0</span> <span id=\"review-older\" class=\"tab-older\" hidden></span>"), "no muted part on the review tab");
    let older = function_body(&src("desk.js"), "showOlder").to_string();
    for needle in ["const hide = m <= 0;", "if (node.hidden !== hide) node.hidden = hide;", "t('counts.older', { n: m })", "const title = tn(titleKey, m);", "if (node.textContent !== text) node.textContent = text;"] {
        assert!(older.contains(needle), "showOlder lacks {needle}:\n{older}");
    }
    assert!(!older.contains("el(") && !older.contains("replaceChildren"), "the muted part is rebuilt");
    // (f) The chip: today's number, the older ones muted; it still filters every attention mail.
    let inbox = src("inbox.js");
    let chips = function_body(&inbox, "renderFilters");
    for needle in [
        "const older = key === 'attention' ? el('span', { class: 'tab-older', hidden: true }) : null;",
        "const split = typeof counts.attention_today === 'number';",
        "const today = split ? counts.attention_today : (counts.attention ?? 0);",
        "const before = split ? counts.attention_older || 0 : 0;",
        "showOlder(older, before, 'counts.older.title.mails');",
        "onClick: () => pickFilter(key)",
    ] {
        assert!(chips.contains(needle), "renderFilters lacks {needle}:\n{chips}");
    }
    assert!(inbox.contains("const FILTERS = ['all', 'active', 'attention', ") && function_body(&inbox, "pickFilter").contains("list.filter = key;"), "the chip no longer filters attention mail");

    // (i) The look: 12 px, no pill, the faint grey that reads at 4.5:1 on the page, the chip and its hover; one line.
    let app_css = assets.get("static/app.css").unwrap();
    assert!(app_css.contains(".tab-older { font-size: 12px; font-weight: 600; color: var(--text-faint); line-height: 1; white-space: nowrap; }"), "no muted style");
    let both = format!("{app_css}\n{}", assets.get("static/status.css").unwrap());
    let faint = css_var(&both, "text-faint");
    let page_bg = css_var(&both, "bg");
    // The page is also the tabs' background (a tab, active or not, has none of its own).
    for bg in [page_bg.as_str(), "#0e1220", "#141a2b"] {
        assert!(contrast(&faint, bg) >= 4.5, "the muted part is {:.2}:1 on {bg}", contrast(&faint, bg));
    }
    // Review: the pressed chip is the cyan tint over the chip, where the faint grey is too weak; the
    // dim grey there. The tint is read from app.css and blended here.
    let tint = app_css.split(".fchip[aria-pressed=\"true\"] { background: rgba(").nth(1).and_then(|s| s.split(')').next()).expect("the pressed chip's tint");
    let parts: Vec<f64> = tint.split(',').map(|p| p.trim().parse().unwrap()).collect();
    let chip = [0x0e, 0x12, 0x20];
    let pressed: String = format!(
        "#{}",
        (0..3).map(|i| format!("{:02x}", (f64::from(chip[i]) + parts[3] * (parts[i] - f64::from(chip[i]))).round() as u8)).collect::<String>()
    );
    let colour = if app_css.contains(".fchip[aria-pressed=\"true\"] .tab-older { color: var(--text-dim); }") { css_var(&both, "text-dim") } else { faint.clone() };
    assert!(contrast(&colour, &pressed) >= 4.5, "the muted part is {:.2}:1 on the pressed chip ({pressed})", contrast(&colour, &pressed));

    for (key, text) in [
        ("counts.older", "+{n} παλαιότερα"),
        ("counts.older.title.videos.other", "{n} βίντεο από προηγούμενες ημέρες περιμένουν ακόμη. Δεν χτυπούν."),
        ("counts.older.title.mails.other", "{n} email από προηγούμενες ημέρες περιμένουν ακόμη. Δεν χτυπούν."),
        ("notify.review.older", "+{n} από προηγούμενες ημέρες"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    assert!(words.contains_key("counts.older.title.videos.one") && words.contains_key("counts.older.title.mails.one"));
}

/// P19.6: one video card, one order, one word, on every tab (owner decision 7). The opened mail, the
/// queue, the review tab and the completed table draw a video's actions with desk.js's one builder:
/// the next step (a state outline, never filled cyan), the helpers (quiet, «Άνοιγμα συνδέσμου»), and
/// at the right edge «Ολοκληρώθηκε» and «Περισσότερα ▾», whose lines come in MORE_ORDER with their
/// explanations, «Ακύρωση» / «Αφαίρεση» last after a separator, in red. No action is lost: the gates
/// are those of the buttons before. A card holding an open menu is not rebuilt (a tick would shut it),
/// a card that leaves takes its menu along (no orphan), a line acts on the job as it is at the click.
/// The queue card says «Επείγον» as the late strip does; no card starts with the raw id.
/// Negative controls: a narrowed `remove` gate → fails (no action lost); `menuOpenIn` dropped from
/// syncKeyedList → fails; MORE_ORDER's lines swapped → job_cards_offer_done_and_archive_beside_remove fails.
/// Review round 1: `!isGone(j)` back on completed `redownload` or on review `retry` → fails; the
/// focus put on the first line when it is red → fails.
#[test]
fn a_video_card_reads_the_same_on_every_tab() {
    let assets = all_assets();
    let src = |name: &str| -> String {
        let s = assets.get(&format!("static/{name}")).unwrap_or_else(|| panic!("{name} shipped"));
        s.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let desk = src("desk.js");
    let mcr = src("mcr.js");
    let inbox = src("inbox.js");
    let css = assets.get("static/app.css").expect("app.css shipped");
    let words = desk_dictionary(&assets);

    // The four places use the one builder, each with its tab.
    let more = function_body(&inbox, "moreNode");
    assert!(more.contains("const actions = jobActions(j, {\n    ctx: 'mail',"), "the opened mail draws its own actions:\n{more}");
    for (card, ctx) in [("activeCard", "queue"), ("deliveredCard", "queue"), ("reviewCard", "review"), ("completedRow", "completed")] {
        let body = function_body(&mcr, card);
        assert!(body.contains("jobActions(job, {") && body.contains(&format!("ctx: '{ctx}',")), "{card} draws its own actions:\n{body}");
    }
    assert_eq!(desk.matches("export function jobActions(job, opts) {").count(), 1);

    // One colour logic: no filled cyan and no plain «Αφαίρεση» in any card's action code. The review
    // card's link field keeps its own submit (the owner's exception); nothing after it is filled.
    let builder = function_body(&desk, "jobActions");
    let review = function_body(&mcr, "reviewCard");
    let review_actions = review.split("const fieldFirst = ").nth(1).expect("the review card's actions after its link field");
    for (name, body) in [
        ("jobActions", builder),
        ("moreNode", more),
        ("activeCard", function_body(&mcr, "activeCard")),
        ("deliveredCard", function_body(&mcr, "deliveredCard")),
        ("completedRow", function_body(&mcr, "completedRow")),
        ("reviewCard", review_actions),
    ] {
        assert!(!body.contains("btn-primary"), "{name} has a filled cyan button:\n{body}");
        assert!(!body.contains("btn-danger"), "{name} has a red button on the card:\n{body}");
        assert!(!body.contains("t('action.remove')") && !body.contains("t('action.cancel')"), "{name} draws «Αφαίρεση» / «Ακύρωση» outside the menu");
    }
    assert!(!mcr.contains("t('action.remove')") && !inbox.contains("t('action.remove')"), "a list draws «Αφαίρεση» of its own");
    assert_eq!(desk.matches("t('action.remove')").count(), 1, "«Αφαίρεση» is drawn in more than the menu's line");
    assert!(desk.contains("  remove: (j) => [t('action.remove'), t(isLive(j) ? 'card.note.remove_live' : 'card.note.remove')],") && desk.contains("const DANGER = ['cancel', 'remove'];"), "«Αφαίρεση» is not a red menu line");
    assert!(builder.contains("lines.push({ act, label, note, danger, run: (b) => perform(act, b, RUN[act]) });"), "the menu's lines do not say which are red");
    let open = function_body(&desk, "openMenu");
    assert!(open.contains("if (line.danger) item.classList.add('danger');"), "a red line is drawn plain:\n{open}");
    // The next step is an outline in the card's state colour.
    for (next, cls) in [("cut", "'btn btn-state warn'"), ("retry", "'btn btn-state warn'"), ("finish", "'btn btn-state warn'"), ("ingest", "'btn btn-state'")] {
        assert!(builder.contains(&format!("if (next === '{next}') first = button('{next}', {cls},")), "the next step {next} is not a state outline:\n{builder}");
    }
    assert!(css.contains(".btn.btn-state.warn { color: var(--warn); border-color: var(--warn); }") && css.contains(".btn.btn-quiet { background: none; border-color: transparent; }"), "no amber outline or quiet button");

    // One word to open the link; the helpers are quiet.
    assert_eq!(words["action.open_link"], "Άνοιγμα συνδέσμου");
    assert!(builder.contains("class: 'btn btn-quiet', href, target: '_blank', rel: 'noopener noreferrer', title: shownUrl(job.url), 'data-act': 'open-link',") && builder.contains("}, icon('external-link'), t('action.open_link')));"), "the open-link helper is not the one word, quiet");
    for (name, body) in [("moreNode", more), ("completedRow", function_body(&mcr, "completedRow")), ("reviewCard", review)] {
        assert!(!body.contains("t('mail.open')") && !body.contains("t('action.open_link')"), "{name} opens the link with words of its own");
    }

    // (a) No action lost: per tab, exactly the predicate that gives what that tab's buttons offered
    // at HEAD 60526b3 (inbox.js moreNode; mcr.js activeCard, deliveredCard, reviewCard, the completed
    // rows), plus the brief's additions for a video that is not removed. Review: whatever removed_at
    // (the hidden ones shown); completed and queue: «Νέα λήψη…» on an archived delivered row too;
    // the mail rail: a removed video has «Επαναφορά» and its link only.
    let expected: [(&str, [&str; 4]); 15] = [
        ("retry", ["(j) => working(j) && RETRYABLE.includes(j.status)", "never", "(j) => RETRYABLE.includes(j.status)", "never"]),
        ("finish", ["(j) => canFinish(j) && j.status !== 'AWAITING_APPROVAL'", "(j) => canFinish(j)", "always", "never"]),
        ("ingest", ["(j) => !isGone(j) && canIngest(j)", "(j) => !isGone(j) && canIngest(j)", "never", "(j) => !isGone(j) && canIngest(j)"]),
        (
            "other-link",
            [
                "(j, o) => !!o.otherLink && working(j) && (isPhoto(j) || j.status === 'REQUIRES_REVIEW' || j.status === 'FAILED')",
                "never",
                "(j, o) => !!o.otherLink && j.status !== 'MANUAL_DOWNLOAD'",
                "never",
            ],
        ),
        ("rename", ["(j, o) => !!o.rename && working(j) && canRename(j)", "(j, o) => !!o.rename && canRename(j)", "(j, o) => !!o.rename && canRename(j)", "never"]),
        ("redownload", ["(j) => !isGone(j) && isDelivered(j)", "(j) => isDelivered(j)", "never", "(j) => isDelivered(j)"]),
        ("undo-done", ["(j) => !isGone(j) && !!j.done_at", "never", "never", "never"]),
        ("undo-ingest", ["(j) => !isGone(j) && !!j.ingested_at", "never", "never", "never"]),
        ("history", ["never", "never", "(j, o) => !!o.history", "never"]),
        ("archive", ["(j) => canArchive(j)", "(j) => canArchive(j)", "(j) => canArchive(j)", "(j) => canArchive(j)"]),
        ("cancel", ["(j) => working(j) && isLive(j)", "(j) => isLive(j)", "never", "never"]),
        ("remove", ["(j) => !isGone(j) && !isDelivered(j) && j.status !== 'AWAITING_APPROVAL'", "(j) => isLive(j)", "(j) => !isGone(j)", "never"]),
        ("restore", ["(j) => isGone(j)", "never", "(j) => isGone(j)", "never"]),
        // P23.4: the server decides both; the page only never offers to watch what has its own way to it.
        ("cut", ["(j) => choosable(j)", "(j) => choosable(j)", "(j) => choosable(j)", "never"]),
        ("preview", ["(j) => watchable(j)", "(j) => watchable(j)", "(j) => watchable(j)", "(j) => watchable(j)"]),
    ];
    for (act, by_tab) in expected {
        for (ctx, want) in ["mail", "queue", "review", "completed"].into_iter().zip(by_tab) {
            assert_eq!(gate(&desk, act, ctx), want, "«{act}» on the {ctx} tab is offered for other states than before P19.6");
        }
    }
    assert!(desk.contains("const working = (j) => !isGone(j) && !j.done_at;") && desk.contains("const never = () => false;") && desk.contains("const always = () => true;"));
    assert!(function_body(&desk, "offers").contains("const gate = GATES[act] && GATES[act][opts.ctx];\n  return !!gate && gate(job, opts);"), "a gate is read without its tab");
    // Only a held video has no actions in the mail (its approval card has them).
    assert!(builder.starts_with("job, opts) {\n  if (job.status === 'AWAITING_APPROVAL' && !isGone(job)) return null;"), "a card loses its actions:\n{builder}");
    // The next step: the review card's primary whatever removed_at; elsewhere by state.
    let next = function_body(&desk, "nextStep");
    for line in [
        "if (opts.ctx === 'review') {\n    if (job.status === 'MANUAL_DOWNLOAD' || opts.primary === 'markdone') return offers('finish', job, opts) ? 'finish' : null;\n    if (opts.primary === 'override') return null;\n    return offers('retry', job, opts) ? 'retry' : null;\n  }",
        "if (job.status === 'MANUAL_DOWNLOAD') return offers('finish', job, opts) ? 'finish' : null;",
    ] {
        assert!(next.contains(line), "the next step lost: {line}\n{next}");
    }
    // What is not the next step is still on the card or in the menu: «Δοκιμή ξανά» in the menu when it
    // is not the next step, «Ολοκληρώθηκε» at the right edge when it is not, beside «Επαναφορά».
    assert!(function_body(&desk, "moreActs").contains("&& act !== next);"), "«Δοκιμή ξανά» is lost when it is not the next step");
    assert!(builder.contains("if (next !== 'finish' && offers('finish', job, opts)) end.push(button('finish', 'btn', t('action.done'), finishTitle(job)));\n  if (offers('restore', job, opts))"), "«Ολοκληρώθηκε» is lost when it is not the next step, or beside «Επαναφορά»");
    // Each tab passes the hooks its gates need: the mail its rename and link field; the queue its
    // rename; the review card its rename, link field and history.
    assert!(more.contains("rename: (now) => toggleRename(now.id),") && more.contains("ctx: 'mail',"), "the opened mail lost «Μετονομασία…»");
    assert!(function_body(&mcr, "activeCard").contains("rename: renameJob })"), "the queue card lost «Μετονομασία…»");
    assert!(review.contains("otherLink: fieldFirst ? null : { open: overrideShown.has(job.id), toggle: () => toggleOverride(job) },"), "the review card lost «Άλλος σύνδεσμος…»");
    assert!(review.contains("!fieldFirst && !locker && overrideShown.has(job.id) ? overrideForm() : null,") && review.contains("fieldFirst ? overrideForm() : null,"), "the review card's link field is lost");

    // (b) Cards rebuilt by a refresh or an event: never under an open menu; a card that leaves takes
    // its menu along; a redraw that must happen shuts the menu first, focus back to its button.
    let sync = function_body(&mcr, "syncKeyedList");
    assert!(sync.contains("((prev.sig === s || underPress(prev.node)) || menuOpenIn(prev.node))"), "a card is rebuilt under its open menu:\n{sync}");
    assert!(sync.contains("restoreFocus(host, focused);\n  reapMenu();"), "a card that left the list leaves its menu behind:\n{sync}");
    assert!(function_body(&mcr, "onLiveMessage").contains("if (menuOpenIn(entry.node)) return;"), "a progress event shuts an open menu");
    let paint = function_body(&inbox, "paintJob");
    assert!(paint.contains("if (!force && menuOpenIn(card)) return;\n  closeMenuIn(card);"), "the opened mail rebuilds a card under its menu:\n{paint}");
    assert!(function_body(&inbox, "paintRail").contains("closeMenuIn(rail);\n  keepFocus(rail, () => reconcile(rail, withReceipts(nodes)));\n  reapMenu();"), "the rail leaves a card's menu behind");
    // (c) A line or button acts on the job as it is at the click; the gate is checked again there.
    assert!(builder.contains("const now = current();\n    if (!now || !offers(act, now, opts)) {\n      after();\n      return;\n    }"), "a stale card acts:\n{builder}");
    assert!(builder.contains("() => moreItems(current() || job),"), "the menu is made from the job the card was drawn with");
    assert!(more.contains("live: () => (index && index.jobById.get(j.id)) || null,"), "the opened mail's card reads no newer job");
    assert!(mcr.contains("const liveJob = (view, id) => () => jobsNow[view].get(id) || null;"));
    for (view, at) in [("live", "loadQueue"), ("review", "loadReview"), ("completed", "loadCompleted")] {
        assert!(function_body(&mcr, at).contains(&format!("jobsNow.{view} = new Map(jobs.map((j) => [j.id, j]));")), "{at} does not keep its jobs for the click");
    }
    // One request per press: while an action runs, the others do nothing and the menu does not open.
    assert!(builder.contains("if (box.getAttribute('aria-busy') === 'true') return;") && builder.contains("busy(true);\n    try {\n      await fn(now, anchor);\n    } finally {\n      busy(false);\n    }"), "a card sends two requests:\n{builder}");
    // (d) Nothing destructive one key away: separator and last; opening (a click, Enter, ↓ or ↑)
    // never puts the focus on a red line: when the first line is red the focus stays on the button
    // (the menu open), and ↓ there goes into the menu, Escape shuts it.
    assert!(
        open.contains("const safe = safeLines(all);\n  const first = last ? safe[safe.length - 1] : (all[0] && safe[0] === all[0] ? all[0] : null);\n  if (first) first.focus({ preventScroll: true });\n  else button.focus({ preventScroll: true });"),
        "a menu opens with the focus on a red line:\n{open}"
    );
    assert!(desk.contains("const safeLines = (all) => all.filter((n) => !n.classList.contains('danger'));"));
    let mbutton = function_body(&desk, "menuButton");
    assert!(
        mbutton.contains("const mine = !!shownMenu && shownMenu.button === button;")
            && mbutton.contains("if (mine && ev.key === 'Escape') {\n      ev.preventDefault();\n      ev.stopPropagation();\n      closeMenu(true);")
            && mbutton.contains("const to = ev.key === 'ArrowDown' ? all[0] : safeLines(all).pop() || all[all.length - 1];"),
        "the focus on the button of an open menu cannot go in or shut it:\n{mbutton}"
    );
    // (b') A menu left open does not hold its card for ever: 30 s without a pointer or a key in it, or
    // the window losing the focus, shut it (its card is drawn at the next refresh).
    assert!(desk.contains("export const MENU_IDLE_MS = 30000;") && desk.contains("const MENU_ACTIVITY = ['pointermove', 'pointerdown', 'keydown'];"));
    assert!(function_body(&desk, "menuActive").contains("clearTimeout(menuIdle);\n  menuIdle = setTimeout(() => {\n    if (shownMenu) closeMenu(shownMenu.menu.contains(document.activeElement));\n  }, MENU_IDLE_MS);"));
    assert!(open.contains("for (const type of MENU_ACTIVITY) wrap.addEventListener(type, menuActive);\n  menuActive();"), "an open menu has no idle limit:\n{open}");
    let close = function_body(&desk, "closeMenu");
    assert!(close.contains("clearTimeout(menuIdle);\n  for (const type of MENU_ACTIVITY) wrap.removeEventListener(type, menuActive);"), "a shut menu keeps its timer:\n{close}");
    assert!(desk.contains("window.addEventListener('blur', () => closeMenu(false));"), "a window switch leaves the menu open");
    let order = desk.split("export const MORE_ORDER = [").nth(1).and_then(|s| s.split("];").next()).unwrap();
    assert!(order.ends_with("'cancel', 'remove'"), "«Ακύρωση» / «Αφαίρεση» are not last: {order}");

    // (e) R and Enter on a review card: retry, and its «Περισσότερα ▾».
    assert!(review.contains("retry: locker || job.clip_state === 'wait' ? null : () => retryJob(job),") && review.contains("open: () => card.querySelector('[data-act=\"more\"]')?.click(),"));
    // (f) The completed table, the opened mail and a queue card do not clip or cover an open menu.
    for rule in [
        ".card.flush:has(tr.menu-open) { overflow: visible; }",
        ".mail.menu-open .mail-x-inner { overflow: visible; }",
        ".card.menu-open { position: relative; z-index: 30; }",
        ".jcard.menu-open { z-index: 30; }",
        ".jcard.compact .jc-more { flex: 0 1 auto; margin-left: auto; }",
    ] {
        assert!(css.contains(rule), "app.css lacks {rule}");
    }
    // (h) «Επείγον» only for an urgent job, as the late strip; (j) no raw id first: a muted #N at the end.
    assert!(function_body(&mcr, "urgentBadge").contains("return Number(job.priority) >= URGENT_PRIORITY ? el('span', { class: 'badge warn' }, t('mail.urgent')) : null;"));
    assert!(function_body(&mcr, "activeCard").contains("urgentBadge(job),"), "the queue card has no «Επείγον»");
    assert!(function_body(&mcr, "lateRow").contains("Number(job.priority) >= URGENT_PRIORITY"), "the late strip and the card read urgency differently");
    assert!(function_body(&mcr, "jobNumber").contains("el('span', { class: 'job-num', title: t('card.id.title') }, `#${job.id}`)"));
    for (card, name) in [("activeCard", "fileName(job)"), ("deliveredCard", "deliveredName(job)"), ("reviewCard", "fileName(job)")] {
        let body = function_body(&mcr, card);
        assert!(!body.contains("class: 'job-id'") && body.contains(&format!("el('h3', {{ class: 'job-name' }}, {name}, jobNumber(job))")), "{card} starts with the raw id:\n{body}");
    }
    // (i) The held video's card (approval.js) keeps «Ιστορικό» as its button.
    assert!(function_body(&mcr, "historyPanel").contains("return [button, box];") && !src("approval.js").contains("jobActions"));
}

/// P19.9: the small things that make the desk readable. Greyed rows keep their text colours (no
/// transparency); fields, waiting segments and dashed cards have a 3:1 edge (`--field-border`);
/// the browser draws its parts dark; one focus ring; nothing focused hides under the header;
/// 24-28 px targets; the opened mail starts with its whole subject; the colour key behind
/// «Υπόμνημα»; one form per number in the words; a compact row's own narrow layout; the shimmer
/// only on screen; filled cyan only for «+ Προσθήκη συνδέσμου».
/// Negative control: `.mail.ignored, .mail.archived { opacity: 0.6; }` put back → fails.
#[test]
fn the_desk_is_readable() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let code = |name: &str| -> String {
        let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    // CSS without its `/* … */` comments (is_comment would also drop the `--name:` lines).
    let sheet = |name: &str| -> String {
        let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped")).replace("\r\n", "\n");
        let mut out = String::new();
        let mut rest = src.as_str();
        while let Some(at) = rest.find("/*") {
            out.push_str(&rest[..at]);
            rest = rest[at..].split_once("*/").map_or("", |(_, after)| after);
        }
        out.push_str(rest);
        out
    };
    let app = sheet("static/app.css");
    let status = sheet("static/status.css");
    let css = format!("{app}\n{status}");
    // The declarations of every rule (also inside @media / @container) one of whose selectors is `sel`.
    let rules = |sel: &str| -> Vec<String> {
        css.split('}')
            .filter_map(|block| block.rsplit_once('{'))
            .filter(|(head, _)| {
                let head = head.rsplit_once('{').map_or(*head, |(_, h)| h);
                head.split(',').any(|s| s.trim() == sel)
            })
            .map(|(_, body)| body.to_string())
            .collect()
    };
    // Every rule naming a selector that starts with `sel` (`.mail.archived`, `.mail.archived .mail-subject`, …).
    let rules_from = |sel: &str| -> Vec<String> {
        css.split('}')
            .filter_map(|block| block.rsplit_once('{'))
            .filter(|(head, _)| {
                let head = head.rsplit_once('{').map_or(*head, |(_, h)| h);
                head.split(',').any(|s| s.trim().starts_with(sel))
            })
            .map(|(_, body)| body.to_string())
            .collect()
    };
    let has = |sel: &str, decl: &str| rules(sel).iter().any(|b| b.contains(decl));

    // 3. Greyed rows: never transparent; quieter by a lighter, dimmer subject and no stripe. (P22.2: a
    // mail's row has no tint of its own in any state; a removed video's card keeps its grey.)
    for sel in [".mail.ignored", ".mail.archived", ".jcard.off"] {
        for body in rules_from(sel) {
            assert!(!body.contains("opacity"), "{sel} is drawn see-through, its words under 4.5:1: {{{body}}}");
        }
    }
    assert!(has(".mail.archived .mail-subject", "font-weight: 500; color: var(--text-dim);") && has(".mail.ignored .mail-subject", "font-weight: 500; color: var(--text-dim);"), "a greyed row's subject is as loud as a live one's");
    assert!(has(".jcard.off", "background: rgba(147, 160, 181, 0.05)"), "a removed video looks like a live one");
    // Their faint and dim words at 4.5:1 at least, computed (WCAG 2.x) with the values in effect on
    // /mcr, where these rows are drawn: --text-faint as status.css sets it (it overrides app.css),
    // --text-dim and --bg from app.css; the grey tint over the page (a mail row), and over the rail,
    // the mail's panel and the page (a removed video).
    let var = |sheet: &str, name: &str| -> [f64; 3] {
        let at = sheet.find(&format!("{name}: #")).unwrap_or_else(|| panic!("{name} is not a colour here"));
        let hex = &sheet[at + name.len() + 3..at + name.len() + 9];
        let c = |i: usize| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap());
        [c(0), c(2), c(4)]
    };
    let over = |top: [f64; 3], alpha: f64, under: [f64; 3]| -> [f64; 3] {
        [0, 1, 2].map(|i| top[i] * alpha + under[i] * (1.0 - alpha))
    };
    let lum = |c: [f64; 3]| -> f64 {
        let lin = |v: f64| { let v = v / 255.0; if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) } };
        0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
    };
    let ratio = |a: [f64; 3], b: [f64; 3]| -> f64 {
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    };
    let faint = var(&status, "--text-faint");
    let dim = var(&app, "--text-dim");
    let page = var(&app, "--bg");
    let tint = [147.0, 160.0, 181.0];
    let mail_row = over([18.0, 20.0, 29.0], 0.78, page);
    let rail = over(tint, 0.05, over([6.0, 8.0, 14.0], 0.45, over([18.0, 20.0, 29.0], 0.78, page)));
    for (what, fg, bg) in [("faint on a greyed mail", faint, mail_row), ("dim on a greyed mail", dim, mail_row), ("faint on a removed video", faint, rail), ("dim on a removed video", dim, rail)] {
        let r = ratio(fg, bg);
        assert!(r >= 4.5, "{what} reads at {r:.2}:1 on /mcr");
    }
    assert!(app.contains(".jcard.off { background: rgba(147, 160, 181, 0.05);") && app.contains(".rail { border-left: 1px solid var(--line); background: rgba(6, 8, 14, 0.45);") && app.contains("--panel: rgba(18, 20, 29, 0.78);"), "the colours the ratios assume changed");

    // 4. A 3:1 edge: fields, the search fields, waiting / running / cancelled segments, dashed cards.
    assert!(has(":root", "--field-border: #5b6780;"), "no --field-border");
    for sel in ["textarea", "input[type=\"search\"]", ".skipcard", ".btn.btn-advised", ".legend i.skip"] {
        assert!(rules(sel).iter().any(|b| b.contains("var(--field-border)")), "{sel} has no 3:1 edge");
    }
    assert!(has(".seg", "background: var(--field-border);") && has(".seg.run", "box-shadow: inset 0 0 0 1px var(--field-border);"), "a waiting or running segment has no 3:1 edge");
    assert!(has(".seg.off", "repeating-linear-gradient(135deg, var(--field-border) 0 2px"), "a cancelled segment has no 3:1 edge");
    for old in ["#222a3b", "#2f3a52", "border: 1px dashed #2a3346"] {
        assert!(!css.contains(old), "a 1.3-1.7:1 edge is back: {old}");
    }

    // 5. The browser's own parts (scrollbars, a select's list, checkboxes) dark: every page is dark.
    assert!(has(":root", "color-scheme: dark;"), "no color-scheme: dark");

    // 6. One focus ring: status.css's 3 px; no weaker ring of a part's own; a field adds a 2 px one.
    assert!(has(":focus-visible", "outline: 3px solid var(--accent); outline-offset: 2px;"), "the desk's one ring is gone");
    for sel in [".fchip:focus-visible", ".fold:focus-visible", ".mail-head:focus-visible", ".jcard:focus-visible", ".mail-link:focus-visible", ".new-bar:focus-visible", ".day-bar:focus-visible"] {
        for body in rules(sel) {
            assert!(!body.contains("outline: "), "{sel} draws a ring of its own: {{{body}}}");
        }
    }
    // Inset, and more specific than status.css's later `[data-nav]:focus-visible` (offset 2px), or the
    // row's `overflow: hidden` cuts the ring.
    assert!(has(".mail-head[data-nav]:focus-visible", "outline-offset: -3px;"), "the row clips the mail head's ring");
    assert!(has("[data-nav]:focus-visible", "outline-offset: 2px;") && rules(".mail-head:focus-visible").is_empty(), "the mail head's inset offset loses to [data-nav]");
    assert!(has("input:focus", "outline: 2px solid var(--accent);") && has("input:focus", "box-shadow: 0 0 0 3px rgba(34, 211, 238, 0.12);"), "a focused field has no 3:1 ring");
    assert!(!css.contains("outline: none"), "a part takes the focus ring away");
    assert!(has(".ap-card:focus", "outline: 3px solid var(--accent);"), "an approval card reached by a click has no ring");

    // 7. Under the sticky header: one variable, the page's scroll padding; no card counts it twice.
    assert!(has(":root", "--sticky-top: 61px;") && has("html", "scroll-padding-top: calc(var(--sticky-top) + 12px);"), "a focused card hides under the header");
    // Only what is in the bars themselves takes it back: the focus on it must not move the page (P27.2).
    assert_eq!(css.matches("scroll-margin-top").count(), 1, "a card adds the header's height a second time");
    assert!(css.contains(".topbar :is(a, button, input), .desk-page .tabs :is(a, button, input) { scroll-margin-top: calc(-1 * var(--sticky-top) - 12px); }"), "the focus on a button of the header moves the page");
    assert!(has(".rail-sticky", "top: calc(var(--sticky-top) + 12px);"), "the rail sticks under the header by a number of its own");

    // 8. Targets: «Τεχνικές λεπτομέρειες» and the other folds 28 px buttons; the rest at least 24 px.
    for decl in ["min-height: 28px;", "list-style: none;", "border: 1px solid var(--line);"] {
        assert!(has(".tech > summary", decl) && has(".wl-more > summary", decl), "a fold's summary is bare text: {decl}");
    }
    assert!(has(".fold", "min-height: 24px;"), "«Εμφάνιση: …» is under 24 px");
    assert!(has(".toast-close", "min-width: 24px; min-height: 24px;"), "a message's ✕ is under 24 px");
    assert!(has("button.jc-name", "padding: 3px 0; margin: -3px 0;"), "a video's name is under 24 px, or its line moves");
    assert!(has(".mail-link", "padding: 3px 0;") && has(".mail-link", "margin: 1px 0 -3px;"), "«→ email» is under 24 px, or its line moves");

    // A tone's mark has its own gap after it, everywhere («! 1 θέλει έλεγχο»), from one rule.
    assert!(has(".mark", "display: inline-block; min-width: 1em; margin-right: 4px; text-align: center;"), "a mark touches its number");
    for each in [".badge .mark", ".tag .mark", ".mail-sum .mark"] {
        assert!(rules(each).is_empty(), "{each} sets its own gap");
    }
    // The reject menu fits an ordinary address on one line: up to 420 px, never wider than the window.
    assert!(has(".menu.menu-notes", "width: max-content; min-width: min(340px, calc(100vw - 32px)); max-width: min(420px, calc(100vw - 32px));") && has(".menu-item .mi-note", "width: 0; min-width: 100%;"), "the menu does not grow for its words");
    // On a pointed line's tint the faint note is 4.3:1: the dim one there.
    assert!(has(".menu-item:hover .mi-note", "color: var(--text-dim);"), "a pointed line's note is under 4.5:1");

    // 1. The opened mail starts with its whole subject; the row's cut one has it on pointing.
    let inbox = code("static/inbox.js");
    assert!(function_body(&inbox, "detailNode").contains("root.append(titleNode(d), metaNode(d));"), "the opened mail has no subject heading");
    let title = function_body(&inbox, "titleNode");
    assert!(
        title.contains("? el('h3', { class: 'mail-title', hidden: true }, subject)") && title.contains(": el('h3', { class: 'mail-title none', hidden: true }, t('mail.no_subject'));"),
        "the subject heading is not the whole subject, or a mail with none says nothing:\n{title}"
    );
    // Shown only while the row's own line cuts the subject: a subject the row shows whole is not
    // said twice. Checked when the mail opens, when its row is
    // redrawn, and when the line's width changes; the watch ends with the mail.
    let sync = function_body(&inbox, "syncTitle");
    assert!(
        sync.contains("const cut = line.scrollWidth > line.clientWidth;")
            && sync.contains("if (heading.hidden === cut) heading.hidden = !cut;"),
        "the heading shows whether or not the row cuts the subject:\n{sync}"
    );
    assert!(inbox.contains("const subjectWatch = typeof ResizeObserver === 'function' ? new ResizeObserver(() => syncTitle()) : null;"), "a resized window does not check the heading again");
    assert!(function_body(&inbox, "watchTitle").contains("if (subjectWatch && line) subjectWatch.observe(line);"), "the row's line is not watched");
    assert!(function_body(&inbox, "loadDetail").contains("render(c.inner, detailNode(d));\n    watchTitle();"), "the heading is not checked when the mail opens");
    assert!(function_body(&inbox, "paintHead").contains("if (isOpen) watchTitle();"), "a redrawn row does not check the heading again");
    assert!(function_body(&inbox, "close").contains("if (subjectWatch) subjectWatch.disconnect();"), "a closed mail's row stays watched");
    assert!(has(".mail-title", "font-size: 16px; font-weight: 600;") && has(".mail-title", "overflow-wrap: anywhere;"), "the heading is cut or not a heading");
    // P22.2: a mail with no subject shows how its text starts, and says so in its title.
    let subject = function_body(&inbox, "subjectLine");
    assert!(
        subject.contains("? el('span', { class: 'mail-subject', title: subject }, subject || t('mail.no_subject'))")
            && subject.contains(": el('span', { class: 'mail-subject none', title: t('mail.no_subject.title') }, preview);"),
        "the row's cut subject has no title:\n{subject}"
    );

    // 2. The colour key once, behind «Υπόμνημα»: shut, aria-expanded, Escape shuts it (not the mail).
    assert_eq!(inbox.matches("legendNode()").count(), 1, "the colour key is drawn more than once");
    let legend = function_body(&inbox, "legend");
    for needle in [
        "el('div', { class: 'legend-pop', id: `legend-${++legendSeq}`, hidden: true }, legendNode())",
        "'aria-expanded': 'false', 'aria-controls': box.id",
        "t('mail.legend.button')",
        "if (ev.key !== 'Escape' || box.hidden) return;",
        "ev.stopPropagation();",
        "button.addEventListener('keydown', escape);",
        "box.addEventListener('keydown', escape);",
        "return [button, box];",
    ] {
        assert!(legend.contains(needle), "«Υπόμνημα» lacks {needle}:\n{legend}");
    }
    // It opens in the flow, a line of its own under the title: the opened mail clips what floats.
    let pop = rules(".legend-pop").join(" ");
    assert!(pop.contains("flex: 1 0 100%;") && !pop.contains("position: absolute"), "the key floats and a short mail cuts it: {{{pop}}}");
    assert!(inbox.contains("el('div', { class: 'pane-title' }, el('span', {}, t(d.kind === 'manual' ? 'mail.pane.link' : 'mail.pane.text')), legend()),"), "«Υπόμνημα» is not beside the text's title");
    assert!(code("static/status.js").contains("return el('span', { class: 'legend' },"), "the asked-for key is hidden from a screen reader");
    assert_eq!(words.get("mail.legend.button").map(String::as_str), Some("Υπόμνημα"));

    // 9. One form per number, and the slips.
    assert!(code("static/approval.js").contains("tn('approval.expires_mins', Math.max(mins, 1), { at })"), "«Λήγει σε 1 λεπτά»");
    assert!(code("static/notify.js").contains("tn(s.ok ? 'notify.mail.all' : 'notify.mail.some', s.delivered, {"), "«1/1 βίντεο παραδόθηκαν»");
    assert!(code("static/board.js").contains("tn('late.more', total - RUNNING_SHOWN)"), "the board says «και άλλα 1»");
    for (key, text) in [
        ("approval.expires_mins.one", "Λήγει σε 1 λεπτό ({at})"),
        ("approval.expires_mins.other", "Λήγει σε {n} λεπτά ({at})"),
        ("notify.mail.all.one", "{delivered}/{total} βίντεο παραδόθηκε"),
        ("notify.mail.all.other", "{delivered}/{total} βίντεο παραδόθηκαν"),
        ("notify.mail.some.one", "{delivered}/{total} παραδόθηκε · τα υπόλοιπα θέλουν έλεγχο"),
        ("notify.mail.some.other", "{delivered}/{total} παραδόθηκαν · τα υπόλοιπα θέλουν έλεγχο"),
        ("late.more.one", "και άλλο 1"),
        ("user.page.notify", "Ειδοποιήστε με όταν ολοκληρωθεί ένα βίντεό μου"),
        ("approval.reject.note", "Σημείωση (προαιρετική)"),
        ("user.page.notes", "Σημείωση για το MCR (προαιρετική)"),
        ("mail.ignore.subject", "Το θέμα περιέχει (προαιρετικό)"),
        ("mail.ignore.body", "Το κείμενο περιέχει (προαιρετικό)"),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    for old in ["approval.expires_mins", "notify.mail.all", "notify.mail.some", "late.more"] {
        assert!(!words.contains_key(old), "`{old}` keeps one form for every number");
    }
    assert!(words["mail.text_gone"].ends_with("Τα βίντεό του είναι δεξιά."), "«Τα βίντεο του»");
    assert!(!words.values().any(|w| w.contains("(προαιρετικά)")), "«(προαιρετικά)» beside a singular noun");

    // 11. A row, narrow (P22.2): the preview goes first, the status and the action stay; under 760 px
    // (a 1366 px screen at 200 %) the parts stand under each other, the action below them.
    let block = |width: &str| -> String {
        app.split(&format!("@media (max-width: {width}) {{")).skip(1).filter_map(|s| s.split("\n}").next()).collect::<Vec<_>>().join("\n")
    };
    let narrow = block("1120px");
    assert!(narrow.contains(".mail-preview { display: none; }") && !narrow.contains(".mail-status") && !narrow.contains(".mail-quick"), "a narrow row loses its status or its action:\n{narrow}");
    let small = block("760px");
    for decl in [".mail-top { flex-wrap: wrap; }", ".mail-top > .mail-head { flex: 1 1 100%; }", ".mail-head > :not(.mail-time) { grid-column: 2; }"] {
        assert!(small.contains(decl), "the row does not stack at 200 %: {decl}");
    }

    // 10. The shimmer runs only while its row is on screen; less motion stops it.
    assert!(has(".seg.run::after", "animation-play-state: paused;") && has(".mail.in-view .seg.run::after", "animation-play-state: running;"), "the shimmer runs off screen");
    assert!(inbox.contains("new IntersectionObserver((seen) => { for (const x of seen) x.target.classList.toggle('in-view', x.isIntersecting); })"), "no row knows it is on screen");
    assert!(function_body(&inbox, "createCard").contains("if (inView) inView.observe(card);") && function_body(&inbox, "forgetCard").contains("inView.unobserve(c.card)"), "a row is not watched, or kept alive by the watcher");
    assert!(app.contains(".seg.run::after, .mail.arrived, .lnk.pulse, .jcard.pulse, .skipcard.pulse { animation: none; }"), "less motion does not stop the shimmer");

    // Filled cyan only for «+ Προσθήκη συνδέσμου»: the review card's link, a mail's «Να διαβαστεί
    // ξανά» / «Επεξεργασία κανονικά» and the rename field's «Αποθήκευση» are the amber outline.
    let mcr = code("static/mcr.js");
    // The same act, the same look on both tabs: the review card's and the opened mail's «Χρήση».
    assert!(function_body(&mcr, "reviewCard").contains("class: 'btn btn-state warn',\n          type: 'button',\n          onClick: () => overrideJob(job, input.value),"), "the review card's «Χρήση αυτού του συνδέσμου» is filled");
    assert!(inbox.contains("el('button', { class: 'btn btn-state warn', type: 'button', onClick: submit }, t('mail.other_link.use'))"), "the opened mail's «Χρήση» looks other than the review card's");
    for (module, name) in [("static/inbox.js", "failedNode"), ("static/inbox.js", "ignoredNode"), ("static/desk.js", "renameForm"), ("static/mcr.js", "reviewCard")] {
        let body = function_body(&code(module), name).to_string();
        assert!(!body.contains("btn-primary") && body.contains("btn btn-state warn"), "{name} has a filled cyan button:\n{body}");
    }
    assert!(assets["mcr.html"].contains("<button class=\"btn btn-primary\" type=\"button\" id=\"add-btn\""), "«+ Προσθήκη συνδέσμου» is no longer the one filled button");

    // In the 410 px rail a video card's helpers go to the top of its menu: two lines at most.
    assert!(has(".rail", "container: rail / inline-size;") && app.contains("@container rail (max-width: 459px) {"), "the rail does not know it is narrow");
    assert!(app.contains(".jc-actions .act-help { display: none; }") && app.contains(".menu .menu-item.narrow-only, .menu .menu-sep.narrow-only { display: block; }"), "a narrow rail keeps the helpers on the card");
    let desk = code("static/desk.js");
    let builder = function_body(&desk, "jobActions");
    assert!(
        builder.contains("if (inRail) narrow.push({ act: 'other-link', label: t('mail.other_link'),")
            && builder.contains("act: 'open-link', label: t('action.open_link'), note: shownUrl(job.url),")
            && builder.contains("return narrow.length ? [...narrow, ...(lines.length ? ['sep-narrow', ...lines] : [])] : lines;"),
        "the menu does not start with the rail's helpers:\n{builder}"
    );
    assert!(function_body(&desk, "openMenu").contains("if (line.narrow) item.classList.add('narrow-only');"), "a helper's line shows in a wide rail");
    // A menu with no line shown in this layout does not open (a wide rail hides the helpers' lines).
    let opening = function_body(&desk, "openMenu");
    let guard = opening.find("wrap.append(menu);\n  if (!menuLines(menu).length) {\n    menu.remove();\n    return;\n  }").expect("an empty menu opens");
    assert!(guard < opening.find("shownMenu = {").expect("openMenu keeps the open menu"), "the empty-menu check comes after the menu is kept");
    assert!(desk.contains("filter((n) => !n.disabled && n.offsetParent !== null)"), "the arrows walk onto a hidden line");
}

/// P19.11: the list starts near the top. The tab strip sticks under the header (its height and the
/// header's measured into `--header-h` / `--sticky-top`, which P19.9's scroll padding uses), opaque,
/// in the right layer; the Email toolbar is one flex line that wraps without scrolling sideways,
/// «?» never alone; every tab's helper sentence is behind its «?» (aria-expanded, aria-controls,
/// Escape, a press outside), no longer a standing paragraph; a menu never goes under the strip.
/// Negative control: `.ib-filters { display: flex; … }` put back (the «?» wraps alone) → fails.
#[test]
fn the_list_starts_near_the_top() {
    let assets = all_assets();
    let page = assets["mcr.html"].as_str();
    let code = |name: &str| -> String {
        let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let sheet = |name: &str| -> String {
        let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped")).replace("\r\n", "\n");
        let mut out = String::new();
        let mut rest = src.as_str();
        while let Some(at) = rest.find("/*") {
            out.push_str(&rest[..at]);
            rest = rest[at..].split_once("*/").map_or("", |(_, after)| after);
        }
        out.push_str(rest);
        out
    };
    let css = format!("{}\n{}", sheet("static/app.css"), sheet("static/status.css"));
    let rules = |sel: &str| -> Vec<String> {
        css.split('}')
            .filter_map(|block| block.rsplit_once('{'))
            .filter(|(head, _)| {
                let head = head.rsplit_once('{').map_or(*head, |(_, h)| h);
                head.split(',').any(|s| s.trim() == sel)
            })
            .map(|(_, body)| body.to_string())
            .collect()
    };
    let has = |sel: &str, decl: &str| rules(sel).iter().any(|b| b.contains(decl));
    let z = |sel: &str| -> i32 {
        rules(sel)
            .iter()
            .find_map(|b| b.split("z-index:").nth(1).and_then(|v| v.split(';').next()).map(|v| v.trim().parse().unwrap()))
            .unwrap_or_else(|| panic!("{sel} has no z-index"))
    };

    // 1. The strip sticks under the header, opaque, as wide as the page's padding, with a shadow when stuck.
    assert!(has(".desk-page .tabs", "position: sticky; top: var(--header-h); z-index: 35;"), "the tab strip does not stick under the header");
    assert!(has(".desk-page .tabs", "background: var(--bg);") && has(".desk-page .tabs", "margin: 0 -24px 12px; padding: 0 24px 2px;"), "the list shows through or beside the stuck strip");
    assert!(has(".desk-page .tabs.stuck", "box-shadow:"), "a stuck strip has no edge");
    // Its layer: above a row with an open menu, under the header (and its panel), the side panel, the dialogs.
    let strip = z(".desk-page .tabs");
    assert!(z(".mail.menu-open") < strip && z(".help-pop") < strip, "a row or a «?» box is drawn over the stuck strip");
    for over in [".topbar", ".side-panel", ".modal", ".toast-host"] {
        assert!(z(over) > strip, "{over} opens under the tab strip");
    }
    let header = page.split("<header").nth(1).and_then(|s| s.split("</header>").next()).unwrap();
    assert!(header.contains("id=\"health-panel\""), "the pill's panel left the header (its layer is the header's, over the strip)");
    let strip_html = page.split("<div class=\"tabs\">").nth(1).and_then(|s| s.split("<!-- Every mail").next()).expect("the tab strip");
    assert!(strip_html.contains("id=\"help-menu\"") && strip_html.contains("id=\"add-btn\""), "«Βοήθεια» or «+ Προσθήκη συνδέσμου» left the strip");
    // The late strip, the self-heal lines and the offline banner stay above it and scroll away.
    let main = page.split("<main>").nth(1).unwrap();
    let tabs_at = main.find("<div class=\"tabs\">").unwrap();
    for id in ["id=\"offline-banner\"", "id=\"health-banner\"", "id=\"selfheal-lines\"", "id=\"late-strip\""] {
        assert!(main.find(id).expect(id) < tabs_at, "{id} is not above the tabs");
    }
    for sel in ["#offline-banner", "#health-banner", "#selfheal-lines", ".late-strip", ".attn"] {
        for body in rules(sel) {
            assert!(!body.contains("sticky"), "{sel} sticks");
        }
    }
    // The heights, measured: at the start, on a resize and when the header or the strip wraps.
    assert!(has(":root", "--header-h: 61px;") && has("html", "scroll-padding-top: calc(var(--sticky-top) + 12px);"), "no --header-h, or the scroll padding is not --sticky-top's");
    let mcr = code("static/mcr.js");
    let measure = function_body(&mcr, "measureSticky");
    for needle in [
        "const header = Math.ceil(topbar ? topbar.getBoundingClientRect().height : 61);",
        "const strip = Math.ceil(tabStrip ? tabStrip.getBoundingClientRect().height : 0);",
        "document.documentElement.style.setProperty('--header-h', `${header}px`);",
        "document.documentElement.style.setProperty('--sticky-top', `${header + strip}px`);",
    ] {
        assert!(measure.contains(needle), "--header-h / --sticky-top lost {needle}");
    }
    for needle in [
        "const watch = new ResizeObserver(() => { measureSticky(); markStuck(); });",
        "for (const node of [topbar, tabStrip, ...['offline-banner', 'health-banner', 'selfheal-lines', 'late-strip'].map((id) => document.getElementById(id))]) {\n    if (node) watch.observe(node);",
        "window.addEventListener('resize', measureSticky);",
        "window.addEventListener('scroll', markStuck, { passive: true });",
    ] {
        assert!(mcr.contains(needle), "the sticky heights are not kept right: {needle}");
    }
    // A row's menu turns or shuts before it reaches the strip.
    let place = function_body(&assets["static/desk.js"], "placeMenu").to_string();
    assert!(place.contains("const strip = document.querySelector('.tabs');") && place.contains("strip ? strip.getBoundingClientRect().bottom : 0"), "a menu goes under the sticky tab strip:\n{place}");

    // 2. The Email toolbar: one flex line, chips → «?» → search, wrapping, never sideways.
    let toolbar = page.split("<div class=\"ib-toolbar\">").nth(1).and_then(|s| s.split("<div id=\"inbox-list\"").next()).expect("the toolbar");
    let at = |needle: &str| toolbar.find(needle).unwrap_or_else(|| panic!("the toolbar has no {needle}"));
    assert!(at("id=\"inbox-filters\"") < at("id=\"inbox-tail\"") && at("id=\"inbox-tail\"") < at("id=\"help-q-email\"") && at("id=\"help-q-email\"") < at("id=\"inbox-search\""), "the toolbar's order is not chips, «?», search");
    // P22.2: what is out of the list («Αρχειοθετημένα», «Αγνοημένα») and «Καθαρισμός λίστας» are under
    // «Περισσότερα ▾»; the two stand as chips while one of them is pressed, so the pressed one shows.
    let inbox = code("static/inbox.js");
    let filters = function_body(&inbox, "renderFilters");
    assert!(inbox.contains("const REST = ['archived', 'ignored'];") && filters.contains("{ class: 'fchip', 'data-act': 'filter-more' }"), "no «Περισσότερα ▾»");
    assert!(
        filters.contains("const out = REST.includes(list.filter);")
            && filters.contains("for (const key of REST) if (chips.get(key).chip.hidden === out) chips.get(key).chip.hidden = !out;")
            && filters.contains("if (out && hadFocus) chips.get(list.filter).chip.focus({ preventScroll: true });"),
        "the pressed filter hides in the menu, or takes the focus with it:\n{filters}"
    );
    assert!(has(".ib-toolbar", "display: flex;") && has(".ib-toolbar", "flex-wrap: wrap;"), "the toolbar is not one wrapping line");
    assert!(has(".ib-filters", "display: contents;"), "the chips are a box of their own: «?» wraps alone after them");
    assert!(has(".ib-chips", "flex-wrap: wrap;") && has(".ib-chips", "min-width: 0;"), "the chips do not wrap in a narrow window");
    assert!(has(".ib-tail", "display: inline-flex;") && has(".ib-tail", "flex: none;"), "«?» can break");
    // The search shrinks to 200 px before it takes a line of its own; its placeholder is cut with an ellipsis.
    assert!(has(".ib-toolbar input[type=\"search\"]", "flex: 1 1 200px; width: auto; min-width: 0; max-width: 420px;") && has(".ib-toolbar input[type=\"search\"]", "text-overflow: ellipsis;"), "the search keeps a fixed width that pushes the line sideways");
    // One row for the strip and the header down to 900 px: the short forms under 1100 px, «?» for «Βοήθεια» under 1000 px.
    let narrow = css.split("@media (max-width: 1100px) {").nth(1).and_then(|s| s.split("\n}").next()).expect("the 1100 px block");
    assert!(narrow.contains("#review-older[data-short]:not([data-short=\"\"])::before { content: attr(data-short) / \"\"; font-size: 12px; }") && narrow.contains("#health-admin[data-short]:not([data-short=\"\"])::before { content: attr(data-short) / \"\"; font-size: 14px; }"), "the strip or the header wraps at 960 px");
    let narrower = css.split("@media (max-width: 1000px) {").nth(1).and_then(|s| s.split("\n}").next()).expect("the 1000 px block");
    assert!(narrower.contains("#help-btn::before { content: \"?\" / \"\";"), "«Βοήθεια» keeps the strip on two rows at 960 px");
    assert!(mcr.contains("const olderShort = split && counts.review_older > 0 ? t('counts.older.short', { n: counts.review_older }) : '';") && mcr.contains("if (admin.dataset.short !== (s.adminShort || '')) admin.dataset.short = s.adminShort || '';"), "no short form is given");
    assert_eq!(desk_dictionary(&assets).get("counts.older.short").map(String::as_str), Some("+{n}"));
    for sel in [".ib-toolbar", ".ib-chips", ".ib-filters"] {
        for body in rules(sel) {
            assert!(!body.contains("overflow-x") && !body.contains("nowrap"), "{sel} scrolls sideways or cannot wrap");
        }
    }

    // 3. Every tab's sentence behind its «?»: no standing paragraph, the same words.
    let words = desk_dictionary(&assets);
    for (tab, key) in [("email", "inbox.intro"), ("queue", "queue.intro"), ("review", "review.intro"), ("completed", "completed.intro")] {
        let button = format!("<button class=\"btn btn-icon btn-more help-q\" type=\"button\" id=\"help-q-{tab}\" data-act=\"help-{tab}\" aria-expanded=\"false\" aria-controls=\"help-pop-{tab}\" data-t-aria-label=\"help.tab\" data-t-title=\"help.tab\">?</button>");
        assert!(page.contains(&button), "the {tab} tab has no «?»");
        let pop = page.split(&format!("<div class=\"help-pop\" id=\"help-pop-{tab}\" hidden>")).nth(1).and_then(|s| s.split("</div>").next()).unwrap_or_else(|| panic!("no box for the {tab} tab"));
        assert!(pop.contains(&format!("<p data-t=\"{key}\"></p>")), "the {tab} tab's sentence is not in its box");
        assert_eq!(page.matches(&format!("data-t=\"{key}\"")).count(), 1, "the {tab} tab's sentence still stands on the page");
        let section = page.split(&format!("id=\"tab-{tab}\"")).nth(1).and_then(|s| s.split("</section>").next()).unwrap();
        assert!(section.contains(&button), "the {tab} tab's «?» is not in its tab");
        assert!(words.get(key).is_some_and(|w| !w.is_empty()), "`{key}` has no words");
    }
    assert_eq!(words.get("help.tab").map(String::as_str), Some("Τι δείχνει αυτή η καρτέλα"));
    // The other tabs keep their controls.
    for id in ["clear-finished", "review-journalist", "review-search", "hide-old-review", "journalist-filter", "group-filter", "completed-search"] {
        assert!(page.contains(&format!("id=\"{id}\"")), "a tab lost #{id}");
    }
    let help = function_body(&mcr, "helpBox");
    for needle in [
        "button.setAttribute('aria-expanded', 'true');",
        "button.setAttribute('aria-expanded', 'false');",
        // Escape anywhere on the page shuts it; the focus goes back to «?» only from inside the box.
        "document.addEventListener('keydown', (ev) => {\n    if (ev.key !== 'Escape' || box.hidden) return;",
        "shut(box.contains(document.activeElement));",
        "if (!box.hidden && !box.contains(ev.target) && !button.contains(ev.target)) shut(false);",
        // Inside the window, 16 px from both edges, at every width.
        "box.style.setProperty('--pop-shift', '0px');",
        "const left = Math.max(HELP_EDGE, Math.min(r.left, width - HELP_EDGE - r.width));",
        "box.style.setProperty('--pop-shift', `${Math.round(left - r.left)}px`);",
    ] {
        assert!(help.contains(needle), "«?» lacks {needle}:\n{help}");
    }
    assert!(mcr.contains("const HELP_EDGE = 16;"), "the «?» box has no edge");
    assert!(mcr.contains("for (const button of document.querySelectorAll('.help-q')) helpBox(button);"), "a «?» opens nothing");
    // It floats (a box in the flow would move the list under the press that shuts it), and it fits the window.
    assert!(has(".help-pop", "position: absolute;") && has(".help-pop", "left: var(--pop-shift, 0px);") && has(".help-pop", "max-width: min(420px, calc(100vw - 32px));"), "the «?» box moves the list or leaves the window");
    assert!(has(".card:has(.help-pop:not([hidden]))", "z-index: 30;"), "a «?» box in a card is under the next card");

    // 4. The rhythm: 12 px under the header and under the strip, 8 px under a strip above the tabs, 8 px under the toolbar.
    assert!(has(".desk-page main", "padding-top: 12px;") && has("#health-banner", "margin-bottom: 8px;") && has("#tab-email.stack > * + *", "margin-top: 8px;"), "the top is not on the 4/8 px steps");
    assert!(has(".attn-row", "min-height: 36px;") && has(".attn .btn", "min-height: 28px;"), "a line of «Προσοχή» is not one line, or its buttons are under 24 px");
}

/// P19.11: where every health check shows on the desk, by state. Nothing `down` is hidden from MCR,
/// whoever fixes it: it is in «Προσοχή» and in the pill's own (coloured) number. A degraded check is
/// there too when it is MCR's, unknown to the desk, or one whose degraded state already misses videos
/// (`mail`, `browser`); only the administrator's other degraded checks are the muted «· Διαχ. N».
/// The LLM is in the panel only, as before (`healthProblems`). The table below is the pin; it is
/// computed from notify.js's own table and rule, so a change to either fails here.
/// Negative controls: `mail` down hidden (the `down` line of `forMcr` removed) → fails; an
/// administrator-only degraded check listed (`tools` added to MISSES_VIDEOS) → fails.
#[test]
fn every_check_has_its_place_on_the_desk() {
    let assets = all_assets();
    let notify = assets["static/notify.js"].as_str();
    // The rule, as written.
    let rule = function_body(notify, "forMcr");
    assert!(
        rule.contains("  if (check && check.state === 'down') return true;\n  const who = CHECK_WHO[name];\n  return !who || who === 'mcr' || MISSES_VIDEOS.includes(name);"),
        "forMcr is not «anything down; MCR's, unknown or missing videos when degraded»:\n{rule}"
    );
    assert!(function_body(notify, "healthProblems").contains("c.state !== 'ok' && name !== 'llm'"), "the LLM's place changed");
    let misses: Vec<&str> = notify
        .split("export const MISSES_VIDEOS = [")
        .nth(1)
        .and_then(|s| s.split("];").next())
        .expect("MISSES_VIDEOS")
        .split(',')
        .map(|s| s.trim().trim_matches('\''))
        .filter(|s| !s.is_empty())
        .collect();
    let table = notify.split("export const CHECK_WHO = {").nth(1).and_then(|s| s.split("\n};").next()).expect("CHECK_WHO");
    let who = |name: &str| -> Option<String> {
        table.lines().find_map(|l| l.strip_prefix(&format!("  {name}: '")).and_then(|s| s.split('\'').next()).map(str::to_string))
    };
    // Where a check shows: "banner" (in «Προσοχή» and the pill's number), "admin" (the muted
    // «· Διαχ. N» and the panel), "panel" (the panel only).
    let place = |name: &str, state: &str| -> &'static str {
        if name == "llm" {
            return "panel";
        }
        if state == "down" {
            return "banner";
        }
        match who(name) {
            None => "banner",
            Some(w) if w == "mcr" || misses.contains(&name) => "banner",
            Some(_) => "admin",
        }
    };
    let health_rs = include_str!("../../omni-core/src/health.rs");
    let module = health_rs.split("pub mod checks {").nth(1).and_then(|s| s.split("\n}").next()).expect("checks module");
    let names: Vec<&str> = module.lines().filter_map(|l| l.trim().strip_prefix("pub const ")).filter_map(|l| l.split('"').nth(1)).collect();
    // The pin: one row per check of the server, `degraded / down`.
    let expected: BTreeMap<&str, (&str, &str)> = [
        ("mail", ("banner", "banner")),
        ("llm", ("panel", "panel")),
        ("tools", ("admin", "banner")),
        ("pinned_tools", ("admin", "banner")),
        ("encoder", ("admin", "banner")),
        ("watchfolder", ("banner", "banner")),
        ("browser", ("banner", "banner")),
        ("disk", ("admin", "banner")),
        ("queue", ("banner", "banner")),
        ("selfcheck", ("admin", "banner")),
        ("deno", ("admin", "banner")),
        ("accounts", ("admin", "banner")),
        ("sites", ("banner", "banner")),
        ("cookies", ("admin", "banner")),
        ("lockdown", ("admin", "banner")),
        ("archive", ("admin", "banner")),
        ("workers", ("admin", "banner")),
        ("config", ("admin", "banner")),
        ("maintenance", ("admin", "banner")),
        ("database", ("admin", "banner")),
        ("tasks", ("admin", "banner")),
        ("secrets", ("admin", "banner")),
        ("egress", ("admin", "banner")),
        ("adblock", ("admin", "banner")),
    ]
    .into_iter()
    .collect();
    let mut seen = std::collections::BTreeSet::new();
    for name in names {
        let want = expected.get(name).unwrap_or_else(|| panic!("the server's `{name}` check has no row in this table"));
        assert_eq!((place(name, "degraded"), place(name, "down")), *want, "`{name}` (degraded, down) shows elsewhere");
        seen.insert(name);
    }
    assert_eq!(seen.len(), expected.len(), "the table names a check the server does not have");
    // A check the desk does not know (a newer server): in «Προσοχή», never hidden.
    assert_eq!((place("a_new_check", "degraded"), place("a_new_check", "down")), ("banner", "banner"));
    // Only a `down` that stops videos is never folded: the mailbox's `down` may fold with the rest.
    assert!(function_body(notify, "stopsVideos").contains("return !!check && check.state === 'down' && name !== 'mail';"));
}

/// P19.12: news is not an error. What the desk tells by itself (a video that needs a person, a
/// health problem, a mail that settled with failures, the reminder, a list that did not load) is
/// news: amber, polite, 15 s, one «Προβολή»; the red, sticky error is only for the operator's own
/// click. The reminder says how many and how long; a failing poll is one line, not a toast per poll;
/// the messages sit top right under the sticky strip on the desk; /user keeps its place.
/// Negative control: the review message raised as `'bad'` again → fails.
#[test]
fn news_is_not_an_error() {
    let assets = all_assets();
    let code = |name: &str| -> String {
        let src = assets.get(name).unwrap_or_else(|| panic!("{name} shipped"));
        src.lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let words = desk_dictionary(&assets);
    let notify = code("static/notify.js");

    // 1. The system's messages are news, each with its action; no error kind left in notify.js.
    for line in notify.lines().filter(|l| l.contains("toast(")) {
        assert!(!line.contains("'bad'"), "notify.js still raises an error message: {}", line.trim());
    }
    let watch = function_body(&notify, "watchStatus");
    for needle in [
        "toast(text, 'news', { topic: 'review', sub: older > 0 ? t('notify.review.older', { n: older }) : null, action: view(() => onOpenReview()) });",
        "toast(t('notify.problem.line', { name: ct.name, happened: ct.happened }), 'news', { topic: `health:${bad.name}`, action: view(() => onOpenHealth()) });",
        "clearNews(`health:${name}`);",
    ] {
        assert!(watch.contains(needle), "watchStatus lacks {needle}:\n{watch}");
    }
    let announce = function_body(&notify, "announce");
    assert!(
        announce.contains("if (s.ok) toast(text, 'ok', { action: view(() => onOpen(s.id)) });")
            && announce.contains("else toast(text, 'news', { topic: `mail:${s.id}`, action: view(() => onOpen(s.id)) });"),
        "a settled mail is not news, or has no «Προβολή»:\n{announce}"
    );
    assert!(notify.contains("const view = (run) => ({ label: t('news.view'), run });") && notify.contains("onOpenHealth = openHealth || onOpenHealth;"));
    // «Προβολή» goes there, with the focus: the mail (its folded day opens in openMail), the review tab, the pill's panel.
    let mcr = code("static/mcr.js");
    for needle in [
        "await openMail(id.slice(0, cut), id.slice(cut + 1));",
        "document.querySelector(`#inbox-list .mail[data-key=\"${CSS.escape(id)}\"] .mail-head`)?.focus({ preventScroll: true });",
        "switchTab('review');\n  document.getElementById('tabbtn-review')?.focus();",
        "setHealthOpen(true);\n  healthPill.focus();",
    ] {
        assert!(mcr.contains(needle), "«Προβολή» does not go there: {needle}");
    }

    // 2. The reminder: how many, and how long the oldest has waited; no age when it is not known.
    let remind = function_body(&notify, "remind");
    assert!(remind.contains("toast(remindText(personCount(q), oldestTodayAt(q), Date.now()), 'news', { topic: 'remind', action: view(() => onOpenReview()) });"), "{remind}");
    let age = function_body(&notify, "waitAge");
    assert!(
        age.contains("if (!Number.isFinite(ms) || ms < 0) return '';")
            && age.contains("if (mins < 60) return t('notify.age.mins', { m: mins });")
            && age.contains("t('notify.age.hours', { h: Math.floor(mins / 60), m: String(mins % 60).padStart(2, '0') })"),
        "{age}"
    );
    let text = function_body(&notify, "remindText");
    assert!(text.contains("const age = oldestAt === null ? '' : waitAge(now - oldestAt);") && text.contains("const ageText = age ? t(n === 1 ? 'notify.remind.age.one' : 'notify.remind.age.other', { age }) : '';") && text.contains("return tn('notify.remind', n, { age: ageText });"), "{text}");
    for (key, want) in [
        ("notify.remind.one", "Υπενθύμιση · 1 βίντεο περιμένει εσάς{age}"),
        ("notify.remind.other", "Υπενθύμιση · {n} βίντεο περιμένουν εσάς{age}"),
        ("notify.remind.age.one", " εδώ και {age}"),
        ("notify.remind.age.other", ", το παλαιότερο {age}"),
        ("notify.age.mins", "{m}′"),
        ("notify.age.hours", "{h} ώ {m}′"),
        ("news.view", "Προβολή"),
        ("poll.failed", "Η λίστα δεν ανανεώθηκε· γίνεται νέα προσπάθεια."),
        ("api.failed", "Δεν έγινε. Δοκιμάστε ξανά· αν επαναλαμβάνεται, ενημερώστε τον διαχειριστή."),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(want), "`{key}`");
    }
    // The fallback error of api(): the dictionary's words.
    let app = &assets["static/app.js"];
    assert!(app.contains(&format!("let message = err.message || '{}';", words["api.failed"])) && !app.contains("Το αίτημα απέτυχε."), "api()'s fallback says only that it failed");

    // 3. A failing poll: one line, raised once after a success, gone when every list loads again;
    // the outage (NETWORK) stays the banner's; nothing else changes the offline logic.
    let failed = function_body(&mcr, "failed");
    assert!(
        failed.contains("if (e.code === 'NETWORK') return;")
            && failed.contains("if (pollRaised) return;\n  pollRaised = true;\n  toast(t('poll.failed'), 'news', { topic: 'poll', stay: true });")
            && !failed.contains("'bad'"),
        "a failing poll toasts every time:\n{failed}"
    );
    let answered = function_body(&mcr, "pollAnswered");
    assert!(answered.contains("if (!pollFailing.delete(source) || pollFailing.size) return;") && answered.contains("clearNews('poll');"), "{answered}");
    let refresh = function_body(&mcr, "refresh");
    assert!(refresh.contains("const failures = listFailures;") && refresh.contains("if (listFailures === failures) pollAnswered('list');"), "a loaded list does not take the line away:\n{refresh}");
    assert!(mcr.contains("} catch (e) { failed(e, 'late'); return; }\n    pollAnswered('late');"), "the late strip's failures are not counted apart");

    // 4. Where they sit: on the desk bottom right (P22.2; they were under the tab strip, over the
    // toolbar and the first section, where the work is now), as on /user and the admin pages; an
    // empty host takes no press; narrow: across. A window under 1460 px has no room for them beside
    // the «Αναίρεση» strip at the bottom centre: the strip moves to the left edge and ends before
    // they start (16 + (100vw − 468) < 100vw − 16 − 420).
    let status = &assets["static/status.css"];
    let desk_host = status.split(".desk-page .desk-toasts {").nth(1).and_then(|s| s.split('}').next()).expect("the desk's host");
    assert!(desk_host.contains("width: min(420px, calc(100vw - 32px)); pointer-events: none;"), "{desk_host}");
    for body in status.split(".desk-toasts {").skip(1).filter_map(|s| s.split('}').next()) {
        assert!(!body.contains("top:"), "the desk's messages cover the toolbar and the first section: {body}");
    }
    let base_host = assets["static/app.css"].split(".toast-host {").nth(1).and_then(|s| s.split('}').next()).expect("the host");
    assert!(base_host.contains("right: 16px;") && base_host.contains("bottom: 16px;"), "{base_host}");
    assert!(
        status.contains("@media (max-width: 1460px) {\n  .desk-page .undo-host { left: 16px; transform: none; max-width: min(560px, calc(100vw - 468px)); }\n}"),
        "a message covers «Αναίρεση»"
    );
    assert!(!mcr.contains("--msg-top") && !code("static/toast.js").contains("toast:line"), "the old place is still measured");
    assert!(status.contains(".desk-page .desk-toasts .toast { pointer-events: auto; }") && status.contains(".toast-stack:empty { display: none; }"));
    assert!(status.contains("@media (max-width: 700px) {\n  .desk-page .desk-toasts { left: 8px; right: 8px; bottom: 72px; width: auto; max-width: none; }"), "a narrow window's messages are not across, or cover «Αναίρεση»");
    // The pill's panel open: an error of MCR's own click stays over it (the host keeps z 80); news and notes step out.
    assert!(status.contains("body.desk-page:has(#health-panel:not([hidden])) .desk-toasts > .toast-stack:not([role=\"alert\"]) { display: none; }"), "the messages cover the pill's panel");
    for body in status.split(".desk-toasts").skip(1).filter_map(|s| s.split('}').next()) {
        assert!(!body.contains("z-index"), "the desk's messages go under something: an error of MCR's own click can be hidden");
    }
    let host_z: i32 = assets["static/app.css"]
        .split(".toast-host {")
        .nth(1)
        .and_then(|s| s.split("z-index:").nth(1))
        .and_then(|s| s.split(';').next())
        .and_then(|v| v.trim().parse().ok())
        .expect("the host's z-index");
    assert!(host_z > 50, "an error is drawn under the pill's panel (50, in the header)");
    assert!(status.contains("body.desk-page:has(#add-panel:not([hidden])) .desk-toasts { right: calc(min(480px, 100vw) + 16px);"), "the messages cover the add-link panel");
    // A line that had the focus goes: the focus to the open tab, never <body>; a line changed in place keeps its «Προβολή».
    let toast_src = code("static/toast.js");
    assert!(function_body(&toast_src, "drop").contains("if (hadFocus) document.querySelector('.tab[aria-selected=\"true\"]')?.focus({ preventScroll: true });"), "a closed line drops the focus");
    let shown = function_body(&toast_src, "showNews");
    assert!(shown.contains("same.act = opts.action ? opts.action.run : null;") && shown.contains("if (old && opts.action) {\n      if (old.textContent !== opts.action.label) old.textContent = opts.action.label;"), "a line changed in place rebuilds its button:\n{shown}");
    assert!(function_body(&toast_src, "actionButton").contains("const run = node.act;"), "«Προβολή» runs an old action");
    // Four mails settled at once: two notes and «Και 2 ακόμη», within the desk's three.
    let announced = function_body(&notify, "announce");
    assert!(announced.contains("const shown = done.length > 3 ? 2 : done.length;") && announced.contains("if (done.length > shown) toast(tn('notify.mails.more', done.length - shown), 'ok');"), "the «+N» note takes the first mail's away");
    let app_css = &assets["static/app.css"];
    let base = app_css.split(".toast-host {").nth(1).and_then(|s| s.split('}').next()).unwrap();
    assert!(base.contains("bottom: 16px;"), "/user and the admin pages lost their place");
    assert!(status.contains(".toast.news { display: flex; align-items: center; gap: 10px; border-left-color: var(--warn); }") && status.contains(".toast .toast-act { flex: none; min-height: 28px;"), "news has no amber edge or no small action");

    // 5. /user and the admin pages: notes as before (6 s, no cap, no pause) where the page is not the desk.
    let toast = code("static/toast.js");
    assert!(toast.contains("const DESK = document.body.classList.contains('desk-page');") && toast.contains("if (!DESK) {\n    setTimeout(() => node.remove(), PASSING_MS);\n    return;\n  }"), "/user's notes changed");
    assert!(toast.contains("while (notes.children.length > MAX_NOTES) drop(notes.firstElementChild);") && toast.contains("export const MAX_NOTES = 3;"), "the desk's notes pile up");
    assert!(!assets["user.html"].contains("desk-page"), "/user takes the desk's place for messages");
}

/// P23.4: the window for watching a video and for choosing a piece of a long one: the server alone
/// says when it is offered, a waiting video offers the choice and not «Δοκιμή ξανά» first, closing
/// frees the file, others' words are text, and every word of it is in the dictionary.
/// How the window behaves is player_browser_tests.rs; here is only what the source must keep.
#[test]
fn the_video_window_is_offered_by_the_servers_word_and_lets_go_of_the_file() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    let src = |name: &str| -> String {
        assets[&format!("static/{name}")].lines().filter(|l| !is_comment(l)).collect::<Vec<_>>().join("\n")
    };
    let (desk, player, inbox, mcr) = (src("desk.js"), src("player.js"), src("inbox.js"), src("mcr.js"));

    assert!(desk.contains("const choosable = (j) => j.can_choose_piece === true;"), "the page has its own rule for when a piece can be chosen");
    assert!(desk.contains("const watchable = (j) => j.has_source === true && j.status !== 'AWAITING_APPROVAL' && j.clip_state !== 'wait';"));
    let next = function_body(&desk, "nextStep");
    assert!(next.contains("if (job.clip_state === 'wait') return offers('cut', job, opts) ? 'cut' : null;\n  if (opts.ctx"), "a waiting video has another next step:\n{next}");

    // Every way out goes through `ended`, which drops the address: a paused video keeps the file open.
    let ended = player.split("  function ended() {").nth(1).and_then(|s| s.split("\n  }\n").next()).expect("ended");
    for part in ["ends.abort();", "clearTimeout(timer);", "cancelAnimationFrame(ticking);", "sizes.disconnect();", "video.pause();", "video.removeAttribute('src');", "video.load();"] {
        assert!(ended.contains(part), "closing leaves something running: {part}\n{ended}");
    }
    assert!(!player.contains("setInterval") && !player.contains("innerHTML") && !player.contains("blob:") && !player.contains("createObjectURL"));

    // A list drawn again shows a changed choice.
    let sig = inbox.split("const jobSig = ").nth(1).and_then(|s| s.split("]);").next()).expect("jobSig");
    for field in ["j.clip_state", "j.clip_in_ms", "j.clip_out_ms", "j.can_choose_piece", "j.has_source", "j.link_title"] {
        assert!(sig.contains(field), "a changed {field} does not redraw the mail's card");
    }
    // The link's title on the three kinds of card, the piece also on the delivered rows.
    for card in ["activeCard", "deliveredCard", "reviewCard"] {
        assert!(function_body(&mcr, card).contains("linkTitleNode(job)") && function_body(&mcr, card).contains("pieceNote(job)"), "{card} lacks the link's title or the piece");
    }
    assert!(function_body(&mcr, "completedRow").contains("pieceNote(job)"));
    assert!(function_body(&inbox, "paintJob").contains("linkTitleNode(j, detail && detail.subject)") && function_body(&inbox, "paintJob").contains("pieceNote(j)"));
    assert!(function_body(&inbox, "detailNode").contains("el('span', {}, d.desk_note)"), "the model's sentence is not shown as text");

    // Each code the server can send has words (the page adds FAILED for one it does not know).
    use omni_broadcast::source_preview::ErrorKind as E;
    for code in [E::Unreadable, E::NoVideo, E::LowDisk, E::Timeout].map(|e| e.as_str()) {
        assert!(words.contains_key(&format!("pl.error.{code}")) && player.contains(&format!("'{code}'")), "no words for {code}");
    }
    for key in ["pl.error.FAILED", "pl.no.whole", "pl.no.time", "pl.no.short", "pl.no.long", "pl.here_in", "pl.here_out"] {
        assert!(words.contains_key(key), "{key} has no words");
    }
    let keys = src("keys.js");
    let sheet = keys.split("export const PLAYER_SHORTCUTS = [").nth(1).and_then(|s| s.split("];").next()).expect("PLAYER_SHORTCUTS");
    for key in ["keys.player.space", "keys.player.play", "keys.player.marks", "keys.player.frame", "keys.player.second"] {
        assert!(sheet.contains(key) && words.contains_key(key), "the sheet lacks {key}");
    }

    // Admin: the limit is a field with its help, and the reason a job was touched has words.
    assert!(assets["admin.html"].contains("id=\"op-clip\" min=\"0\" max=\"180\"") && assets["static/admin-settings.js"].contains("['op-clip', 'clip_ask_over_mins', 'number'],"));
    assert!(assets["static/admin-overview.js"].contains("'clip',"));
    for dict in ["admin-text.el.js", "admin-text.en.js"] {
        for key in ["admin.op.clip", "admin.op.clip.help", "admin.touch.clip"] {
            assert!(assets[&format!("static/{dict}")].contains(&format!("'{key}':")), "{dict} lacks {key}");
        }
    }
    // A piece says so where the delivered video is one line, and over its preview, which plays the whole source.
    assert!(inbox.contains("compact ? pieceNote(j) : null"), "a delivered piece looks like the whole video");
    assert!(desk.contains("note: cut ? null : pieceNote(j)"), "the preview does not say which piece went out");
}

/// The codes a failed copy into Dalet, or a move that did not follow it, can leave on a job (P27.1).
const COPY_CODES: [&str; 12] = [
    "NO_FOLDER", "UNREACHABLE", "DENIED", "NO_SPACE", "SIZE", "NAMES", "SOURCE", "CHECK_DALET", "INTERRUPTED", "INTERNAL",
    "MOVE_IN_USE", "MOVE_FAILED",
];

/// P27.1 «Ingest στο Dalet» (experimental): with the switch off the button, its title and its request
/// are the old ones; with it on they are the copy's, and the request says so (`mode=copy`), so the
/// server can refuse a page whose mode is stale. A button acts in the mode it was drawn with. The mode
/// comes from every status payload, and is in each signature that decides a redraw.
/// Negative controls: `mode: 'copy'` dropped from the mail's body → fails; `copySig(j)` dropped from
/// `jobSig` → fails.
#[test]
fn the_ingest_button_copies_into_dalet_only_in_copy_mode() {
    let assets = all_assets();
    let desk = &assets["static/desk.js"];
    let inbox = &assets["static/inbox.js"];
    let mcr = &assets["static/mcr.js"];
    let words = desk_dictionary(&assets);

    // The mode: off until the server says on.
    assert!(desk.contains("let copyMode = false;"), "the desk starts in copy mode");
    assert!(function_body(mcr, "loadStatusOnce").contains("if (setIngestCopy(data.ingest_copy === true)) refresh();"), "the mode is not read from the status");
    assert!(mcr.contains("window.addEventListener('desk:ingest-mode', loadStatus);"), "a refused mode does not load the status");
    assert!(function_body(desk, "modeChanged").contains("if (code === 'MODE_CHANGED') window.dispatchEvent(new CustomEvent('desk:ingest-mode'));"));
    assert!(function_body(desk, "ingestJob").contains("modeChanged(e.code);") && function_body(inbox, "ingestMail").contains("modeChanged(err.code);"), "a stale page keeps its old mode");

    // A video: its button's words, title and request.
    let builder = function_body(desk, "jobActions");
    assert!(builder.contains("const copy = ingestCopy();\n  if (copy) RUN.ingest = (j, anchor) => copyJob(j, after, anchor);"), "the press does not act in the mode the card was drawn with:\n{builder}");
    let on = builder.find("else if (next === 'ingest' && copy) first = button('ingest', 'btn btn-state', t('action.ingest_copy'), t(copyTrouble(job) === 'move' ? 'desk.dalet.title_move' : 'desk.dalet.title'));").expect("no button in copy mode");
    let off = builder.find("else if (next === 'ingest') first = button('ingest', 'btn btn-state', t('action.ingest'), t('desk.ingest.title'));").expect("no button with the copy off");
    assert!(on < off, "copy mode is never reached");
    assert!(function_body(desk, "startCopy").contains("api(`/api/jobs/${id}/ingested?mode=copy${again ? '&again=1' : ''}`, { method: 'POST' })"), "a copy's request does not say its mode");
    let old = function_body(desk, "ingestJob");
    assert!(old.contains("api(`/api/jobs/${job.id}/ingested`, { method: 'POST' })") && !old.contains("mode="), "the old press says a mode:\n{old}");

    // A mail: the same.
    let line = function_body(inbox, "ingestMailButton");
    assert!(line.contains("if (ingestCopy()) {") && line.contains("title: t('desk.dalet.title'), 'data-act': 'ingest',") && line.contains("ingestMail(ev.currentTarget, live(), true)"), "{line}");
    assert!(line.contains("}, t('mail.dalet.button', { n: e.to_ingest - copying }));") && line.contains("}, t('mail.ingest.button', { n: e.to_ingest }));"), "{line}");
    let mail = function_body(inbox, "ingestMail");
    assert!(mail.starts_with("button, e, copy = false) {"), "a mail's press copies unless told not to");
    assert!(mail.contains("? await api('/api/mails/ingested', { method: 'POST', body: { key: e.key, mode: 'copy' } })\n        : await api('/api/mails/ingested', { method: 'POST', body: { key: e.key } });"), "{mail}");
    assert!(mail.contains("api(`/api/jobs/${j.id}/ingested`, { method: 'POST' })"), "a link added by hand asks in another way with the copy off");

    // A change of the mode, or of a copy, redraws what is on screen.
    let sig = inbox.split("const jobSig = (j) =>").nth(1).and_then(|s| s.split(";\n").next()).expect("jobSig");
    assert!(sig.contains("copySig(j)"), "the open mail's cards miss the copy: {sig}");
    assert!(desk.contains("export const copySig = (job) => [copyMode, isCopying(job), job.ingest_copy_state, job.ingest_copy_code];"));
    assert_eq!(function_body(inbox, "paintHead").matches("ingestCopy(), copyingOf(e)]);").count(), 2, "the row or its buttons miss the copy");
    assert!(function_body(mcr, "queueSig").contains("JSON.stringify([job, copySig(job)])") && function_body(mcr, "loadCompleted").contains("JSON.stringify([job, groupGen, copySig(job)])"), "the other tabs miss the copy");

    for (key, text) in [
        ("action.ingest", "Έγινε ingest"),
        ("mail.ingest.button", "Έγινε ingest ({n})"),
        ("desk.ingest.title", "Το MCR πέρασε το βίντεο στο Dalet. Το αρχείο μετακινείται στον υποφάκελο Ingested."),
        ("action.ingest_copy", "Ingest στο Dalet"),
        ("mail.dalet.button", "Ingest στο Dalet ({n})"),
        ("mail.dalet.running", "Αντιγράφεται στο Dalet… ({n})"),
        ("desk.dalet.running", "Αντιγράφεται στο Dalet…"),
        ("desk.dalet.title_move", "Το βίντεο είναι ήδη στο Dalet. Το κουμπί μετακινεί μόνο το αρχικό στον υποφάκελο Ingested."),
        ("desk.dalet.title", "Αντιγράφει το βίντεο στον φάκελο του Dalet και μετά μετακινεί το αρχικό στον υποφάκελο Ingested. Μην το περάσετε και με το χέρι."),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
}

/// P27.1: a running copy closes the gate (no second press) and shows a disabled button in the same
/// place, whichever desk started it; a failed copy, or a move that did not follow, says its reason on
/// all three tabs and opens a one-line card out; every code has its sentence, which says that the
/// original stayed, or that the video is in Dalet and the next press only moves.
/// Negative controls: `!isCopying(job)` dropped from `canIngest` → fails; `copyNote(job)` dropped from
/// `completedRow` → fails; one `desk.dalet.why.…` line removed → fails.
#[test]
fn a_running_copy_closes_the_gate_and_a_failed_one_says_why() {
    let assets = all_assets();
    let desk = &assets["static/desk.js"];
    let inbox = &assets["static/inbox.js"];
    let mcr = &assets["static/mcr.js"];
    let words = desk_dictionary(&assets);

    let can = desk.split("export const canIngest = (job) =>").nth(1).and_then(|s| s.split(";\n").next()).expect("canIngest");
    assert!(can.contains("&& !isCopying(job)"), "a running copy can be pressed again: {can}");
    assert!(function_body(desk, "isCopying").contains("!job.ingested_at && (job.ingest_copy_state === 'running' || startedHere.has(job.id))"), "a copy another desk started is not seen");
    let builder = function_body(desk, "jobActions");
    assert!(builder.contains("isCopying(job)) first = el('button', { class: 'btn btn-state', type: 'button', disabled: true, 'data-act': 'ingest' }, t('desk.dalet.running'));"), "no busy button:\n{builder}");
    let line = function_body(inbox, "ingestMailButton");
    assert!(line.contains("if (copying && copying >= e.to_ingest) {") && line.contains("disabled: true, 'data-act': 'ingest' }, t('mail.dalet.running', { n: copying }));"), "{line}");
    assert!(function_body(inbox, "ingestMail").contains("&& !x.ingested_at && !isCopying(x))"), "a link's running copy is asked again");

    // The reason: never on an ingested, a taken back (`undone`) or a running one, nor with the switch off.
    let trouble = function_body(desk, "copyTrouble");
    assert!(trouble.contains("if (!copyMode || job.status !== 'COMPLETED' || job.ingested_at || isCopying(job)) return null;") && !trouble.contains("undone"), "{trouble}");
    assert!(function_body(desk, "copyNote").contains("trouble === 'failed' ? 'jc-hint bad' : 'jc-hint'"));
    assert!(function_body(inbox, "moreNode").contains("const note = copyNote(j);\n  if (note) box.append(note);"), "the open mail's card has no reason");
    for card in ["deliveredCard", "completedRow"] {
        assert!(function_body(mcr, card).contains("copyNote(job),"), "{card} has no reason");
    }
    let paint = function_body(inbox, "paintJob");
    let compact = paint.split("const compact = ").nth(1).and_then(|s| s.split(";\n").next()).expect("compact");
    assert!(compact.contains("&& !note"), "a failed copy hides in a one-line card: {compact}");
    // The mail's row says it too, before what may be cut off its dim line.
    let status = function_body(inbox, "rowStatus");
    assert_eq!(status.matches("joined([...copies,").count() + status.matches("...need.slice(1), ...copies,").count(), 4, "a branch of the row's status leaves a failed copy unsaid:\n{status}");
    assert_eq!(words["mail.dalet.sum.failed.one"], "1 δεν αντιγράφηκε στο Dalet");

    for code in COPY_CODES {
        let text = words.get(&format!("desk.dalet.why.{code}")).unwrap_or_else(|| panic!("no words for {code}"));
        if code.starts_with("MOVE_") {
            assert!(text.starts_with("Το βίντεο είναι στο Dalet.") && text.contains("επόμενο πάτημα μόνο το μετακινεί"), "{code}: {text}");
        } else {
            assert!(text.contains("έμεινε στη θέση του") && !text.contains("είναι στο Dalet"), "{code} does not say where the original is: {text}");
        }
    }
    assert!(words["desk.dalet.why.other"].contains("έμεινε στη θέση του"));
    assert!(function_body(desk, "copyWhy").contains("t(code && has(key) ? key : 'desk.dalet.why.other')"), "an unknown code shows as its key");

    // The history: the three new lines and the two old ones, in the server's exact prefixes.
    let told = function_body(desk, "eventText");
    for (prefix, key) in [
        ("/^Copied to Dalet by ", "event.dalet_copied"),
        ("/^Copy to Dalet failed ", "event.dalet_failed"),
        ("/^Copied to Dalet but not moved ", "event.dalet_not_moved"),
        ("/^Ingest done by ", "event.ingest_done"),
        ("/^Ingest undone by ", "event.ingest_undone"),
    ] {
        assert!(told.lines().any(|l| l.contains(prefix) && l.contains(&format!("t('{key}'"))), "the history does not tell {prefix}");
        assert!(words.contains_key(key), "no words for {key}");
    }
}

/// P27.1: nothing is told as done before it is. One watcher per desk asks for the copies this page
/// started; a press is told once, when all of its copies ended; a part is told as a part, and each
/// file that did not get there is named with its reason. A second copy is asked first, never in red,
/// and the undo says that the copy stayed in Dalet.
/// Negative controls: `clearCopyErrors(jobs)` or the `refocus()` call of `followCopies` removed → fails
/// (here and in `desk_page/checks.js`); the `done_some` line of `tellCopies` removed → fails; `asks` sent with no
/// `confirmDialog` → fails.
#[test]
fn a_copy_into_dalet_is_told_when_it_ended_and_a_part_as_a_part() {
    let assets = all_assets();
    let desk = &assets["static/desk.js"];
    let inbox = &assets["static/inbox.js"];
    let words = desk_dictionary(&assets);

    let follow = function_body(desk, "followCopies");
    assert!(follow.contains("watchCopies(started, after, (rows) => tellCopies(rows, jobs.length, answer));"), "the result does not wait for the copies:\n{follow}");
    assert!(!follow.contains("undoToast(") && !follow.contains("'ok'") && !follow.contains("answer("), "a press is told as done before its copy ended:\n{follow}");

    let tell = function_body(desk, "tellCopies");
    assert!(tell.contains("const ok = rows.filter((r) => r.ingested);"), "a copy with no move counts as done");
    assert!(tell.contains("if (ok.length < pressed) words = tn('desk.dalet.done_some', ok.length, { total: pressed });"), "a part is told as all:\n{tell}");
    assert!(tell.contains("if (rest.length) copyError(rest.map((r) => ({ id: r.id, name: r.name, why: why(r) })));"), "a failed file is not named with its reason:\n{tell}");
    for key in ["desk.dalet.done_some.one", "desk.dalet.done_some.other"] {
        assert!(words[key].starts_with("Ολοκληρώθηκ") && words[key].contains(" μόνο ") && words[key].contains("από τα {total} βίντεο"), "`{key}` reads as a full success: {}", words[key]);
    }
    // P27.3: the fact comes first, as a narrow card cuts the line; one video under the name Dalet got.
    for (key, text) in [
        ("desk.dalet.done.one", "Στο Dalet: {name}. Το αρχικό μετακινήθηκε στο Ingested."),
        ("desk.dalet.done.other", "Στο Dalet: {n} βίντεο. Τα αρχικά μετακινήθηκαν στο Ingested."),
        ("desk.dalet.done_as", "Στο Dalet ως {as}. Το αρχικό μετακινήθηκε στο Ingested."),
    ] {
        assert_eq!(words.get(key).map(String::as_str), Some(text), "`{key}`");
    }
    let renamed = tell.find("if (ok.length === 1 && as && as !== ok[0].asked) words = t('desk.dalet.done_as', { as });").expect("a copy with another name is told under the old one");
    assert!(renamed < tell.find("if (ok.length < pressed)").unwrap(), "a part with another name is told as all");
    // P27.3: a press takes away the red messages of its own videos, before it can show new ones; no other.
    let clear = follow.find("clearCopyErrors(jobs);").expect("an old red message stays");
    assert!(clear < follow.find("copyError(").expect("a refusal is not kept by its videos"), "a press takes away its own message");
    assert!(!follow.contains("toast(stale.message") && follow.contains("told.some((j) => j.code)) copyError(lines)"), "a refusal's message has no videos:\n{follow}");
    assert!(function_body(&assets["static/toast.js"], "clearError").contains("if (node && node.isConnected) drop(node);"), "a message that goes drops the focus");
    // P27.3: «Άκυρο» gives the focus back, by its address: the list was drawn again behind the question.
    assert!(follow.contains("if (refocus) refocus();\n    return;"), "the focus is lost after the question:\n{follow}");
    assert!(function_body(desk, "copyJob").find("focusAddress(").expect("no address") < function_body(desk, "copyJob").find("startCopy(").unwrap());
    let mail = function_body(inbox, "ingestMail");
    assert!(mail.find("const addr = actedFocus;").expect("no address") < mail.find("await api(").unwrap(), "the address may be another act's by then");
    assert!(mail.contains("refocus: () => restoreFocus(listHost(), addr)"), "{mail}");
    // P27.3: a video on its way to Dalet is not counted among the delivered ones too.
    let status = function_body(inbox, "rowStatus");
    assert!(status.contains("for (const j of js) if (tone(j) in c && !isCopying(j)) c[tone(j)] += 1;") && status.contains("const other = c.ok - ready;"), "{status}");

    // The watcher: first at 700 ms, then every 2 s, one question at a time, on through a lost answer.
    let ask = function_body(desk, "askCopies");
    assert!(desk.contains("const COPY_FIRST_MS = 700;") && desk.contains("const COPY_POLL_MS = 2000;") && desk.contains("const COPY_ASK_MAX = 200;"));
    assert!(ask.contains("`/api/jobs/ingest-state?ids=${") && ask.contains("} catch { told = null;") && !ask.contains("toast("), "{ask}");
    assert!(ask.contains("if (copyPresses.length) copyTimer = setTimeout(askCopies, COPY_POLL_MS);"), "the watcher does not go on, or never stops:\n{ask}");
    assert!(function_body(desk, "watchCopies").contains("if (copyAsking) return;\n  clearTimeout(copyTimer);"), "two questions at once");
    assert_eq!(desk.matches("setTimeout(askCopies").count(), 2, "a second watcher");
    let settle = function_body(desk, "settleCopies");
    assert!(settle.contains("row.state === 'running') continue;") && settle.contains("copyPresses.filter((p) => !p.left.size)"), "a press is told before all of its copies ended:\n{settle}");

    // A second copy: asked first, for one video or for a mail, and never as a red button.
    let asked = follow.find("await confirmDialog({").expect("a second copy is not asked");
    assert!(asked < follow.find("startCopy(j.id, true)").expect("no second copy"), "a second copy goes before the question");
    assert!(!follow.contains("danger"), "the question is red");
    assert!(follow.contains("j.code === 'ALREADY_COPIED' || j.code === 'CHECK_DALET'"));
    assert_eq!(words["desk.dalet.again.title"], "Νέα αντιγραφή στο Dalet;");
    assert_eq!(words["desk.dalet.again.button"], "Αντιγραφή ξανά");
    assert!(words["desk.dalet.again.look"].contains("δεύτερο κλιπ"));
    // The refusal's `name` and `at` stand beside its error: api() keeps the whole answer.
    assert!(assets["static/app.js"].contains("response.status, payload);") && assets["static/app.js"].contains("this.body = body;"), "the refusal's name and time are lost");

    // The undo: the copy stays, and the words say so.
    assert!(function_body(desk, "uningestJob").contains("r.copied ? 'desk.dalet.undone' : 'desk.ingest.undone'"));
    assert!(function_body(inbox, "ingestMail").contains("kept ? tn('mail.dalet.kept', kept) : '',"));
    assert_eq!(words["desk.dalet.undone"], "Το {name} επέστρεψε στον φάκελό του. Το αντίγραφο έμεινε στον φάκελο του Dalet.");
    assert!(function_body(desk, "jobActions").contains("act === 'undo-ingest' && j.ingest_copy_state === 'done'") && words["card.note.undo_ingest_copied"].contains("Το αντίγραφο μένει"));
}

/// P27.1: the admin card stands right after the watchfolder's, says it is experimental, and is found
/// by the search (which reads the keywords of what is in a card, not the card's own). Save needs a
/// passing test of the path as typed, unless the switch goes off or alone changed. Every answer of a
/// folder probe has words in both languages; an unknown code shows the server's own.
/// Negative control: one `admin.probe.…` line removed from a dictionary → fails.
#[test]
fn the_dalet_copy_card_tests_its_folder_and_has_words_for_every_answer() {
    let assets = all_assets();
    let html = &assets["admin.html"];
    let settings = &assets["static/admin-settings.js"];
    let at = |id: &str| html.find(&format!("id=\"{id}\"")).unwrap_or_else(|| panic!("no {id}"));
    assert!(at("wf-result") < at("ingest-copy") && at("ingest-copy") < at("test-mail-tenant"), "the card is not right after the watchfolder's");
    let card = html.split("id=\"ingest-copy\"").nth(1).and_then(|s| s.split("</section>").next()).unwrap();
    assert!(card.contains("<span class=\"badge\" data-t=\"admin.dalet.experimental\"></span>"), "the card does not say it is experimental");
    let title = card.lines().find(|l| l.contains("data-t=\"admin.dalet.title\"")).expect("a title");
    for word in ["dalet", "ingest", "watchfolder", "πειραματικό"] {
        assert!(title.contains("data-keywords=") && title.contains(word), "the search does not find the card by {word}");
    }
    assert!(card.contains("id=\"dalet-save\" disabled"), "Save is open before anything changed");

    let savable = function_body(settings, "daletSavable");
    for needle in [
        "const goesOff = daletSaved.enabled && !on;",
        "const switchOnly = !!daletSaved.path && path === daletSaved.path && on !== daletSaved.enabled;",
        "disabled = !(daletTested !== null && daletTested === path) && !goesOff && !switchOnly;",
    ] {
        assert!(savable.contains(needle), "Save lacks {needle}:\n{savable}");
    }
    assert!(settings.contains("api('/api/admin/settings/ingest-copy/test', { method: 'POST', body: { path } })"));
    assert!(settings.contains("api('/api/admin/settings/ingest-copy', { method: 'POST', body: { enabled, path } })"));
    assert_eq!(settings.matches("if (mine !== daletAsked) return;").count(), 2, "an older test's answer covers a newer path");
    // P27.2: in admin-common.js, for the wizard too.
    let probe = function_body(&assets["static/admin-common.js"], "probeText");
    assert!(probe.contains("if (!r.code || !has(key)) return r.message"), "an unknown code hides the server's message:\n{probe}");

    for dict in ["static/admin-text.el.js", "static/admin-text.en.js"] {
        let words = dictionary(&assets, dict);
        let answers: [(&str, &[&str]); 16] = [
            ("OK", &[]),
            ("EMPTY", &[]),
            ("RELATIVE", &[]),
            ("MAPPED_DRIVE", &["letter"]),
            ("MAPPED_DRIVE.full", &["letter", "share", "full"]),
            ("NO_DRIVE", &["letter"]),
            ("NO_FOLDER", &["path"]),
            ("NOT_FOLDER", &["path"]),
            ("DENIED", &["path", "account"]),
            ("DENIED_FOLDERS", &["path", "account"]),
            ("TIMEOUT", &["path", "secs"]),
            ("BUSY", &[]),
            ("OVERLAP_DELIVERY", &["path", "other"]),
            ("OVERLAP_ARCHIVE", &["path", "other"]),
            ("OVERLAP_TEMP", &["path", "other"]),
            ("OTHER", &["detail"]),
        ];
        for (code, params) in answers {
            let text = words.get(&format!("admin.probe.{code}")).unwrap_or_else(|| panic!("{dict} has no words for {code}"));
            for p in params {
                assert!(text.contains(&format!("{{{p}}}")), "{dict}: {code} does not say {p}: {text}");
            }
        }
    }
}

/// P27.2, what the browser test (`player_browser_tests.rs`, `desk_page/checks.js`) cannot reach: the
/// opened mail's offer card shows the end of its address; the mail's own acts tell the alarm how many
/// videos they bring back, by the server's word and only once it answered; the day is known before the
/// alarm looks; the wizard says a folder probe's answer in the page's language.
/// Negative controls: `shortUrl` back in `offerCard` → fails; `expectOwn` before the unarchive → fails.
#[test]
fn a_mails_own_undo_and_the_wizards_probe_are_wired() {
    let assets = all_assets();
    let inbox = module_code(&assets, "inbox.js");
    let offer = function_body(&inbox, "offerCard");
    assert!(offer.contains("title: o.url }, offerUrl(o.url))") && !offer.contains("shortUrl("), "two offers of one site look the same:\n{offer}");

    let archive = function_body(&inbox, "archiveMail");
    let at = |body: &str, needle: &str| body.find(needle).unwrap_or_else(|| panic!("no {needle}:\n{body}"));
    assert!(at(archive, "const waited = waitingNow();") < at(archive, "await api('/api/mails/archive'"), "the number before the act is read after it");
    assert!(at(archive, "await unarchiveWhenStopped(key);") < at(archive, "expectOwn(waitsToday(broughtBack(hidden, back)), waited);"), "expected before the server did it");
    let restore = function_body(&inbox, "unarchiveMail");
    assert!(at(restore, "const waited = waitingNow();") < at(restore, "await api('/api/mails/unarchive'"));
    assert!(at(restore, "await api('/api/mails/unarchive'") < at(restore, "expectOwn(n, waited + n);"), "expected before the server did it");
    assert!(inbox.contains("jobs.filter((j) => (answer?.restored || []).includes(j.id))"), "a video the server did not bring back is expected");
    let status = module_code(&assets, "mcr.js");
    assert!(function_body(&status, "loadStatusOnce").contains("setToday(data.queue);\n  watchStatus(data);"), "the day is not known to the alarm's allowance");

    let wizard = module_code(&assets, "wizard.js");
    let step = wizard.split("    watchfolder() {").nth(1).and_then(|s| s.split("\n    },\n").next()).expect("the watchfolder step");
    assert!(step.contains("result.textContent = S.watch.answer ? probeText(S.watch.answer) : '';") && step.matches("probeError(err)").count() == 2, "the wizard answers in the server's English:\n{step}");
    assert!(!step.contains("r.message") && step.contains("advice.hidden = !/^DENIED/.test((S.watch.answer && S.watch.answer.code) || '');"), "the advice still looks for English words");
    // A pass is for the path that was asked about, not for one typed meanwhile.
    assert!(step.contains("body: { path: text }") && step.contains("S.watch = text === path.value ?"), "a passing test is credited to another path:\n{step}");
}

/// P28.3: approving puts the file into the delivery folder; taking it into Dalet is another step. No
/// word of an approval promises Dalet, and every reason the server gives for asking has its line.
/// Negative control: `approval.approve` back to «Έγκριση → Dalet», or a `why` line removed → fails.
#[test]
fn no_word_of_an_approval_promises_dalet() {
    let assets = all_assets();
    let words = desk_dictionary(&assets);
    for (key, text) in &words {
        let approval = key.starts_with("approval.") || key.starts_with("notify.held.") || key.starts_with("desk.auto.") || key.starts_with("desk.wrong.player.");
        if approval || ["board.held", "keys.approve", "mail.job.to_review", "desk.wrong.auto.body2", "desk.wrong.auto.done"].contains(&key.as_str()) {
            assert!(!text.contains("Dalet"), "`{key}` promises Dalet: {text}");
        }
    }
    let approval = assets.get("static/approval.js").expect("approval.js shipped");
    for why in ["no_sound", "short", "picture_only", "no_id", "several_players", "rejected_before", "recipe", "llm", "wrong_before"] {
        let line = words.get(&format!("approval.why.{why}")).unwrap_or_else(|| panic!("no line for the reason {why}"));
        assert!(!line.is_empty() && approval.contains(&format!("'{why}'")), "approval.js does not know the reason {why}");
    }
    // One approve and one reject on the desk: the mail's card has approval.js's own.
    assert_eq!(assets.values().map(|s| s.matches("/approve`").count()).sum::<usize>(), 1, "a second approve request");
    assert_eq!(assets.values().map(|s| s.matches("/reject`").count()).sum::<usize>(), 1, "a second reject request");
}
