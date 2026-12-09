//! `omni-ingest tray` (P18.1, owner 2026-12-09): an icon in the notification
//! area that shows the state of `OmniIngestService` and lets the signed-in
//! user start, stop and restart it, with no UAC prompt (the installer gives
//! Interactive Users exactly those rights, `omni_service::tray_control`).
//!
//! It never starts the daemon, needs no administrator rights, writes no file
//! and logs nothing: the service's log is never opened. One icon per user
//! session (`Local\OmniIngestTray`); Setup closes every icon before it
//! replaces or removes the program (`omni_service::tray_quit`).
//!
//! This file holds the decisions (pure, tested): what a service state looks
//! like, which menu items it enables, the panel's address, the error text,
//! the icon's pixels. The window, the icon and the menu are in `tray/win.rs`.

use anyhow::Result;
use omni_core::config::AppConfig;
use omni_core::paths::AppPaths;

#[cfg(windows)]
mod win;

/// The service as the icon shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceView {
    Running,
    Stopped,
    StartPending,
    StopPending,
    NotInstalled,
    /// Paused, or a state that could not be read.
    Unknown,
}

impl ServiceView {
    pub(crate) const ALL: [ServiceView; 6] = [
        ServiceView::Running,
        ServiceView::Stopped,
        ServiceView::StartPending,
        ServiceView::StopPending,
        ServiceView::NotInstalled,
        ServiceView::Unknown,
    ];

    /// For a window message and back.
    pub(crate) fn code(self) -> usize {
        Self::ALL.iter().position(|v| *v == self).unwrap_or(5)
    }

    pub(crate) fn from_code(code: usize) -> ServiceView {
        Self::ALL.get(code).copied().unwrap_or(ServiceView::Unknown)
    }
}

/// The colour of the icon's circle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Colour {
    Green,
    Grey,
    Amber,
}

impl Colour {
    pub(crate) const ALL: [Colour; 3] = [Colour::Green, Colour::Grey, Colour::Amber];

    fn rgb(self) -> (u8, u8, u8) {
        match self {
            Colour::Green => (0x2E, 0xA0, 0x43),
            Colour::Grey => (0x8A, 0x8A, 0x8A),
            Colour::Amber => (0xF0, 0xA0, 0x20),
        }
    }
}

/// What the icon shows and which service commands its menu offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Look {
    pub(crate) tooltip: &'static str,
    pub(crate) colour: Colour,
    pub(crate) can_start: bool,
    pub(crate) can_stop: bool,
    pub(crate) can_restart: bool,
    /// «Κλείσιμο εικονιδίου»: not while a command of this icon runs.
    pub(crate) can_close: bool,
}

/// The look of `view`. `busy`: a start, stop or restart from this icon is
/// still running, so no second command is offered.
pub(crate) fn look(view: ServiceView, busy: bool) -> Look {
    let (tooltip, colour) = match view {
        ServiceView::Running => ("OmniIngest: σε λειτουργία", Colour::Green),
        ServiceView::Stopped => ("OmniIngest: σταματημένη", Colour::Grey),
        ServiceView::StartPending => ("OmniIngest: ξεκινά…", Colour::Amber),
        ServiceView::StopPending => ("OmniIngest: σταματά…", Colour::Amber),
        ServiceView::NotInstalled => ("OmniIngest: δεν είναι εγκατεστημένη", Colour::Grey),
        ServiceView::Unknown => ("OmniIngest: άγνωστη κατάσταση", Colour::Amber),
    };
    let free = !busy;
    Look {
        tooltip,
        colour,
        can_start: free && view == ServiceView::Stopped,
        can_stop: free && view == ServiceView::Running,
        can_restart: free && view == ServiceView::Running,
        can_close: free,
    }
}

/// ERROR_ACCESS_DENIED.
const ACCESS_DENIED: i32 = 5;
/// ERROR_SERVICE_DOES_NOT_EXIST.
const NOT_INSTALLED: i32 = 1060;

/// The Windows error code under `e`, if any.
pub(crate) fn os_error(e: &anyhow::Error) -> Option<i32> {
    if let Some(code) = e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()).and_then(|io| io.raw_os_error()) {
        return Some(code);
    }
    // A failure the service crate reports as text keeps "(os error N)".
    let text = format!("{e:#}");
    let at = text.find("(os error ")? + "(os error ".len();
    text[at..].split(')').next()?.trim().parse().ok()
}

