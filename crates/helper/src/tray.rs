//! The tray icon of the background part (Windows only): it shows that Vilicus runs while no
//! window is open, opens the window, copies the token, toggles start at logon, resets the
//! network (leaves it for a network of one: a lost laptop may leave no window on the machine
//! that should do it), quits, and tells the user that agents keep running when the window
//! closes, and when a machine asks to join (each request once).
//!
//! It also shows what waits for the user on any member (`Hub::needs_you_open`): a red badge
//! with the count on the icon, a line in the tooltip, and one notification per note, also
//! across restarts (`notified.json`). Clicking a notification opens the window, and for a
//! "needs you" one asks it for the feed (`Signal::ShowFeed`).
//!
//! Hand-written on `windows-sys`: a hidden window on the tray's own thread owns a
//! `Shell_NotifyIconW` icon. Its window procedure reaches the thread's [`State`] through
//! `GWLP_USERDATA`. Menus and message boxes run nested message loops that call the procedure
//! again, so `State` is only ever borrowed shared, with `Cell`s for what changes, and no borrow
//! is held across a Win32 call.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    fs, io,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicPtr, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use vilicus_protocol::{JoinRequestInfo, NeedsYouNote, SessionInfo, SessionStatus, Uuid};
use windows_sys::Win32::{
    Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GlobalFree, HWND, LPARAM, LRESULT, WAIT_FAILED, WPARAM,
    },
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, HGDIOBJ,
    },
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW,
            SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        Ole::CF_UNICODETEXT,
        Threading::INFINITE,
    },
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
        Shell::{
            NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_ERROR, NIIF_INFO,
            NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK,
            NIN_SELECT, NINF_KEY, NOTIFY_ICON_INFOTIP_FLAGS, NOTIFY_ICON_MESSAGE,
            NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
        },
        WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, AppendMenuW, CreateIconIndirect, CreatePopupMenu,
            CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
            DispatchMessageW, ENDSESSION_CLOSEAPP, GWLP_USERDATA, GetSystemMetrics,
            GetWindowLongPtrW, HICON, ICONINFO, IDYES, MB_DEFBUTTON2, MB_ICONWARNING,
            MB_SETFOREGROUND, MB_YESNO, MENU_ITEM_FLAGS, MESSAGEBOX_STYLE, MF_CHECKED, MF_GRAYED,
            MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, MessageBoxW, MsgWaitForMultipleObjects,
            PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassW,
            RegisterWindowMessageW, SM_MENUDROPALIGNMENT, SetForegroundWindow, SetMenuDefaultItem,
            SetTimer, SetWindowLongPtrW, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
            TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE,
            WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_NULL, WM_QUIT, WM_TIMER, WNDCLASSW,
            WS_EX_TOOLWINDOW, WS_OVERLAPPED,
        },
    },
};

use crate::{
    Hub, autostart, child_env,
    claude::now_ms,
    config::write_atomic,
    icon, log,
    network::one_line,
    signal::{self, Signal, Waiter},
};

/// What the tray needs from the background part.
pub struct Tray {
    pub hub: Arc<Hub>,
    /// Put on the clipboard by "Copy token".
    pub token: String,
    /// This exe: "Open Vilicus" starts it, "Start at logon" registers it.
    pub exe: PathBuf,
    /// The notes shown as a notification already (`%LOCALAPPDATA%\vilicus\notified.json`), so
    /// that each is shown once, also across restarts.
    pub notified_file: PathBuf,
}

const CLASS: &str = "VilicusTray";
const ICON_ID: u32 = 1;
const ICON_SIZE: u32 = 32;
/// The icon's callback message.
const WM_TRAY: u32 = WM_APP + 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const TIMER: usize = 1;
/// How often the tooltip follows the session count, the badge what waits for the user, new
/// requests to join and new notes are shown (and a missing icon is added again).
const REFRESH: Duration = Duration::from_secs(2);
// Menu commands; 0 is "dismissed".
const OPEN: usize = 1;
const COPY_TOKEN: usize = 2;
const LOGON: usize = 3;
const END_ALL: usize = 4;
const QUIT: usize = 5;
const RESET: usize = 6;
const PAUSE: usize = 7;
/// How long a click on a "needs you" notification keeps asking for the feed: long enough for a
/// window that isn't open yet to start and take it.
const SHOW_FEED_HOLD: Duration = Duration::from_secs(15);
/// A note shown before that isn't seen open since this background part started (its machine
/// may not have told yet) is forgotten this long after it was shown: longer than any entry is
/// kept.
const FORGET_SHOWN: Duration = Duration::from_secs(31 * 24 * 3600);

/// Starts the tray on its own thread. Returns once the icon was added or the first try failed;
/// after a failure (e.g. a taskbar not ready at logon) it keeps trying every [`REFRESH`] and
/// whenever Explorer restarts. An error means there is no tray at all.
pub fn spawn(tray: Tray) -> io::Result<()> {
    let (ready, started) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("tray".into())
        .spawn(move || run(tray, ready))?;
    started
        .recv()
        .unwrap_or_else(|_| Err(io::Error::other("the tray thread stopped while starting")))
}

fn run(tray: Tray, ready: mpsc::SyncSender<io::Result<()>>) {
    let fail = |e: io::Error| drop(ready.send(Err(e)));
    // Before the process's first window: Windows then draws the menu and the question sharp
    // at 125-150 % instead of scaling up a blurry bitmap. Failure (e.g. already set) only
    // leaves them blurry.
    // SAFETY: plain call with a predefined context.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // First: the event exists only while a handle is open, so from here on a window closing
    // is not lost even before the loop waits.
    let waiter = match Waiter::new(&[Signal::WindowClosed]) {
        Ok(waiter) => waiter,
        Err(e) => return fail(e),
    };
    // The window borrows it, so it outlives the window and never moves while the window points
    // at it.
    let state = match State::new(tray) {
        Ok(state) => state,
        Err(e) => return fail(e),
    };
    let window = match Window::create(&state) {
        Ok(window) => window,
        Err(e) => return fail(e),
    };
    let hwnd = window.hwnd;
    if let Err(e) = state.ensure_icon(hwnd) {
        log::line(format!(
            "no tray icon yet ({e}); trying again every {} s",
            REFRESH.as_secs()
        ));
    }
    // SAFETY: our window; no callback, so WM_TIMER goes to the window procedure.
    if unsafe { SetTimer(hwnd, TIMER, REFRESH.as_millis() as u32, None) } == 0 {
        log::line(format!(
            "the tray tooltip won't refresh: {}",
            io::Error::last_os_error()
        ));
    }
    let _ = ready.send(Ok(()));
    if let Err(e) = message_loop(hwnd, &waiter, &state) {
        log::line(format!("the tray stopped: {e}"));
    }
}

/// Runs this thread's messages and waits for the window-closed signal at the same time.
fn message_loop(hwnd: HWND, waiter: &Waiter, state: &State) -> io::Result<()> {
    let handles = waiter.handles();
    let mut msg = MSG::default();
    loop {
        // Drain first: the wait below wakes only for messages that arrive after the queue was
        // last looked at, not for ones already in it.
        // SAFETY: `msg` is a valid out-parameter; any window of this thread.
        while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                return Ok(()); // posted by `State::destroyed`, which logged why
            }
            // SAFETY: a message just retrieved.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // SAFETY: the handles are open events owned by `waiter`, which outlives the call.
        let woke = unsafe {
            MsgWaitForMultipleObjects(
                handles.len() as u32,
                handles.as_ptr(),
                0,
                INFINITE,
                QS_ALLINPUT,
            )
        };
        if woke == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        // WAIT_OBJECT_0 (0) is the only signal; WAIT_OBJECT_0 + 1 means messages.
        if (woke as usize) < handles.len() {
            state.notify(
                hwnd,
                "Vilicus is still running",
                "Agents keep working; open or quit it from the tray icon.",
                NIIF_INFO,
            );
        }
    }
}

