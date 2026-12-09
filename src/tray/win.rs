//! The tray icon's window, icon and menu (P18.1). A hidden top-level window
//! (a message-only window never hears `TaskbarCreated`), a notification-area
//! icon drawn at run time, and a menu. The window's thread never blocks: the
//! service is read by a poll thread and commanded by a worker thread, both
//! of which post their answer back to the window.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WAIT_OBJECT_0,
    WPARAM,
};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, OpenEventW, WaitForSingleObject, SYNCHRONIZATION_SYNCHRONIZE};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, KillTimer, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, TrackPopupMenu,
    TranslateMessage, HICON, ICONINFO, IDYES, MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_YESNO, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MSG, SM_CXSMICON, SW_SHOWNORMAL, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE,
    WM_APP, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
};

use super::{failure_text, look, run_command, view_of, Colour, Command, CommandSlot, ServiceView, CONFIRM_STOP};

/// The icon's mouse messages.
const WM_TRAY: u32 = WM_APP + 1;
/// The poll thread's answer: `wparam` is a [`ServiceView::code`].
const WM_STATUS: u32 = WM_APP + 2;
/// A command finished: `lparam` is a `Box<Option<String>>` (the error text).
const WM_DONE: u32 = WM_APP + 3;

/// The quit-signal check (Setup at work).
const TIMER_QUIT: usize = 1;
/// How often the service is read and the quit signal looked for.
const TICK: Duration = Duration::from_secs(3);

const ID_MCR: usize = 1;
const ID_ADMIN: usize = 2;
const ID_START: usize = 3;
const ID_STOP: usize = 4;
const ID_RESTART: usize = 5;
const ID_CLOSE: usize = 6;

const CLASS: PCWSTR = w!("OmniIngestTrayWindow");
const ICON_ID: u32 = 1;

/// The state the window procedure works on. Never borrowed across a call
/// that runs a message loop (a menu, a message box).
struct Tray {
    view: ServiceView,
    busy: bool,
    /// Green, grey, amber ([`Colour::ALL`] order).
    icons: [HICON; 3],
    mcr: String,
    admin: String,
    taskbar_created: u32,
    /// Tells the poll thread to stop.
    stop_poll: Arc<AtomicBool>,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    /// The last command's worker thread, finished before the process ends.
    static COMMAND: RefCell<CommandSlot> = RefCell::new(CommandSlot::default());
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Whether Setup has set the trays' quit signal.
fn quit_signalled() -> bool {
    let name = wide(omni_service::tray_quit::TRAY_QUIT_EVENT);
    // SAFETY: the handle is closed at once; the name outlives the call.
    unsafe {
        match OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) {
            Ok(h) => {
                let set = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(h);
                set
            }
            Err(_) => false,
        }
    }
}

/// A `size` × `size` icon of a filled circle of `colour`.
pub(super) fn make_icon(colour: Colour) -> Result<HICON> {
    // SAFETY: the bitmaps are made from buffers that outlive the calls and
    // are deleted once the icon holds its own copy.
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON).clamp(16, 64);
        let pixels = super::circle_pixels(size as usize, colour);
        let mask_row = (size as usize).div_ceil(16) * 2;
        let mask_bits = vec![0u8; mask_row * size as usize];
        let colour_bm = CreateBitmap(size, size, 1, 32, Some(pixels.as_ptr().cast()));
        let mask_bm = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast()));
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask_bm, hbmColor: colour_bm };
        let icon = CreateIconIndirect(&info);
        let _ = DeleteObject(colour_bm);
        let _ = DeleteObject(mask_bm);
        icon.context("Drawing the tray icon")
    }
}

fn notify_data(hwnd: HWND, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    for (slot, c) in data.szTip.iter_mut().zip(tooltip.encode_utf16().take(127)) {
        *slot = c;
    }
    data
}

