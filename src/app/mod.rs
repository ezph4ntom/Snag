//! The core process: tray icon, global hotkeys, focus tracking, recording.
//!
//! Threads:
//! * **main**: owns a hidden message-only window (receives `WM_HOTKEY`), the
//!   tray icon, and the foreground-window hook. It just runs the Win32
//!   message loop and forwards events. Win32 requires hotkeys, tray icons and
//!   WinEvent hooks to live on a thread with a message loop.
//! * **controller**: all decisions and state (see `controller.rs`).
//! * recorder threads (pacer, encoder writer), clip saver, workers.
//!
//! The controller asks the main thread to do main-thread-only work (register
//! hotkeys, update the tray) by queueing a `MainRequest` and posting a
//! window message to wake it.

pub mod controller;
pub mod ipc;
mod keyhook;
pub mod tray;
pub mod tray_menu;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::hotkeys::{self, Hotkey, ID_CLIP, ID_RECORD, ID_SCREENSHOT};
use controller::{Controller, Event};
pub use ipc::HotkeyReport;

const CLASS_NAME: PCWSTR = w!("SnagCoreWindow");
const WM_APP_REQUEST: u32 = WM_APP + 1;
const WM_APP_SHOW: u32 = WM_APP + 2;
const WM_APP_QUIT: u32 = WM_APP + 3;
const HOOK_REFRESH_TIMER: usize = 1;
/// `snag.exe --tab <name>` while Snag runs opens that tab (WPARAM index).
const SHOW_TABS: [&str; 6] = ["clips", "live", "sound", "settings", "quality", "appearance"];

/// Work only the main thread may do.
pub enum MainRequest {
    RegisterHotkeys { clip: String, screenshot: String, record: String },
    /// Record the next key press as the hotkey for `target`.
    BeginHotkeyCapture { target: String },
    CancelHotkeyCapture,
    /// Install/remove the keyboard hook to match what's needed now.
    UpdateKeyHook,
    UpdateTray { recording: bool, tooltip: String, menu: tray_menu::MenuState },
    /// The tray icon (at this place on the screen) was right-clicked.
    OpenTrayMenu(RECT),
    Quit,
}

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static MAIN_QUEUE: Mutex<VecDeque<MainRequest>> = Mutex::new(VecDeque::new());
static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();

thread_local! {
    // tray-icon objects aren't Send, so they live in the main thread.
    static TRAY: RefCell<Option<tray::Tray>> = const { RefCell::new(None) };
}

/// Queues a request for the main thread and wakes it.
pub fn post_to_main(req: MainRequest) {
    MAIN_QUEUE.lock().unwrap_or_else(|p| p.into_inner()).push_back(req);
    let hwnd = HWND(MAIN_HWND.load(Ordering::Relaxed) as *mut _);
    // SAFETY: posting to our own window; harmless if it's already gone.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_REQUEST, WPARAM(0), LPARAM(0));
    }
}