/// The hidden window's procedure: icon callbacks, the refresh timer and Explorer restarts.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: null, or the `State` set by `Window::create`, which outlives the window (the
    // `Window` guard borrows it; however the window goes, no message comes after it is gone);
    // only shared references to it are ever made.
    let state = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State).as_ref() };
    if let Some(state) = state {
        // A panic must not unwind into Windows: that aborts the process, and its sessions.
        let handled =
            std::panic::catch_unwind(AssertUnwindSafe(|| state.handle(hwnd, msg, wparam, lparam)));
        match handled {
            Ok(true) => return 0,
            Ok(false) => {}
            Err(panic) => {
                let what = panic
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("?");
                log::line(format!("the tray failed on message {msg:#x}: {what}"));
                return 0;
            }
        }
    }
    // SAFETY: the arguments Windows passed in.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Everything the window procedure works with; lives on the tray thread.
struct State {
    tray: Tray,
    /// The icon on the taskbar: the plain one, or one with the badge for `waiting`.
    icon: RefCell<Icon>,
    /// How many notes the icon's badge shows (0: none).
    waiting: Cell<usize>,
    /// Explorer's broadcast after it (re)starts: the icon must be added again.
    taskbar_created: u32,
    /// Whether the taskbar has the icon; until it has, every refresh tries to add it.
    added: Cell<bool>,
    /// The tooltip shown, so a refresh that changes nothing skips the taskbar.
    tip: RefCell<String>,
    /// A menu (or the question after it) is open: clicks on the icon are ignored meanwhile.
    busy: Cell<bool>,
    /// The window was destroyed from outside the tray's own teardown; its handle is stale.
    gone: Cell<bool>,
    /// The requests to join shown as a notification already (those still open).
    requests_shown: RefCell<BTreeSet<Uuid>>,
    /// The notes shown as a notification already (kept in `Tray::notified_file`).
    notified: RefCell<Notified>,
    /// The latest notification is a "needs you" one: clicking it asks for the feed.
    last_was_note: Cell<bool>,
    /// The notification that the network file can't be read was shown (once, at start).
    broken_shown: Cell<bool>,
}

impl State {
    fn new(tray: Tray) -> io::Result<State> {
        let name = wide("TaskbarCreated");
        // SAFETY: a NUL-terminated string. 0 (failure) only means restarts go unnoticed.
        let taskbar_created = unsafe { RegisterWindowMessageW(name.as_ptr()) };
        Ok(State {
            icon: RefCell::new(Icon::new(ICON_SIZE, 0)?),
            waiting: Cell::new(0),
            notified: RefCell::new(Notified::load(&tray.notified_file)),
            tray,
            taskbar_created,
            added: Cell::new(false),
            tip: RefCell::default(),
            busy: Cell::new(false),
            gone: Cell::new(false),
            requests_shown: RefCell::default(),
            last_was_note: Cell::new(false),
            broken_shown: Cell::new(false),
        })
    }

    /// Handles a message of the hidden window; false leaves it to `DefWindowProcW`.
    fn handle(&self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        match action(msg, wparam, lparam, self.taskbar_created) {
            Action::Icon(event, at) => self.clicked(hwnd, event, at),
            Action::Refresh => self.refresh(hwnd),
            Action::TaskbarRestarted => {
                remove_icon(hwnd); // in case it survived (a DPI change also sends this)
                self.added.set(false);
                if let Err(e) = self.ensure_icon(hwnd) {
                    log::line(format!("no tray icon after the taskbar restarted: {e}"));
                }
            }
            Action::Ignore => log::line("ignored a request to close the tray (only Quit stops it)"),
            Action::Destroyed => self.destroyed(hwnd),
            Action::SessionEnds => self.session_ends(),
            Action::Default => return false,
        }
        true
    }

    /// The window is going without the tray asking (its own teardown detaches the state first,
    /// so it never gets here): take the icon down while the handle still works, say so, and
    /// leave the message loop. Sessions keep being served.
    fn destroyed(&self, hwnd: HWND) {
        remove_icon(hwnd);
        self.gone.set(true);
        log::line("the tray window was destroyed; no tray icon until Vilicus restarts");
        // SAFETY: plain call; ends this thread's message loop.
        unsafe { PostQuitMessage(0) };
    }

    fn running(&self) -> usize {
        running(&self.tray.hub.list())
    }

    /// The tooltip now: the session count, whether the network file is broken, and how many
    /// notes wait (as the badge shows).
    fn tip_now(&self) -> String {
        let broken = self.tray.hub.network_broken().is_some();
        tooltip(self.running(), broken, self.waiting.get())
    }

    fn ensure_icon(&self, hwnd: HWND) -> io::Result<()> {
        if self.added.get() {
            return Ok(());
        }
        let tip = self.tip_now();
        // Its own statement: no borrow may be alive while the shell is called (it can re-enter).
        let icon = self.icon.borrow().0;
        add_icon(hwnd, icon, &tip)?;
        ICON_WINDOW.store(hwnd, Ordering::Release);
        self.added.set(true);
        *self.tip.borrow_mut() = tip;
        log::line("tray icon added");
        // Once there is an icon to show it from.
        if let Some(why) = self.tray.hub.network_broken()
            && !self.broken_shown.replace(true)
        {
            self.notify(hwnd, BROKEN_TITLE, why, NIIF_WARNING);
        }
        Ok(())
    }

    fn refresh(&self, hwnd: HWND) {
        if !self.added.get() {
            let _ = self.ensure_icon(hwnd); // failures were logged when it first failed
            return;
        }
        let notes = self.tray.hub.needs_you_open();
        self.show_badge(hwnd, notes.len());
        let tip = self.tip_now();
        // Its own statement: no borrow may be alive while the shell is called (it can re-enter).
        let unchanged = *self.tip.borrow() == tip;
        if !unchanged && set_tooltip(hwnd, &tip).is_ok() {
            *self.tip.borrow_mut() = tip;
        }
        self.show_new_requests(hwnd);
        self.show_new_notes(hwnd, &notes);
    }

    /// Redraws the icon with a badge for `count` notes (none for 0), when that changed.
    fn show_badge(&self, hwnd: HWND, count: usize) {
        if count == self.waiting.get() {
            return;
        }
        let icon = match Icon::new(ICON_SIZE, count) {
            Ok(icon) => icon,
            Err(e) => {
                log::line(format!("can't draw the tray icon's badge: {e}"));
                return;
            }
        };
        // The taskbar keeps a copy: the icon it had can go once it has the new one. Tried
        // again at the next refresh if it refuses.
        if set_icon(hwnd, icon.0).is_ok() {
            drop(self.icon.replace(icon));
            self.waiting.set(count);
        }
    }

    /// Shows a notification for each note not shown yet (each once, also across restarts:
    /// `Tray::notified_file`), and keeps the file to the ids still open.
    fn show_new_notes(&self, hwnd: HWND, notes: &[NeedsYouNote]) {
        let (new, changed) = self.notified.borrow_mut().update(notes, now_ms());
        if changed {
            self.notified.borrow().save(&self.tray.notified_file);
        }
        for note in new {
            let hidden = crate::config::project_names_hidden(&crate::config::hidden_names_file());
            let (title, text) = note_balloon(&note, hidden);
            balloon(hwnd, &title, &text, NIIF_INFO);
            self.last_was_note.set(true);
        }
    }

    /// Shows a notification other than a note's (see `last_was_note`).
    fn notify(&self, hwnd: HWND, title: &str, text: &str, kind: NOTIFY_ICON_INFOTIP_FLAGS) {
        self.last_was_note.set(false);
        balloon(hwnd, title, text, kind);
    }