/// Put the icon in the notification area; whether the shell took it.
pub(super) fn add_icon(hwnd: HWND, icon: HICON, tooltip: &str) -> bool {
    // SAFETY: the data lives for the call.
    unsafe { Shell_NotifyIconW(NIM_ADD, &notify_data(hwnd, icon, tooltip)).as_bool() }
}

fn modify_icon(hwnd: HWND, icon: HICON, tooltip: &str) {
    // SAFETY: the data lives for the call.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &notify_data(hwnd, icon, tooltip));
    }
}

pub(super) fn delete_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: ICON_ID, ..Default::default() };
    // SAFETY: the data lives for the call.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

/// The hidden window that receives the icon's messages.
pub(super) fn create_window() -> Result<HWND> {
    // SAFETY: the class and window use this module's procedure and static names.
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(PCWSTR::null()).context("Finding this program's module")?.into();
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance, lpszClassName: CLASS, ..Default::default() };
        // 0 also when the class is already registered (a second window in a test): CreateWindow says.
        let _ = RegisterClassW(&class);
        CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!("OmniIngest"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, instance, None)
            .context("Creating the tray icon's window")
    }
}

fn post(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> bool {
    // SAFETY: posting to a window that may be gone only fails.
    unsafe { PostMessageW(HWND(hwnd as *mut _), msg, WPARAM(wparam), LPARAM(lparam)).is_ok() }
}

/// Read the service now and every [`TICK`], until told to stop or the window is gone.
fn start_poll(hwnd: HWND, stop: Arc<AtomicBool>) {
    let hwnd = hwnd.0 as isize;
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let view = view_of(&omni_service::query_service_status());
            if !post(hwnd, WM_STATUS, view.code(), 0) {
                return;
            }
            std::thread::sleep(TICK);
        }
    });
}

/// Run `command` on a worker thread; the window hears the result. The thread
/// is joined before the process ends ([`run`]), so a window closed meanwhile
/// (Setup's quit signal) never cuts a command off half-way.
fn start_command(hwnd: HWND, command: Command) {
    let hwnd = hwnd.0 as isize;
    COMMAND.with(|c| {
        c.borrow_mut().start(move || {
            let error = run_command(command).err().map(|e| failure_text(command, &e));
            let boxed = Box::into_raw(Box::new(error));
            if !post(hwnd, WM_DONE, 0, boxed as isize) {
                // SAFETY: not posted, so still ours.
                drop(unsafe { Box::from_raw(boxed) });
            }
        })
    });
}

/// Show the current look: icon and tooltip.
fn refresh(hwnd: HWND) {
    let shown = TRAY.with(|t| {
        t.try_borrow().ok().and_then(|t| {
            t.as_ref().map(|t| {
                let l = look(t.view, t.busy);
                let i = Colour::ALL.iter().position(|c| *c == l.colour).unwrap_or(2);
                (t.icons[i], l.tooltip)
            })
        })
    });
    if let Some((icon, tooltip)) = shown {
        modify_icon(hwnd, icon, tooltip);
    }
}

fn message_box(hwnd: HWND, text: &str, style: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE) -> bool {
    let text = wide(text);
    // SAFETY: the strings live for the call.
    unsafe { MessageBoxW(hwnd, PCWSTR(text.as_ptr()), w!("OmniIngest"), style) == IDYES }
}

fn open(url: &str) {
    let url = wide(url);
    // SAFETY: the strings live for the call.
    unsafe {
        let _ = ShellExecuteW(None, w!("open"), PCWSTR(url.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// The menu, at the cursor; the chosen item's id (0 = none).
fn show_menu(hwnd: HWND) -> usize {
    let Some(l) = TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| look(t.view, t.busy)))) else {
        return 0;
    };
    let items: [(usize, &str, bool); 6] = [
        (ID_MCR, super::MENU_OPEN_MCR, true),
        (ID_ADMIN, super::MENU_OPEN_ADMIN, true),
        (ID_START, super::MENU_START, l.can_start),
        (ID_STOP, super::MENU_STOP, l.can_stop),
        (ID_RESTART, super::MENU_RESTART, l.can_restart),
        (ID_CLOSE, super::MENU_CLOSE, l.can_close),
    ];
    // SAFETY: the menu is destroyed here; the strings live for each call.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        for (id, text, enabled) in items {
            if id == ID_START || id == ID_CLOSE {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            let text = wide(text);
            let flags = if enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
            let _ = AppendMenuW(menu, flags, id, PCWSTR(text.as_ptr()));
        }
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // The menu closes when the user clicks elsewhere only if the window is in front.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, at.x, at.y, 0, hwnd, None);
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    }
}