fn send(ev: Event) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.send(ev);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            // The keyboard hook normally sees the press first (and swallows
            // it); this arrives when it couldn't, e.g. while a program running
            // as administrator is focused.
            let id = wp.0 as i32;
            if !keyhook::fired_recently(id) {
                log::info!("hotkey {id} pressed (Windows hotkey)");
                send(Event::Hotkey(id));
            }
        }
        WM_INPUT => {
            keyhook::on_raw_input(lp);
            // SAFETY: WM_INPUT must still reach DefWindowProc for cleanup.
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
        WM_TIMER if wp.0 == HOOK_REFRESH_TIMER => keyhook::refresh(),
        WM_APP_SHOW => send(Event::ShowUi(SHOW_TABS.get(wp.0).copied().unwrap_or("clips").to_string())),
        WM_APP_QUIT => send(Event::Tray(controller::TrayAction::Quit)),
        WM_APP_REQUEST => loop {
            let next = MAIN_QUEUE.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
            match next {
                Some(req) => handle_request(hwnd, req),
                None => break,
            }
        },
        // SAFETY: default processing for everything else.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

fn handle_request(hwnd: HWND, req: MainRequest) {
    match req {
        MainRequest::RegisterHotkeys { clip, screenshot, record } => {
            // Every hotkey goes through the keyboard hook (it works in games
            // that block normal hotkeys), plus Windows' own registration
            // where Windows allows it (that one also works while a program
            // running as administrator is focused). See `keyhook`.
            let mut report = HotkeyReport::default();
            let mut hooked = Vec::new();
            let mut registered = Vec::new();
            for (id, text, what) in [(ID_CLIP, clip, "Clip"), (ID_SCREENSHOT, screenshot, "Screenshot"), (ID_RECORD, record, "Record")] {
                let hk = match Hotkey::parse(&text) {
                    Ok(hk) => hk,
                    Err(e) => {
                        hotkeys::unregister(hwnd, id);
                        log::error!("{what} hotkey \"{text}\" is invalid: {e}");
                        report.errors.push(format!("{what} hotkey \"{text}\" doesn't work: {e}. Pick it again below."));
                        continue;
                    }
                };
                hooked.push((id, hk));
                match hotkeys::register(hwnd, id, &hk) {
                    Ok(()) => {
                        log::info!("{what} hotkey {hk}: keyboard hook + Windows hotkey");
                        registered.push(id);
                    }
                    Err(e) => {
                        log::warn!("{what} hotkey {hk}: keyboard hook only ({e})");
                        report.hook_only.push(hk.to_string());
                        let shown = hotkeys::display(&hk.to_string());
                        report.notes.push(format!(
                            "{what} hotkey {shown}: {e}, so Snag catches it with its keyboard hook. That works in games, \
                             but not while a program running as administrator is focused."
                        ));
                    }
                }
            }
            if let Some(err) = keyhook::set_bindings(hooked.clone()) {
                for (id, hk) in &hooked {
                    let what = match *id {
                        ID_CLIP => "Clip",
                        ID_SCREENSHOT => "Screenshot",
                        _ => "Record",
                    };
                    let shown = hotkeys::display(&hk.to_string());
                    if registered.contains(id) {
                        report.notes.push(format!(
                            "{what} hotkey {shown} only works through Windows' hotkey system ({err}); some games block that while they're focused."
                        ));
                    } else {
                        log::error!("{what} hotkey {hk} can't work: {err}");
                        report.errors.push(format!("{what} hotkey {shown} can't work: {err}. Pick a different key."));
                    }
                }
            }
            send(Event::HotkeyReport(report));
        }
        MainRequest::BeginHotkeyCapture { target } => keyhook::begin_capture(target),
        MainRequest::CancelHotkeyCapture => keyhook::cancel_capture(),
        MainRequest::UpdateKeyHook => {
            if let Some(e) = keyhook::update_install() {
                log::error!("{e}");
            }
        }
        MainRequest::UpdateTray { recording, tooltip, menu } => {
            TRAY.with(|t| {
                if let Some(t) = t.borrow().as_ref() {
                    t.update(recording, &tooltip);
                }
            });
            tray_menu::set_state(menu);
        }
        MainRequest::OpenTrayMenu(icon) => tray_menu::open(icon),
        // SAFETY: called on the thread that runs the message loop.
        MainRequest::Quit => unsafe { PostQuitMessage(0) },
    }
}

/// Called by Windows (on the main thread, via the message loop) whenever the
/// foreground window changes or a window finishes moving.
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 {
        return;
    }
    // SAFETY: plain queries on whatever window is in front right now.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let mut buf = [0u16; 128];
        let n = GetClassNameW(fg, &mut buf).max(0) as usize;
        send(Event::Foreground {
            monitor: crate::capture::monitor_of_window(fg),
            pid,
            class: String::from_utf16_lossy(&buf[..n]),
        });
    }
}

fn create_message_window() -> Result<HWND> {
    // SAFETY: standard class registration + message-only window creation.
    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        RegisterClassW(&class);
        // HWND_MESSAGE parent = invisible "message-only" window.
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("Snag"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        )
        .context("CreateWindowExW failed")
    }
}

/// `snag.exe --quit`: asks a running instance to exit cleanly (stops the
/// buffer, closes the window). Returns false if none is running.
pub fn quit_running_instance() -> bool {
    // SAFETY: finding and posting to another process's message window.
    unsafe {
        match FindWindowExW(Some(HWND_MESSAGE), None, CLASS_NAME, PCWSTR::null()) {
            Ok(h) => PostMessageW(Some(h), WM_APP_QUIT, WPARAM(0), LPARAM(0)).is_ok(),
            Err(_) => false,
        }
    }
}