/// The view of what `omni_service::query_service_status` answered.
pub(crate) fn view_of(status: &Result<String>) -> ServiceView {
    match status {
        Ok(s) => match s.as_str() {
            "RUNNING" => ServiceView::Running,
            "STOPPED" => ServiceView::Stopped,
            "START_PENDING" | "CONTINUE_PENDING" => ServiceView::StartPending,
            "STOP_PENDING" => ServiceView::StopPending,
            _ => ServiceView::Unknown,
        },
        Err(e) if os_error(e) == Some(NOT_INSTALLED) => ServiceView::NotInstalled,
        Err(_) => ServiceView::Unknown,
    }
}

/// A command of the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Start,
    Stop,
    Restart,
}

impl Command {
    fn label(self) -> &'static str {
        match self {
            Command::Start => MENU_START,
            Command::Stop => MENU_STOP,
            Command::Restart => MENU_RESTART,
        }
    }
}

pub(crate) const MENU_OPEN_MCR: &str = "Άνοιγμα MCR";
pub(crate) const MENU_OPEN_ADMIN: &str = "Άνοιγμα Admin";
pub(crate) const MENU_START: &str = "Εκκίνηση υπηρεσίας";
pub(crate) const MENU_STOP: &str = "Διακοπή υπηρεσίας";
pub(crate) const MENU_RESTART: &str = "Επανεκκίνηση υπηρεσίας";
pub(crate) const MENU_CLOSE: &str = "Κλείσιμο εικονιδίου";

/// What «Διακοπή υπηρεσίας» asks first.
pub(crate) const CONFIRM_STOP: &str =
    "Η λήψη και η παράδοση βίντεο θα σταματήσουν μέχρι να ξεκινήσει ξανά η υπηρεσία. Συνέχεια;";

/// The text of a failed command: what failed, Windows' own words, and for
/// "access denied" where the permission comes from.
pub(crate) fn failure_text(command: Command, e: &anyhow::Error) -> String {
    let detail = e
        .chain()
        .find_map(|c| c.downcast_ref::<std::io::Error>())
        .map(|io| io.to_string())
        .unwrap_or_else(|| format!("{e:#}"));
    let mut text = format!("«{}»: δεν έγινε.\n\n{detail}", command.label());
    if os_error(e) == Some(ACCESS_DENIED) {
        text.push_str(
            "\n\nΟ λογαριασμός σας δεν έχει την άδεια να ξεκινά και να σταματά την υπηρεσία. \
             Την άδεια αυτή τη δίνει το πρόγραμμα εγκατάστασης (Setup) του OmniIngest: \
             εκτελέστε ξανά το Setup.",
        );
    }
    text
}

/// Run `command` against the service, blocking: never on the window's thread.
///
/// A restart is done here, start included: stop, wait for the stop as long
/// as the panel's restart does (`RESTART_SELF_WAIT`, 3 minutes: the daemon's
/// stop waits for deliveries), start. Not the panel's `service restart-self`
/// helper: run as a signed-in user it fails on the install's folders and
/// would open the daemon's log. The tray keeps running until the command's
/// thread is done ([`CommandSlot`]), even when its icon was closed.
pub(crate) fn run_command(command: Command) -> Result<()> {
    match command {
        Command::Start => omni_service::start_service(),
        Command::Stop => omni_service::stop_service(),
        Command::Restart => restart(&mut omni_service::stop_service, &mut || {
            omni_service::start_service_after_stop(super::RESTART_SELF_WAIT)
        }),
    }
}

/// The restart's order: the stop, then (only when it was accepted) the wait
/// and the start, both in this process.
pub(crate) fn restart(
    stop: &mut dyn FnMut() -> Result<()>,
    start_after_stop: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    stop()?;
    start_after_stop()
}

/// The thread of the icon's last command. [`CommandSlot::finish`] waits for
/// it: the process never ends between a restart's stop and its start.
#[derive(Default)]
pub(crate) struct CommandSlot {
    worker: Option<std::thread::JoinHandle<()>>,
}

impl CommandSlot {
    /// Run `work` on its own thread. A previous one is finished first (a
    /// second command is only offered once the first has answered).
    pub(crate) fn start(&mut self, work: impl FnOnce() + Send + 'static) {
        self.finish();
        self.worker = Some(std::thread::spawn(work));
    }