    /// Logs a failed menu action and shows it as a notification.
    fn failed(&self, hwnd: HWND, what: &str, e: impl Display) {
        let text = format!("{what}: {e}");
        log::line(&text);
        self.notify(hwnd, "Vilicus", &text, NIIF_ERROR);
    }

    fn clicked(&self, hwnd: HWND, event: u32, at: (i32, i32)) {
        if self.busy.get() {
            return;
        }
        match click(event, self.last_was_note.get()) {
            Click::Open { feed } => {
                self.open(hwnd);
                // After the window was asked for: a window that isn't open yet takes it once
                // it waits (see `signal::raise_held`).
                if feed && let Err(e) = signal::raise_held(Signal::ShowFeed, SHOW_FEED_HOLD) {
                    log::line(format!("couldn't ask the window for the feed: {e}"));
                }
            }
            Click::Menu => {
                let _busy = Busy::set(&self.busy);
                let installed = autostart::is_installed().unwrap_or_else(|e| {
                    log::line(format!("couldn't read the logon entry: {e}"));
                    false
                });
                let sessions = !self.tray.hub.list().is_empty();
                let alone = self.tray.hub.is_alone();
                let paused = self.tray.hub.paused();
                match show_menu(hwnd, at, installed, sessions, alone, paused) {
                    PAUSE => self.tray.hub.set_paused(!self.tray.hub.paused()),
                    OPEN => self.open(hwnd),
                    COPY_TOKEN => self.copy_token(hwnd),
                    LOGON => self.toggle_logon(hwnd, installed),
                    END_ALL => self.end_all(hwnd),
                    RESET => self.reset_network(hwnd),
                    QUIT => self.quit(hwnd),
                    _ => {}
                }
            }
            Click::Nothing => {}
        }
    }

    /// Starts this exe with no arguments: it opens the window, or brings the open one forward.
    fn open(&self, hwnd: HWND) {
        // SAFETY: plain call. The click gave this process the foreground; pass it on.
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        let mut cmd = Command::new(&self.tray.exe);
        // Not Claude Code's session markers nor this part's own settings (see `child_env`), and
        // no inherited pipe that would stay open for as long as the window runs.
        for name in child_env::private_vars() {
            cmd.env_remove(name);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Not waited for: dropping the `Child` leaves the window running.
        if let Err(e) = cmd.spawn() {
            self.failed(hwnd, "Couldn't open Vilicus", e);
        }
    }

    fn copy_token(&self, hwnd: HWND) {
        match copy_text(hwnd, &self.tray.token) {
            Ok(()) => self.notify(
                hwnd,
                "Token copied",
                "Paste it into machines.toml on the other computer.",
                NIIF_INFO,
            ),
            Err(e) => self.failed(hwnd, "Couldn't copy the token", e),
        }
    }

    /// Turns start at logon off when the menu showed it on, else on (the plain entry: the
    /// options are in helper.toml). Either way the choice is recorded.
    fn toggle_logon(&self, hwnd: HWND, installed: bool) {
        let done = if installed {
            autostart::uninstall().map(|()| "start at logon turned off from the tray".to_string())
        } else {
            autostart::install(&self.tray.exe)
                .map(|cmd| format!("start at logon turned on from the tray: {cmd}"))
        };
        match done {
            Ok(line) => log::line(line),
            Err(e) => self.failed(hwnd, "Couldn't change start at logon", e),
        }
    }

    /// Closes an open window, removes the icon and ends this process; the sessions run in their
    /// own hosts and keep running.
    fn quit(&self, hwnd: HWND) {
        close_window(signal::PREFIX);
        remove_icon(hwnd);
        log::line(format!(
            "quit from the tray: {} keep running",
            plural(self.running(), "session", "sessions")
        ));
        // Flushes what is queued for the hosts (a rename just before Quit, typed input) for up to
        // 2 s; the sessions keep running in their hosts.
        self.tray.hub.shutdown();
        std::process::exit(0);
    }

    /// Ends this process before Windows does. Exit code 0 tells an update watcher, also an older
    /// build's, that the new build didn't fail.
    fn session_ends(&self) {
        log::line("Windows ends the user's session: stopping");
        self.tray.hub.shutdown();
        std::process::exit(0);
    }

    /// Asks when sessions run, then ends every session, running or exited (and its host); the window stays and shows them go.
    fn end_all(&self, hwnd: HWND) {
        let list = self.tray.hub.list();
        match end_step(list.len(), running(&list)) {
            EndStep::Nothing => return,
            EndStep::Ask(question) => {
                let (text, caption) = (wide(&question), wide("Vilicus"));
                // SAFETY: NUL-terminated strings that outlive the call; our window owns the box.
                let answer =
                    unsafe { MessageBoxW(hwnd, text.as_ptr(), caption.as_ptr(), QUIT_STYLE) };
                if answer != IDYES {
                    return;
                }
            }
            EndStep::End => {}
        }
        let ended = self.tray.hub.end_all();
        log::line(format!("ended {ended} session(s) from the tray"));
    }

    /// Asks, then leaves the network for a network of one (the sessions stay). For a lost
    /// laptop, without a window on the machine that should do it.
    fn reset_network(&self, hwnd: HWND) {
        let (text, caption) = (wide(reset_question()), wide("Vilicus"));
        // SAFETY: NUL-terminated strings that outlive the call; our window owns the box.
        let answer = unsafe { MessageBoxW(hwnd, text.as_ptr(), caption.as_ptr(), QUIT_STYLE) };
        if answer != IDYES {
            return;
        }
        log::line("reset network from the tray");
        // Waits at most a few seconds, for the other members to hear it.
        if let Err(e) = self.tray.hub.reset_network() {
            self.failed(hwnd, "Couldn't reset the network", e);
        }
    }

    /// Shows a notification for each request to join not shown yet, and remembers the open
    /// ones (only those: request ids are never reused).
    fn show_new_requests(&self, hwnd: HWND) {
        let now = self.tray.hub.join_requests();
        let new = new_requests(&self.requests_shown.borrow(), &now);
        *self.requests_shown.borrow_mut() = now.iter().map(|r| r.id).collect();
        for request in new {
            let (title, text) = request_balloon(&request);
            self.notify(hwnd, &title, &text, NIIF_INFO);
        }
    }
}

/// The question before End all sessions and before Reset network…: Yes/No, with No as the
/// default button (Enter keeps the agents, and the network).
const QUIT_STYLE: MESSAGEBOX_STYLE = MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND;

/// What Quit does to the window: tells an open one to close (the `Quit` signal under
/// `signal_prefix`, [`signal::PREFIX`] in production). Nothing else: sessions keep running.
pub fn close_window(signal_prefix: &str) {
    if let Err(e) = signal::raise_named(signal_prefix, Signal::Quit) {
        log::line(format!("couldn't tell the window to close: {e}"));
    }
}

/// Sets a flag for as long as it lives (also while unwinding).
struct Busy<'a>(&'a Cell<bool>);