/// Entry point of the core (tray) process. `replace`: a running instance is
/// asked to quit and this one takes over (used by "Restart as
/// administrator").
pub fn run_core(replace: bool, background: bool) -> Result<()> {
    crate::win::set_dpi_awareness();
    crate::logging::init("core");
    log::info!(
        "Snag {} starting (pid {}, {}, Windows build {}, keyboard layout {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        if crate::win::is_elevated() { "running as administrator" } else { "not elevated" },
        crate::win::windows_build(),
        crate::win::keyboard_layout_name()
    );

    // Single instance: a second launch just asks the first to show its window.
    // SAFETY: named mutex creation; the handle intentionally lives until exit.
    unsafe {
        let mutex = CreateMutexW(None, true, w!("Local\\Snag.Core.SingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS && replace {
            if let Ok(other) = FindWindowExW(Some(HWND_MESSAGE), None, CLASS_NAME, PCWSTR::null()) {
                let _ = PostMessageW(Some(other), WM_APP_QUIT, WPARAM(0), LPARAM(0));
            }
            // The mutex is released (abandoned) when the old instance exits.
            let r = windows::Win32::System::Threading::WaitForSingleObject(mutex, 15_000);
            log::info!("took over from the previous instance (wait result {:#x})", r.0);
        } else if GetLastError() == ERROR_ALREADY_EXISTS && background {
            // Started with Windows while Snag already runs: nothing to do.
            log::info!("already running; background start ignored");
            return Ok(());
        } else if GetLastError() == ERROR_ALREADY_EXISTS {
            let args: Vec<String> = std::env::args().collect();
            let tab = args.iter().position(|a| a == "--tab").and_then(|i| args.get(i + 1));
            let index = tab.and_then(|t| SHOW_TABS.iter().position(|s| s == t)).unwrap_or(0);
            if let Ok(other) = FindWindowExW(Some(HWND_MESSAGE), None, CLASS_NAME, PCWSTR::null()) {
                let _ = PostMessageW(Some(other), WM_APP_SHOW, WPARAM(index), LPARAM(0));
            }
            log::info!("already running; asked the running instance to show its window");
            return Ok(());
        }
    }

    // An older build named "ClipApp" still running would fight us for the
    // hotkeys and the GPU encoder: ask it to quit (its own quit message).
    // SAFETY: finding and posting to another process's message window.
    unsafe {
        if let Ok(old) = FindWindowExW(Some(HWND_MESSAGE), None, w!("ClipAppCoreWindow"), PCWSTR::null()) {
            log::info!("asking the old ClipApp instance to quit");
            let _ = PostMessageW(Some(old), WM_APP_QUIT, WPARAM(0), LPARAM(0));
        }
    }

    // Buffers left behind by a crash are useless now; start clean.
    let _ = std::fs::remove_dir_all(crate::paths::buffer_root());

    crate::paths::migrate_from_clipapp();
    let (settings, first_launch) = crate::config::Settings::load();
    let (tx, rx) = mpsc::channel::<Event>();
    let _ = EVENTS.set(tx.clone());

    let hwnd = create_message_window()?;
    MAIN_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    // SAFETY: a timer on our own window (re-installs the keyboard hook).
    unsafe {
        SetTimer(Some(hwnd), HOOK_REFRESH_TIMER, 30_000, None);
    }

    let tray = tray::Tray::new(tx.clone()).context("creating tray icon")?;
    TRAY.with(|t| *t.borrow_mut() = Some(tray));

    // SAFETY: out-of-context hooks call us back through our message loop.
    let hooks: Vec<HWINEVENTHOOK> = unsafe {
        [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MOVESIZEEND]
            .into_iter()
            .map(|e| SetWinEventHook(e, e, None, Some(win_event_proc), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS))
            .collect()
    };

    let controller = Controller::new(settings, first_launch, tx);
    let ctl = std::thread::Builder::new()
        .name("controller".into())
        .spawn(move || controller.run(rx))?;

    // The message loop. Blocks (zero CPU) until a message arrives.
    let mut msg = MSG::default();
    // SAFETY: standard Win32 message loop.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        for h in hooks {
            let _ = UnhookWinEvent(h);
        }
    }
    keyhook::uninstall();
    tray_menu::close();
    TRAY.with(|t| t.borrow_mut().take());
    let _ = ctl.join();
    log::info!("bye");
    Ok(())
}