    /// Wait until the last command is done.
    pub(crate) fn finish(&mut self) {
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// The address of a panel page (`mcr`, `admin`) of this installation, from
/// its config.json as the daemon reads it: the port, `https` with TLS on, and
/// the host the daemon listens on, loopback for "every address".
pub(crate) fn panel_url(config: &AppConfig, page: &str) -> String {
    let scheme = if config.tls.is_enabled() { "https" } else { "http" };
    let host = config.web_host.trim();
    let host = match host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_ipv6() && (ip.is_unspecified() || ip.is_loopback()) => "[::1]".to_string(),
        Ok(ip) if ip.is_unspecified() || ip.is_loopback() => "127.0.0.1".to_string(),
        Ok(std::net::IpAddr::V6(ip)) => format!("[{ip}]"),
        Ok(ip) => ip.to_string(),
        Err(_) if host.is_empty() || host.eq_ignore_ascii_case("localhost") => "127.0.0.1".to_string(),
        Err(_) => host.to_string(),
    };
    format!("{scheme}://{host}:{}/{page}", config.web_port)
}

/// The icon's pixels, `size` × `size`, top row first, as 0xAARRGGBB: a filled
/// circle of `colour` with a soft edge, transparent around it.
pub(crate) fn circle_pixels(size: usize, colour: Colour) -> Vec<u32> {
    let (r, g, b) = colour.rgb();
    let centre = (size as f32 - 1.0) / 2.0;
    let radius = size as f32 / 2.0 - 0.5;
    let mut out = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 - centre).powi(2) + (y as f32 - centre).powi(2)).sqrt();
            let alpha = (radius + 0.5 - d).clamp(0.0, 1.0);
            let a = (alpha * 255.0).round() as u32;
            out.push(if a == 0 { 0 } else { (a << 24) | ((r as u32) << 16) | ((g as u32) << 8) | b as u32 });
        }
    }
    out
}

/// The installation's config.json, parsed as the daemon parses it, only
/// read: missing or unreadable gives the defaults, in memory. The tray never
/// writes (`AppConfig::load_from_file` writes defaults when the file is missing).
pub(crate) fn read_config(path: &std::path::Path) -> AppConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| omni_core::config_v2::parse(&text, path).ok())
        .unwrap_or_default()
}