fn set_busy(busy: bool) {
    TRAY.with(|t| {
        if let Ok(mut t) = t.try_borrow_mut() {
            if let Some(t) = t.as_mut() {
                t.busy = busy;
            }
        }
    });
}

fn on_menu(hwnd: HWND, id: usize) {
    let urls = TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| (t.mcr.clone(), t.admin.clone()))));
    let command = match id {
        ID_MCR => {
            if let Some((mcr, _)) = urls {
                open(&mcr);
            }
            return;
        }
        ID_ADMIN => {
            if let Some((_, admin)) = urls {
                open(&admin);
            }
            return;
        }
        ID_CLOSE => {
            // SAFETY: our own window; WM_DESTROY removes the icon.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
        ID_START => Command::Start,
        ID_STOP => Command::Stop,
        ID_RESTART => Command::Restart,
        _ => return,
    };
    if command == Command::Stop && !message_box(hwnd, CONFIRM_STOP, MB_YESNO | MB_ICONWARNING) {
        return;
    }
    set_busy(true);
    refresh(hwnd);
    start_command(hwnd, command);
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_created = TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| t.taskbar_created)));
    match msg {
        WM_TRAY => {
            let mouse = (lparam.0 & 0xFFFF) as u32;
            if mouse == WM_RBUTTONUP || mouse == WM_LBUTTONUP {
                let id = show_menu(hwnd);
                if id != 0 {
                    on_menu(hwnd, id);
                }
            }
            LRESULT(0)
        }
        WM_STATUS => {
            TRAY.with(|t| {
                if let Ok(mut t) = t.try_borrow_mut() {
                    if let Some(t) = t.as_mut() {
                        t.view = ServiceView::from_code(wparam.0);
                    }
                }
            });
            refresh(hwnd);
            LRESULT(0)
        }
        WM_DONE => {
            // SAFETY: posted by `start_command` with a box it gave up.
            let error = unsafe { Box::from_raw(lparam.0 as *mut Option<String>) };
            set_busy(false);
            refresh(hwnd);
            if let Some(text) = *error {
                message_box(hwnd, &text, MB_OK | MB_ICONERROR);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_QUIT => {
            if quit_signalled() {
                // SAFETY: our own window; WM_DESTROY removes the icon.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            delete_icon(hwnd);
            TRAY.with(|t| {
                if let Ok(t) = t.try_borrow() {
                    if let Some(t) = t.as_ref() {
                        t.stop_poll.store(true, Ordering::SeqCst);
                    }
                }
            });
            // SAFETY: our own timer and message loop.
            unsafe {
                let _ = KillTimer(hwnd, TIMER_QUIT);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        m if Some(m) == taskbar_created && m != 0 => {
            // Explorer restarted: the icon is put back.
            let shown = TRAY.with(|t| {
                t.try_borrow().ok().and_then(|t| {
                    t.as_ref().map(|t| {
                        let l = look(t.view, t.busy);
                        let i = Colour::ALL.iter().position(|c| *c == l.colour).unwrap_or(2);
                        (t.icons[i], l.tooltip)
                    })
                })
            });
            if let Some((icon, tooltip)) = shown {
                add_icon(hwnd, icon, tooltip);
            }
            LRESULT(0)
        }
        // SAFETY: the default procedure for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Close the console window Windows gave a sign-in start of this console
/// program; one started from a terminal keeps its terminal.
fn leave_own_console() {
    // SAFETY: plain calls on this process's console.
    unsafe {
        let mut list = [0u32; 4];
        if GetConsoleProcessList(&mut list) == 1 {
            let _ = FreeConsole();
        }
    }
}

/// The tray until it closes. `mcr` and `admin`: the panel's addresses.
pub(super) fn run(mcr: String, admin: String) -> Result<()> {
    leave_own_console();
    // One icon per session: a second one leaves at once. The handle is held
    // until this process ends.
    // SAFETY: a named mutex; the name is static.
    let _single: HANDLE = unsafe {
        let h = CreateMutexW(None, true, w!("Local\\OmniIngestTray")).context("Creating the tray's session mark")?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(h);
            return Ok(());
        }
        h
    };
    debug_assert_eq!(omni_service::tray_quit::TRAY_MUTEX, "Local\\OmniIngestTray");
    if quit_signalled() {
        return Ok(());
    }
    let mut icons = [HICON::default(); 3];
    for (slot, colour) in icons.iter_mut().zip(Colour::ALL) {
        *slot = make_icon(colour)?;
    }
    let hwnd = create_window()?;
    // SAFETY: a registered message's id; the name is static.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let stop_poll = Arc::new(AtomicBool::new(false));
    let view = ServiceView::Unknown;
    TRAY.with(|t| {
        *t.borrow_mut() = Some(Tray { view, busy: false, icons, mcr, admin, taskbar_created, stop_poll: stop_poll.clone() })
    });
    let first = look(view, false);
    // Explorer may not be up yet at sign-in: TaskbarCreated adds it then.
    add_icon(hwnd, icons[2], first.tooltip);
    // SAFETY: a timer on our own window.
    unsafe {
        SetTimer(hwnd, TIMER_QUIT, TICK.as_millis() as u32, None);
    }
    start_poll(hwnd, stop_poll);
    let mut msg = MSG::default();
    // SAFETY: the standard message loop of this thread.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    TRAY.with(|t| *t.borrow_mut() = None);
    // A command still running (the window was closed by Setup's quit signal)
    // finishes before the process ends: a restart is never left between its
    // stop and its start.
    COMMAND.with(|c| c.borrow_mut().finish());
    for icon in icons {
        // SAFETY: our own icons, no longer shown.
        unsafe {
            let _ = DestroyIcon(icon);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::StationsAndDesktops::{GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS};

    /// WSF_VISIBLE: the window station has a desktop someone can see.
    const WSF_VISIBLE: u32 = 1;

    fn interactive_desktop() -> bool {
        // SAFETY: a buffer of the size passed.
        unsafe {
            let Ok(station) = GetProcessWindowStation() else { return false };
            let mut flags = USEROBJECTFLAGS::default();
            GetUserObjectInformationW(
                HANDLE(station.0),
                UOI_FLAGS,
                Some(std::ptr::from_mut(&mut flags).cast()),
                std::mem::size_of::<USEROBJECTFLAGS>() as u32,
                None,
            )
            .is_ok()
                && flags.dwFlags & WSF_VISIBLE != 0
        }
    }

    /// The real window and icon come up and go (P18.1). Needs a desktop:
    /// skipped, with a warning, where there is none (a service, CI).
    #[test]
    fn the_tray_window_and_icon_come_up_and_go() {
        if !interactive_desktop() {
            eprintln!("warning: no interactive desktop; the tray smoke test is skipped");
            return;
        }
        let icons: Vec<HICON> = Colour::ALL.iter().map(|c| make_icon(*c).expect("icon")).collect();
        let hwnd = create_window().expect("window");
        let added = add_icon(hwnd, icons[0], "OmniIngest: test");
        if added {
            delete_icon(hwnd);
        } else {
            eprintln!("warning: the shell did not take the test icon (no Explorer?); the window was made");
        }
        // SAFETY: the window and icons made above.
        unsafe {
            DestroyWindow(hwnd).expect("destroy");
            for i in icons {
                DestroyIcon(i).expect("icon");
            }
        }
    }
}