impl<'a> Busy<'a> {
    fn set(flag: &'a Cell<bool>) -> Busy<'a> {
        flag.set(true);
        Busy(flag)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// The hidden window. Top-level, not message-only, so Explorer's `TaskbarCreated` broadcast
/// reaches it. Dropping it removes the icon and destroys the window. It borrows the state its
/// procedure reaches through `GWLP_USERDATA`, so the state outlives it.
struct Window<'a> {
    hwnd: HWND,
    state: &'a State,
}

impl<'a> Window<'a> {
    fn create(state: &'a State) -> io::Result<Window<'a>> {
        // Not plain "Vilicus": nothing looking for the app window by title may find this one.
        let (class, title) = (wide(CLASS), wide("Vilicus tray"));
        // SAFETY: null asks for this exe's module.
        let instance = unsafe { GetModuleHandleW(null()) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        // SAFETY: `wc` and the class name are valid for the call.
        if unsafe { RegisterClassW(&wc) } == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_CLASS_ALREADY_EXISTS as i32) {
                return Err(e);
            }
        }
        // Never shown; a tool window would stay out of the taskbar and Alt+Tab even if it were.
        // SAFETY: a registered class and NUL-terminated strings that outlive the call.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: our window; `state` outlives it (borrowed by the returned `Window`).
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as *const State as isize) };
        Ok(Window { hwnd, state })
    }
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        // Already destroyed (`State::destroyed`): the handle may name another window by now.
        if self.state.gone.get() {
            return;
        }
        remove_icon(self.hwnd);
        // SAFETY: our live window, on the thread that made it. Detached from the state first,
        // so its WM_DESTROY is not taken for an unexpected one.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            DestroyWindow(self.hwnd);
        }
    }
}

/// The identity of our icon, with standard tooltips on (`NOTIFYICON_VERSION_4` hides them
/// unless every call asks for them).
fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_SHOWTIP,
        ..Default::default()
    }
}

fn shell_notify(
    message: NOTIFY_ICON_MESSAGE,
    data: &NOTIFYICONDATAW,
    what: &str,
) -> io::Result<()> {
    // SAFETY: `data` is a complete NOTIFYICONDATAW with its size set.
    if unsafe { Shell_NotifyIconW(message, data) } == 0 {
        return Err(io::Error::other(format!("the taskbar refused to {what}")));
    }
    Ok(())
}

/// Adds the icon, or finds it there already (a timed-out add can still have worked), and asks
/// for version 4 callbacks.
fn add_icon(hwnd: HWND, icon: HICON, tip: &str) -> io::Result<()> {
    let mut data = notify_data(hwnd);
    data.uFlags |= NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon;
    fill_wide(&mut data.szTip, tip);
    shell_notify(NIM_ADD, &data, "add the icon")
        .or_else(|e| shell_notify(NIM_MODIFY, &data, "add the icon").map_err(|_| e))?;
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    shell_notify(NIM_SETVERSION, &data, "set the icon's version")
}

fn set_tooltip(hwnd: HWND, tip: &str) -> io::Result<()> {
    let mut data = notify_data(hwnd);
    data.uFlags |= NIF_TIP;
    fill_wide(&mut data.szTip, tip);
    shell_notify(NIM_MODIFY, &data, "update the tooltip")
}

/// A notification from the icon (Windows 11 shows it as a toast).
fn balloon(hwnd: HWND, title: &str, text: &str, kind: NOTIFY_ICON_INFOTIP_FLAGS) {
    let mut data = notify_data(hwnd);
    data.uFlags |= NIF_INFO;
    data.dwInfoFlags = kind;
    fill_wide(&mut data.szInfoTitle, title);
    fill_wide(&mut data.szInfo, text);
    if let Err(e) = shell_notify(NIM_MODIFY, &data, "show a notification") {
        log::line(format!("{e}: {title}"));
    }
}

/// The window whose icon is on the taskbar (null while there is none), for [`forget_icon`].
static ICON_WINDOW: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());

fn remove_icon(hwnd: HWND) {
    ICON_WINDOW.store(null_mut(), Ordering::Release);
    let _ = shell_notify(NIM_DELETE, &notify_data(hwnd), "remove the icon");
}

/// Removes the tray icon, if one was added, from any thread: for an exit that doesn't go
/// through the tray's Quit (the update hand-over). The window and its thread stay.
pub fn forget_icon() {
    let hwnd = ICON_WINDOW.swap(null_mut(), Ordering::AcqRel);
    if !hwnd.is_null() {
        remove_icon(hwnd);
    }
}

/// Changes the icon (the taskbar keeps a copy of it).
fn set_icon(hwnd: HWND, icon: HICON) -> io::Result<()> {
    let mut data = notify_data(hwnd);
    data.uFlags |= NIF_ICON;
    data.hIcon = icon;
    shell_notify(NIM_MODIFY, &data, "change the icon")
}

/// The menu: its items' flags, commands and texts, in order. `logon`: start at logon is on;
/// `sessions`: some are listed; `alone`: no other machine is a member (nothing to leave);
/// `paused`: the controllers are paused (the item then resumes them).
fn menu_items(
    logon: bool,
    sessions: bool,
    alone: bool,
    paused: bool,
) -> Vec<(MENU_ITEM_FLAGS, usize, &'static str)> {
    let pause = if paused {
        "Resume controllers"
    } else {
        "Pause controllers"
    };
    let checked = if logon { MF_CHECKED } else { MF_UNCHECKED };
    let end_all_state = if sessions { 0 } else { MF_GRAYED };
    let reset_state = if alone { MF_GRAYED } else { 0 };
    vec![
        (MF_STRING, OPEN, "Open Vilicus"),
        (MF_STRING, COPY_TOKEN, "Copy token"),
        (MF_STRING | checked, LOGON, "Start at logon"),
        (MF_SEPARATOR, 0, ""),
        (
            MF_STRING | end_all_state,
            END_ALL,
            "End all sessions\u{2026}",
        ),
        (MF_STRING, PAUSE, pause),
        (MF_STRING | reset_state, RESET, "Reset network\u{2026}"),
        (MF_STRING, QUIT, "Quit Vilicus"),
    ]
}

/// What Reset network… asks first (Yes/No, No the default, as End all sessions).
pub use crate::network::reset_question;

/// The requests in `now` not shown yet (by request id), in order.
fn new_requests(shown: &BTreeSet<Uuid>, now: &[JoinRequestInfo]) -> Vec<JoinRequestInfo> {
    now.iter()
        .filter(|r| !shown.contains(&r.id))
        .cloned()
        .collect()
}

/// The notification for a request to join: its title and text.
fn request_balloon(request: &JoinRequestInfo) -> (String, String) {
    let again = if request.rejoin { " again" } else { "" };
    (
        format!("{} wants to join{again}", request.name),
        format!("Open Vilicus to approve (code {})", request.code),
    )
}

/// The notes in `now` not shown yet (by id), in order.
pub fn new_notes(shown: &BTreeSet<Uuid>, now: &[NeedsYouNote]) -> Vec<NeedsYouNote> {
    now.iter()
        .filter(|n| !shown.contains(&n.id))
        .cloned()
        .collect()
}

/// The notification for a note: `<project or Vilicus> needs you`, and the note's text, each on
/// one line without control or bidi control characters (they come from other machines, their
/// controllers and Claude).
fn note_balloon(note: &NeedsYouNote, hidden: bool) -> (String, String) {
    if hidden {
        return (
            "Vilicus needs you".into(),
            "Open the feed for details.".into(),
        );
    }
    let project = (note.project.as_deref()).map(|p| one_line(p).trim().to_owned());
    let who = project.filter(|p| !p.is_empty());
    let who = who.as_deref().unwrap_or("Vilicus");
    (format!("{who} needs you"), one_line(&note.text))
}

/// One note shown, as `notified.json` keeps it.
#[derive(Serialize, Deserialize)]
struct Shown {
    id: Uuid,
    /// When it was first shown (unix ms).
    at: u64,
}

/// The notes shown as a notification already ([`Tray::notified_file`]): each once, also across
/// restarts. Kept to the ids still open: one that is seen closed goes at once. One shown before
/// a restart that isn't seen open yet stays (the machine it waits on may not have told this one
/// since the restart), until [`FORGET_SHOWN`] after it was shown.
#[derive(Default)]
struct Notified {
    /// When each was first shown (unix ms).
    shown: BTreeMap<Uuid, u64>,
    /// Those seen open since this background part started.
    seen: BTreeSet<Uuid>,
}