/// `omni-ingest tray`: the icon until it is closed, Setup asks it to close,
/// or another icon already runs in this session (then at once).
pub(crate) fn run(paths: &AppPaths) -> Result<()> {
    let config = read_config(&paths.config);
    let mcr = panel_url(&config, "mcr");
    let admin = panel_url(&config, "admin");
    #[cfg(windows)]
    return win::run(mcr, admin);
    #[cfg(not(windows))]
    {
        let _ = (mcr, admin);
        anyhow::bail!("the tray icon runs on Windows only")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_its_tooltip_colour_and_menu() {
        use ServiceView::*;
        let want = [
            (Running, "OmniIngest: σε λειτουργία", Colour::Green, (false, true, true)),
            (Stopped, "OmniIngest: σταματημένη", Colour::Grey, (true, false, false)),
            (StartPending, "OmniIngest: ξεκινά…", Colour::Amber, (false, false, false)),
            (StopPending, "OmniIngest: σταματά…", Colour::Amber, (false, false, false)),
            (NotInstalled, "OmniIngest: δεν είναι εγκατεστημένη", Colour::Grey, (false, false, false)),
            (Unknown, "OmniIngest: άγνωστη κατάσταση", Colour::Amber, (false, false, false)),
        ];
        assert_eq!(want.len(), ServiceView::ALL.len());
        for (view, tooltip, colour, (start, stop, restart)) in want {
            let l = look(view, false);
            assert_eq!((l.tooltip, l.colour), (tooltip, colour), "{view:?}");
            assert_eq!((l.can_start, l.can_stop, l.can_restart), (start, stop, restart), "{view:?}");
            // A command still running offers no second one; the look stays.
            let busy = look(view, true);
            assert_eq!((busy.can_start, busy.can_stop, busy.can_restart), (false, false, false), "{view:?} busy");
            // The icon cannot be closed under a running command; otherwise it can.
            assert!(l.can_close && !busy.can_close, "{view:?}");
            assert_eq!((busy.tooltip, busy.colour), (tooltip, colour));
            assert_eq!(ServiceView::from_code(view.code()), view);
            assert!(l.tooltip.chars().count() < 128, "the tooltip fits szTip");
        }
    }

    #[test]
    fn the_service_s_answer_is_read_as_its_state() {
        let ok = |s: &str| view_of(&Ok(s.to_string()));
        assert_eq!(ok("RUNNING"), ServiceView::Running);
        assert_eq!(ok("STOPPED"), ServiceView::Stopped);
        assert_eq!(ok("START_PENDING"), ServiceView::StartPending);
        assert_eq!(ok("STOP_PENDING"), ServiceView::StopPending);
        assert_eq!(ok("PAUSED"), ServiceView::Unknown);
        let os = |code: i32| -> Result<String> {
            Err(anyhow::Error::new(std::io::Error::from_raw_os_error(code)).context("Failed opening service for status query"))
        };
        assert_eq!(view_of(&os(1060)), ServiceView::NotInstalled);
        assert_eq!(view_of(&os(5)), ServiceView::Unknown);
    }

    #[test]
    fn access_denied_says_that_setup_gives_the_permission() {
        let denied = anyhow::Error::new(std::io::Error::from_raw_os_error(5)).context("Failed stopping service");
        let text = failure_text(Command::Stop, &denied);
        assert!(text.starts_with("«Διακοπή υπηρεσίας»: δεν έγινε."), "{text}");
        assert!(text.contains("(os error 5)"), "Windows' own text: {text}");
        assert!(text.contains("Setup") && text.contains("ξανά"), "{text}");
        // The restart's start reports its error as text: still recognised.
        let as_text = anyhow::anyhow!("Failed starting the service again (IO error in winapi call: Access is denied. (os error 5))");
        assert_eq!(os_error(&as_text), Some(5));
        assert!(failure_text(Command::Restart, &as_text).contains("Setup"));
        // Any other failure has no Setup hint.
        let other = anyhow::Error::new(std::io::Error::from_raw_os_error(1053));
        assert!(!failure_text(Command::Start, &other).contains("Setup"));
    }

    #[test]
    fn the_panel_address_follows_the_installation_s_config() {
        let mut c = AppConfig::default();
        c.web_port = 8080;
        c.web_host = "0.0.0.0".into();
        assert_eq!(panel_url(&c, "mcr"), "http://127.0.0.1:8080/mcr");
        assert_eq!(panel_url(&c, "admin"), "http://127.0.0.1:8080/admin");
        c.web_port = 8443;
        c.tls.cert_path = Some("data/panel.pfx".into());
        assert_eq!(panel_url(&c, "mcr"), "https://127.0.0.1:8443/mcr");
        for (host, want) in [
            ("127.0.0.1", "127.0.0.1"),
            ("", "127.0.0.1"),
            ("localhost", "127.0.0.1"),
            ("::", "[::1]"),
            ("::1", "[::1]"),
            ("192.168.10.5", "192.168.10.5"),
            ("fe80::1", "[fe80::1]"),
        ] {
            c.web_host = host.into();
            assert_eq!(panel_url(&c, "mcr"), format!("https://{want}:8443/mcr"), "{host:?}");
        }
    }

    /// A restart's start happens in this process, after an accepted stop;
    /// a refused stop starts nothing.
    #[test]
    fn a_restart_stops_then_starts_in_process() {
        let steps = std::cell::RefCell::new(Vec::new());
        let step = |name: &'static str| {
            steps.borrow_mut().push(name);
            Ok(())
        };
        let r = restart(&mut || step("stop"), &mut || step("start"));
        assert!(r.is_ok());
        assert_eq!(*steps.borrow(), ["stop", "start"]);
        steps.borrow_mut().clear();
        let r = restart(&mut || anyhow::bail!("access denied (test)"), &mut || step("start"));
        assert_eq!(r.unwrap_err().to_string(), "access denied (test)");
        assert!(steps.borrow().is_empty(), "no start after a refused stop");
    }

    /// The window destroyed while a command runs (Close, Setup's quit
    /// signal): the process waits for the command before it ends, so a
    /// restart is never left between its stop and its start.
    #[test]
    fn a_command_running_when_the_icon_closes_is_finished_first() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let mut slot = CommandSlot::default();
        let d = done.clone();
        slot.start(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            d.store(true, Ordering::SeqCst);
        });
        // What `win::run` does after the message loop ends.
        slot.finish();
        assert!(done.load(Ordering::SeqCst), "the process would end with the command cut off");
    }

    /// The tray only reads config.json: a missing one is never created.
    #[test]
    fn a_missing_config_is_read_as_the_defaults_and_never_written() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("config.json");
        let c = read_config(&path);
        assert_eq!(c.web_port, AppConfig::default().web_port);
        assert!(!path.exists(), "the tray wrote config.json");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0, "nothing at all was written");
        // A present one is read.
        let mut on_disk = AppConfig::default();
        on_disk.web_port = 9123;
        std::fs::write(&path, serde_json::to_string(&on_disk).unwrap()).unwrap();
        assert_eq!(read_config(&path).web_port, 9123);
    }

    #[test]
    fn the_icon_is_a_filled_circle_of_its_colour() {
        for colour in Colour::ALL {
            let px = circle_pixels(16, colour);
            assert_eq!(px.len(), 256);
            let (r, g, b) = colour.rgb();
            let rgb = ((r as u32) << 16) | ((g as u32) << 8) | b as u32;
            assert_eq!(px[8 * 16 + 8], 0xFF00_0000 | rgb, "the middle is opaque {colour:?}");
            assert_eq!(px[0], 0, "a corner is transparent");
            assert_eq!(px[15 * 16 + 15], 0);
        }
        assert_ne!(circle_pixels(16, Colour::Green), circle_pixels(16, Colour::Grey));
    }
}