impl Notified {
    /// Reads `file`: none shown if it is missing, or can't be read (logged; each open note is
    /// then shown once more).
    fn load(file: &Path) -> Notified {
        let shown = match fs::read_to_string(file) {
            Ok(text) => match serde_json::from_str::<Vec<Shown>>(&text) {
                Ok(list) => list.into_iter().map(|s| (s.id, s.at)).collect(),
                Err(e) => {
                    log::line(format!(
                        "{} can't be read (line {}); starting it over",
                        file.display(),
                        e.line()
                    ));
                    BTreeMap::new()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                log::line(format!("{} can't be read: {e}", file.display()));
                BTreeMap::new()
            }
        };
        Notified {
            shown,
            seen: BTreeSet::new(),
        }
    }

    /// Writes the ids shown to `file` (a failure is logged).
    fn save(&self, file: &Path) {
        let list: Vec<Shown> = (self.shown.iter())
            .map(|(id, at)| Shown { id: *id, at: *at })
            .collect();
        let saved = serde_json::to_string(&list)
            .map_err(io::Error::other)
            .and_then(|text| {
                if let Some(dir) = file.parent() {
                    fs::create_dir_all(dir)?;
                }
                write_atomic(file, &text)
            });
        if let Err(e) = saved {
            log::line(format!("can't save {}: {e}", file.display()));
        }
    }

    /// The ids shown.
    fn ids(&self) -> BTreeSet<Uuid> {
        self.shown.keys().copied().collect()
    }

    /// Takes the notes `open` now, at `now` (unix ms): those to show (not shown before), and
    /// whether what is kept changed (then it is saved).
    fn update(&mut self, open: &[NeedsYouNote], now: u64) -> (Vec<NeedsYouNote>, bool) {
        let new = new_notes(&self.ids(), open);
        for note in &new {
            self.shown.insert(note.id, now);
        }
        let open: BTreeSet<Uuid> = open.iter().map(|n| n.id).collect();
        self.seen.extend(&open);
        let forget = u64::try_from(FORGET_SHOWN.as_millis()).unwrap_or(u64::MAX);
        let before = self.shown.len();
        let seen = &self.seen;
        self.shown.retain(|id, at| {
            open.contains(id) || (!seen.contains(id) && now.saturating_sub(*at) <= forget)
        });
        let shown = &self.shown;
        self.seen.retain(|id| shown.contains_key(id));
        let changed = !new.is_empty() || self.shown.len() != before;
        (new, changed)
    }
}

/// What a click on the icon or a notification does.
#[derive(Debug, PartialEq)]
enum Click {
    /// Opens the window (or brings it forward); `feed`: and asks it for the feed.
    Open {
        feed: bool,
    },
    Menu,
    Nothing,
}

/// What icon event `event` does; `note`: the latest notification is a "needs you" one. A click
/// on any notification opens the window; one on a note's asks for the feed too.
fn click(event: u32, note: bool) -> Click {
    match event {
        NIN_BALLOONUSERCLICK => Click::Open { feed: note },
        NIN_SELECT | NIN_KEYSELECT => Click::Open { feed: false },
        WM_CONTEXTMENU => Click::Menu,
        _ => Click::Nothing,
    }
}

/// Shows the menu at the anchor and returns the chosen command (0 when dismissed).
fn show_menu(
    hwnd: HWND,
    (x, y): (i32, i32),
    logon: bool,
    sessions: bool,
    alone: bool,
    paused: bool,
) -> usize {
    // SAFETY: plain call.
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        log::line(format!("no tray menu: {}", io::Error::last_os_error()));
        return 0;
    }
    for (flags, id, text) in menu_items(logon, sessions, alone, paused) {
        let text = wide(text);
        // SAFETY: our menu; the text is copied.
        unsafe { AppendMenuW(menu, flags, id, text.as_ptr()) };
    }
    // SAFETY: our menu and window. The window must be in the foreground or the menu won't
    // close when the user clicks elsewhere; the posted WM_NULL lets the next click open it
    // again (the documented tray menu pattern).
    let chosen = unsafe {
        SetMenuDefaultItem(menu, OPEN as u32, 0);
        let align = match GetSystemMetrics(SM_MENUDROPALIGNMENT) {
            0 => TPM_LEFTALIGN,
            _ => TPM_RIGHTALIGN,
        };
        let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY | align;
        SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(menu, flags, x, y, 0, hwnd, null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen
    };
    chosen.max(0) as usize
}

/// Puts `text` on the clipboard as Unicode text, kept out of clipboard history and cloud
/// clipboard (it is a secret).
fn copy_text(hwnd: HWND, text: &str) -> io::Result<()> {
    let text: Vec<u8> = wide(text).iter().flat_map(|u| u.to_ne_bytes()).collect();
    // Another program may hold the clipboard for a moment.
    let mut tries = 10;
    // SAFETY: our window.
    while unsafe { OpenClipboard(hwnd) } == 0 {
        tries -= 1;
        if tries == 0 {
            return Err(io::Error::last_os_error());
        }
        thread::sleep(Duration::from_millis(20));
    }
    let result = set_clipboard_text(&text);
    // SAFETY: opened above on this thread.
    unsafe { CloseClipboard() };
    result
}

/// Empties the open clipboard and gives it `text` (NUL-terminated UTF-16, as bytes), marked
/// private. Failing to mark it is logged, not an error: the copy itself worked.
fn set_clipboard_text(text: &[u8]) -> io::Result<()> {
    // SAFETY: the caller opened the clipboard on this thread.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(io::Error::last_os_error());
    }
    set_clipboard_data(u32::from(CF_UNICODETEXT), text)?;
    // Registered formats Windows reads as "not into clipboard history" and "not to the cloud
    // clipboard" when their data is a DWORD 0.
    for name in ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"] {
        let wide_name = wide(name);
        // SAFETY: a NUL-terminated string.
        let format = unsafe { RegisterClipboardFormatW(wide_name.as_ptr()) };
        let marked = match format {
            0 => Err(io::Error::last_os_error()),
            _ => set_clipboard_data(format, &0u32.to_ne_bytes()),
        };
        if let Err(e) = marked {
            log::line(format!(
                "the copied token may reach clipboard history ({name}: {e})"
            ));
        }
    }
    Ok(())
}

/// Gives the open clipboard `data` as `format`, in moveable global memory that the clipboard
/// owns once this succeeds.
fn set_clipboard_data(format: u32, data: &[u8]) -> io::Result<()> {
    // SAFETY: plain call.
    let mem = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) };
    if mem.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `mem` is ours and exactly as long as `data`; it is written only while locked.
    // The clipboard owns it once `SetClipboardData` succeeds, so it is freed only on failure.
    unsafe {
        let ptr = GlobalLock(mem).cast::<u8>();
        if ptr.is_null() {
            let e = io::Error::last_os_error();
            GlobalFree(mem);
            return Err(e);
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        GlobalUnlock(mem);
        if SetClipboardData(format, mem).is_null() {
            let e = io::Error::last_os_error();
            GlobalFree(mem);
            return Err(e);
        }
    }
    Ok(())
}

/// An icon handle, destroyed on drop.
struct Icon(HICON);

impl Icon {
    /// The app icon with alpha, with the badge for `waiting` notes (none for 0): a top-down
    /// 32-bit BGRA DIB section plus a 1-bit mask.
    fn new(size: u32, waiting: usize) -> io::Result<Icon> {
        let rgba = icon::rgba_badged(size, waiting);
        let color = color_bitmap(size, &bgra(&rgba))?;
        let mask_data = mask_bits(size, &rgba);
        let side = size as i32;
        // SAFETY: `mask_data` holds `size` rows of 16-bit aligned 1-bit pixels.
        let mask = Gdi(unsafe { CreateBitmap(side, side, 1, 1, mask_data.as_ptr().cast()) });
        if mask.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask.0,
            hbmColor: color.0,
        };
        // SAFETY: both bitmaps are valid; the icon gets copies, so they are deleted on return.
        let icon = unsafe { CreateIconIndirect(&info) };
        if icon.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Icon(icon))
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: our icon, not used again.
        unsafe { DestroyIcon(self.0) };
    }
}

/// A GDI object, deleted on drop.
struct Gdi(HGDIOBJ);

impl Drop for Gdi {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: our object, not selected into any DC, not used again.
            unsafe { DeleteObject(self.0) };
        }
    }
}

/// A 32-bit top-down DIB section holding `bgra` (`size * size` pixels).
fn color_bitmap(size: u32, bgra: &[u8]) -> io::Result<Gdi> {
    assert_eq!(bgra.len(), (size * size * 4) as usize);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32), // negative: rows top-down, as `icon::rgba` makes them
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = null_mut();
    // SAFETY: `info` describes a 32-bit DIB; `bits` receives its pixels. The DC is only used
    // for palette colours (DIB_PAL_COLORS), so none is needed.
    let bitmap = Gdi(unsafe {
        CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
    });
    if bitmap.0.is_null() || bits.is_null() {
        return Err(io::Error::other("couldn't create the icon bitmap"));
    }
    // SAFETY: 32-bit rows need no padding, so the DIB holds exactly `bgra.len()` bytes.
    unsafe { std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len()) };
    Ok(bitmap)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The notification's title when the network file can't be read (its text is the hub's
/// `network_broken`).
const BROKEN_TITLE: &str = "Vilicus can't read its network file";

/// The tooltip: how many sessions are running, (`broken`) that the network file can't be read,
/// and on a line of its own how many notes wait for the user (none: no such line).
pub fn tooltip(running: usize, broken: bool, waiting: usize) -> String {
    let sessions = plural(running, "session", "sessions");
    let mut tip = if broken {
        format!("Vilicus · {sessions} running · can't read its network file")
    } else {
        format!("Vilicus · {sessions} running")
    };
    if waiting > 0 {
        tip.push_str(&format!("\n{waiting} waiting for you"));
    }
    tip
}

/// What End all sessions does first.
#[derive(Debug, PartialEq)]
enum EndStep {
    /// No sessions listed.
    Nothing,
    /// Some run: ask this first.
    Ask(String),
    /// Only exited ones are listed: end them without asking.
    End,
}

fn end_step(listed: usize, running: usize) -> EndStep {
    match end_question(running) {
        Some(question) => EndStep::Ask(question),
        None if listed > 0 => EndStep::End,
        None => EndStep::Nothing,
    }
}

/// What End all sessions asks; `None` (nothing to end) when none run.
fn end_question(running: usize) -> Option<String> {
    (running > 0).then(|| {
        let sessions = plural(running, "agent session", "agent sessions");
        format!("End {sessions} on this computer?")
    })
}

/// How many sessions are still running (exited ones stay listed until closed).
fn running(list: &[SessionInfo]) -> usize {
    list.iter()
        .filter(|s| s.status == SessionStatus::Running)
        .count()
}

/// Copies `text` into a fixed-size UTF-16 field of `NOTIFYICONDATAW`: truncated to fit with its
/// NUL, never splitting a surrogate pair.
fn fill_wide(dst: &mut [u16], text: &str) {
    let room = dst.len().saturating_sub(1);
    let mut n = 0;
    for unit in text.encode_utf16().take(room) {
        dst[n] = unit;
        n += 1;
    }
    // A high surrogate whose partner didn't fit would make the string invalid.
    if n > 0 && (0xD800..0xDC00).contains(&dst[n - 1]) {
        n -= 1;
    }
    if let Some(rest) = dst.get_mut(n..) {
        rest.fill(0);
    }
}

/// The icon's colour plane: straight-alpha RGBA to the BGRA a 32-bit icon DIB holds, with
/// fully transparent pixels black (so the mask alone draws them right where alpha is ignored).
fn bgra(rgba: &[u8]) -> Vec<u8> {
    let (pixels, _) = rgba.as_chunks::<4>();
    pixels
        .iter()
        .flat_map(|&[r, g, b, a]| if a == 0 { [0; 4] } else { [b, g, r, a] })
        .collect()
}

/// The icon's monochrome AND mask, top-down, rows padded to 16 bits: a set bit is a fully
/// transparent pixel.
fn mask_bits(size: u32, rgba: &[u8]) -> Vec<u8> {
    let size = size as usize;
    let stride = size.div_ceil(16) * 2;
    let mut bits = vec![0u8; stride * size];
    let (pixels, _) = rgba.as_chunks::<4>();
    for (i, &[.., alpha]) in pixels.iter().enumerate() {
        if alpha == 0 {
            let (y, x) = (i / size, i % size);
            bits[y * stride + x / 8] |= 0x80 >> (x % 8);
        }
    }
    bits
}

/// What the hidden window does with a message.
#[derive(Debug, PartialEq)]
enum Action {
    /// An icon event (`NIN_SELECT`, `WM_CONTEXTMENU`, ...) and its anchor point.
    Icon(u32, (i32, i32)),
    Refresh,
    TaskbarRestarted,
    /// Swallowed, so `DefWindowProcW` doesn't act on it.
    Ignore,
    /// The window is being destroyed by something other than the tray's own teardown.
    Destroyed,
    /// The user signs out or the computer shuts down.
    SessionEnds,
    /// Left to `DefWindowProcW`.
    Default,
}

fn action(msg: u32, wparam: WPARAM, lparam: LPARAM, taskbar_created: u32) -> Action {
    match msg {
        WM_TRAY => Action::Icon(notify_event(lparam), anchor(wparam)),
        WM_TIMER if wparam == TIMER => Action::Refresh,
        // `DefWindowProcW` would destroy the window. Only the tray's Quit stops Vilicus, not a
        // `taskkill` without /f nor an Alt+F4 that lands here (a menu makes this window the
        // foreground one).
        WM_CLOSE => Action::Ignore,
        WM_DESTROY => Action::Destroyed,
        // `lParam` is a bit mask. The Restart Manager only wants the exe free: the tray stays.
        WM_ENDSESSION if wparam != 0 && lparam as u32 & ENDSESSION_CLOSEAPP == 0 => {
            Action::SessionEnds
        }
        // 0 means the registration failed: then nothing is a restart (0 is WM_NULL).
        m if m != 0 && m == taskbar_created => Action::TaskbarRestarted,
        _ => Action::Default,
    }
}

/// The notification event in a callback message (`NOTIFYICON_VERSION_4`: the low word of
/// `lParam`).
fn notify_event(lparam: isize) -> u32 {
    (lparam as usize & 0xFFFF) as u32
}

/// The anchor point of a callback message (`NOTIFYICON_VERSION_4`: `wParam` holds x and y as
/// signed 16-bit screen coordinates, negative on a monitor left of or above the primary).
fn anchor(wparam: usize) -> (i32, i32) {
    let signed = |v: usize| (v & 0xFFFF) as u16 as i16 as i32;
    (signed(wparam), signed(wparam >> 16))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: u128, name: &str) -> JoinRequestInfo {
        JoinRequestInfo {
            id: Uuid::from_u128(id),
            name: name.into(),
            code: "042137".into(),
            rejoin: false,
        }
    }

    #[test]
    fn new_requests_reports_each_request_once() {
        let mut shown = BTreeSet::new();
        assert!(new_requests(&shown, &[]).is_empty());
        let (one, two) = (request(1, "laptop"), request(2, "office"));
        let first = new_requests(&shown, std::slice::from_ref(&one));
        assert_eq!(first, std::slice::from_ref(&one));
        shown.insert(one.id);
        // The one shown is not reported again; the new one is.
        let both = [one, two.clone()];
        assert_eq!(new_requests(&shown, &both), std::slice::from_ref(&two));
        shown.insert(two.id);
        assert!(new_requests(&shown, &both).is_empty());
        // One that ended and a new one in its place: only the new one.
        let three = request(3, "laptop");
        assert_eq!(new_requests(&shown, &[two, three.clone()]), [three]);
    }

    #[test]
    fn a_join_request_balloon_names_the_machine_and_the_code() {
        assert_eq!(
            request_balloon(&request(1, "laptop")),
            (
                "laptop wants to join".to_owned(),
                "Open Vilicus to approve (code 042137)".to_owned()
            )
        );
        let again = JoinRequestInfo {
            rejoin: true,
            ..request(1, "laptop")
        };
        assert_eq!(request_balloon(&again).0, "laptop wants to join again");
    }

    #[test]
    fn reset_comes_before_quit_and_only_with_other_members() {
        let reset = |alone| {
            let items = menu_items(false, true, alone, false);
            let at = items.iter().position(|(_, id, _)| *id == RESET).unwrap();
            assert_eq!(items[at].2, "Reset network\u{2026}");
            assert_eq!(
                items[at + 1].1,
                QUIT,
                "Reset network… isn't right before Quit"
            );
            items[at].0
        };
        assert_eq!(reset(true) & MF_GRAYED, MF_GRAYED, "enabled while alone");
        assert_eq!(reset(false) & MF_GRAYED, 0, "grayed with other members");
        // Every command is distinct.
        let items = menu_items(true, true, false, false);
        let mut ids: Vec<usize> = items.iter().map(|i| i.1).filter(|id| *id != 0).collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count);
    }

    #[test]
    fn pause_sits_above_quit_and_says_resume_while_paused() {
        let pause = |paused| {
            let items = menu_items(false, true, false, paused);
            let at = items.iter().position(|(_, id, _)| *id == PAUSE).unwrap();
            let after: Vec<usize> = items[at + 1..].iter().map(|i| i.1).collect();
            assert!(after.contains(&QUIT), "Pause is above Quit");
            assert_eq!(items.last().unwrap().1, QUIT, "Quit stays last");
            items[at].2
        };
        assert_eq!(pause(false), "Pause controllers");
        assert_eq!(pause(true), "Resume controllers");
    }

    #[test]
    fn the_reset_question_says_what_happens() {
        assert_eq!(
            reset_question(),
            "Leave the network and start a new one? The other machines will have to approve \
             this one again."
        );
    }

    fn session(status: SessionStatus) -> SessionInfo {
        SessionInfo {
            busy: None,
            id: Uuid::new_v4(),
            command: "pwsh".into(),
            cwd: r"C:\".into(),
            title: "t".into(),
            started_at: 0,
            status,
            cols: 80,
            rows: 24,
            project: None,
            task: None,
            codex: None,
            claude: None,
        }
    }

    #[test]
    fn tooltip_counts_sessions() {
        assert_eq!(tooltip(0, false, 0), "Vilicus · 0 sessions running");
        assert_eq!(tooltip(1, false, 0), "Vilicus · 1 session running");
        assert_eq!(tooltip(3, false, 0), "Vilicus · 3 sessions running");
    }

    #[test]
    fn the_tooltip_says_when_the_network_file_is_broken() {
        let tip = tooltip(2, true, 0);
        assert_eq!(
            tip,
            "Vilicus · 2 sessions running · can't read its network file"
        );
        // It fits the taskbar's 128 units with its NUL, and the title its 64.
        assert!(tip.encode_utf16().count() < 128);
        assert!(BROKEN_TITLE.encode_utf16().count() < 64);
    }

    #[test]
    fn the_tooltip_says_what_waits() {
        let tip = tooltip(2, false, 3);
        assert!(tip.ends_with("\n3 waiting for you"), "{tip:?}");
        assert_eq!(tip, "Vilicus · 2 sessions running\n3 waiting for you");
        assert_eq!(
            tooltip(0, false, 1),
            "Vilicus · 0 sessions running\n1 waiting for you"
        );
        // Nothing waiting: no such line.
        assert!(!tooltip(2, false, 0).contains("waiting"));
        // With everything in it, it still fits the taskbar's 128 units with its NUL.
        let full = tooltip(999, true, 999);
        assert!(full.ends_with("\n999 waiting for you"), "{full:?}");
        assert!(full.encode_utf16().count() < 128);
    }

    /// Note `n` of Acme.
    fn note(n: u128) -> NeedsYouNote {
        NeedsYouNote {
            id: Uuid::from_u128(n),
            project: Some("Acme".into()),
            text: format!("Question {n}?"),
        }
    }

    /// Some time in 2027, in unix ms.
    const NOW: u64 = 1_800_000_000_000;

    #[test]
    fn new_notes_reports_each_note_once() {
        let mut shown = BTreeSet::new();
        assert!(new_notes(&shown, &[]).is_empty());
        let (one, two) = (note(1), note(2));
        assert_eq!(
            new_notes(&shown, std::slice::from_ref(&one)),
            std::slice::from_ref(&one)
        );
        shown.insert(one.id);
        assert_eq!(
            new_notes(&shown, &[one.clone(), two.clone()]),
            std::slice::from_ref(&two)
        );
        shown.insert(two.id);
        assert!(new_notes(&shown, &[two, one]).is_empty());
    }

    #[test]
    fn each_note_is_notified_once_also_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("vilicus").join("notified.json");
        let (one, two, three) = (note(1), note(2), note(3));
        // The first run: nothing was shown, so both are new; the file keeps them.
        let mut first = Notified::load(&file);
        assert!(first.ids().is_empty());
        let (new, changed) = first.update(&[one.clone(), two.clone()], NOW);
        assert_eq!(new, [one.clone(), two.clone()]);
        assert!(changed);
        first.save(&file);
        // Nothing new on the next look, and nothing to save.
        assert_eq!(
            first.update(&[one.clone(), two.clone()], NOW + 2000),
            (vec![], false)
        );

        // After a restart, from the file written before: only the third is new.
        let shown = Notified::load(&file).ids();
        assert_eq!(shown, BTreeSet::from([one.id, two.id]));
        assert_eq!(
            new_notes(&shown, &[one.clone(), two.clone(), three.clone()]),
            std::slice::from_ref(&three)
        );
        // Also when the notes from other machines come in a moment after the own ones: those
        // not seen open yet since the restart stay in the file meanwhile.
        let mut again = Notified::load(&file);
        assert_eq!(
            again.update(std::slice::from_ref(&one), NOW + 5000),
            (vec![], false)
        );
        assert_eq!(
            again.update(&[one.clone(), two.clone(), three.clone()], NOW + 7000),
            (vec![three.clone()], true)
        );
        again.save(&file);
        // Pruned to the ids still open: one that closes goes from the file.
        assert_eq!(
            again.update(&[two.clone(), three.clone()], NOW + 9000),
            (vec![], true)
        );
        again.save(&file);
        assert_eq!(
            Notified::load(&file).ids(),
            BTreeSet::from([two.id, three.id])
        );
        // One never seen open since a restart goes once it is older than any entry is kept.
        let mut later = Notified::load(&file);
        let month = 31 * 24 * 3600 * 1000;
        assert_eq!(later.update(&[], NOW + month), (vec![], false));
        assert_eq!(later.update(&[], NOW + 7000 + month + 1), (vec![], true));
        assert!(later.ids().is_empty());
    }

    #[test]
    fn a_broken_notified_file_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notified.json");
        std::fs::write(&file, "not json").unwrap();
        let mut notified = Notified::load(&file);
        assert!(notified.ids().is_empty());
        assert_eq!(notified.update(&[note(1)], NOW), (vec![note(1)], true));
        notified.save(&file);
        assert_eq!(Notified::load(&file).ids(), BTreeSet::from([note(1).id]));
    }

    #[test]
    fn a_note_balloon_names_its_project_or_vilicus() {
        assert_eq!(
            note_balloon(&note(1), true),
            (
                "Vilicus needs you".into(),
                "Open the feed for details.".into()
            )
        );
        assert_eq!(
            note_balloon(&note(1), false),
            ("Acme needs you".to_owned(), "Question 1?".to_owned())
        );
        let root = NeedsYouNote {
            project: None,
            ..note(2)
        };
        assert_eq!(note_balloon(&root, false).0, "Vilicus needs you");
        // A project name of 40 characters fits the title's 64 units.
        let long = NeedsYouNote {
            project: Some("x".repeat(40)),
            ..note(3)
        };
        assert!(note_balloon(&long, false).0.encode_utf16().count() < 64);
        // What other machines and Claude wrote shows on one line, without control or bidi
        // characters.
        let odd = NeedsYouNote {
            id: Uuid::from_u128(4),
            project: Some("Ac\u{202E}me\u{1b}".into()),
            text: "Deploy\nto\tprod?\u{1b}[2J \u{2066}yes\u{2069}\u{200F}".into(),
        };
        assert_eq!(
            note_balloon(&odd, false),
            (
                "Acme needs you".to_owned(),
                "Deploy to prod?[2J yes".to_owned()
            )
        );
    }

    #[test]
    fn a_click_on_a_notification_opens_the_window() {
        let created = 0xC123;
        assert_eq!(
            action(WM_TRAY, 0, NIN_BALLOONUSERCLICK as isize, created),
            Action::Icon(NIN_BALLOONUSERCLICK, (0, 0))
        );
        assert_eq!(
            click(NIN_BALLOONUSERCLICK, true),
            Click::Open { feed: true }
        );
        assert_eq!(
            click(NIN_BALLOONUSERCLICK, false),
            Click::Open { feed: false }
        );
        assert_eq!(click(NIN_SELECT, true), Click::Open { feed: false });
        assert_eq!(click(NIN_KEYSELECT, false), Click::Open { feed: false });
        assert_eq!(click(WM_CONTEXTMENU, true), Click::Menu);
        // The pointer passing over the icon (WM_MOUSEMOVE).
        assert_eq!(click(0x200, true), Click::Nothing);
    }

    #[test]
    fn the_end_question_counts_running_sessions() {
        assert_eq!(end_question(0), None);
        assert_eq!(
            end_question(1).as_deref(),
            Some("End 1 agent session on this computer?")
        );
        assert_eq!(
            end_question(2).as_deref(),
            Some("End 2 agent sessions on this computer?")
        );
    }

    #[test]
    fn end_all_asks_only_when_sessions_run() {
        assert_eq!(end_step(0, 0), EndStep::Nothing);
        assert_eq!(end_step(2, 0), EndStep::End);
        assert_eq!(
            end_step(3, 1),
            EndStep::Ask("End 1 agent session on this computer?".into())
        );
    }

    #[test]
    fn the_end_question_defaults_to_no() {
        use windows_sys::Win32::UI::WindowsAndMessaging::MB_DEFMASK;
        // Enter on the question must not end every agent.
        assert_eq!(QUIT_STYLE & MB_DEFMASK, MB_DEFBUTTON2);
        assert_eq!(QUIT_STYLE & MB_YESNO, MB_YESNO);
    }

    #[test]
    fn running_counts_only_running_sessions() {
        assert_eq!(running(&[]), 0);
        let list = [
            session(SessionStatus::Running),
            session(SessionStatus::Exited { code: 0 }),
            session(SessionStatus::Running),
            session(SessionStatus::Exited { code: 1 }),
        ];
        assert_eq!(running(&list), 2);
    }

    #[test]
    fn fill_wide_truncates_and_terminates() {
        let mut short = [0xFFFFu16; 8];
        fill_wide(&mut short, "abc");
        assert_eq!(&short[..4], &[97, 98, 99, 0]);

        let mut tight = [0xFFFFu16; 4];
        fill_wide(&mut tight, "abcdef");
        assert_eq!(tight, [97, 98, 99, 0]);

        // "a" then U+1F600 (two units): only one unit is left before the NUL, so the pair goes.
        let mut pair = [0xFFFFu16; 3];
        fill_wide(&mut pair, "a\u{1F600}");
        assert_eq!(pair, [97, 0, 0]);
    }

    #[test]
    fn bgra_swaps_red_and_blue_and_clears_transparent_pixels() {
        let rgba = [10, 20, 30, 255, 40, 50, 60, 0];
        assert_eq!(bgra(&rgba), vec![30, 20, 10, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn mask_marks_transparent_pixels_in_padded_rows() {
        // 2x2: row 0 = transparent, opaque; row 1 = opaque, transparent (alpha 0 only).
        let rgba = [0, 0, 0, 0, 1, 1, 1, 255, 1, 1, 1, 1, 0, 0, 0, 0];
        assert_eq!(mask_bits(2, &rgba), vec![0b1000_0000, 0, 0b0100_0000, 0]);
        // 32 wide: 4 bytes a row, already 16-bit aligned.
        let icon = crate::icon::rgba(32);
        let mask = mask_bits(32, &icon);
        assert_eq!(mask.len(), 32 * 4);
        assert_eq!(mask[0] & 0x80, 0x80, "corner is transparent");
        assert_eq!(mask[16 * 4 + 2], 0, "middle is opaque");
    }

    #[test]
    fn close_is_swallowed_and_messages_map_to_actions() {
        let created = 0xC123;
        // Only Quit stops the agents: `taskkill` without /f or Alt+F4 must not destroy the tray.
        assert_eq!(action(WM_CLOSE, 0, 0, created), Action::Ignore);
        assert_eq!(action(WM_DESTROY, 0, 0, created), Action::Destroyed);
        assert_eq!(action(WM_TIMER, TIMER, 0, created), Action::Refresh);
        assert_eq!(action(WM_TIMER, TIMER + 1, 0, created), Action::Default);
        assert_eq!(action(created, 0, 0, created), Action::TaskbarRestarted);
        assert_eq!(action(WM_NULL, 0, 0, 0), Action::Default);
        // Signing out (the high bit) or shutting down (0), critical or not, once it is certain.
        for how in [0, 0x8000_0000, 0x4000_0000, 0xC000_0000] {
            assert_eq!(action(WM_ENDSESSION, 1, how, created), Action::SessionEnds);
            assert_eq!(action(WM_ENDSESSION, 0, how, created), Action::Default);
        }
        // An installer that wants the exe free (the Restart Manager), not the session's end.
        assert_eq!(action(WM_ENDSESSION, 1, 1, created), Action::Default);
        assert_eq!(
            action(WM_TRAY, (40 << 16) | 25, 0x0001_007B, created),
            Action::Icon(WM_CONTEXTMENU, (25, 40))
        );
    }

    #[test]
    fn callback_parameters_decode_event_and_signed_anchor() {
        assert_eq!(notify_event(0x0001_0400), 0x400);
        assert_eq!(notify_event(0x007B), 0x7B);
        let wparam = ((300u16 as usize) << 16) | (-1200i16 as u16 as usize);
        assert_eq!(anchor(wparam), (-1200, 300));
        assert_eq!(anchor((40usize << 16) | 25), (25, 40));
    }
}
