//! System tray icon. Lives on the main thread (tray-icon needs the thread
//! that created it to run a Win32 message loop, which ours does). Its menu is
//! our own window: see `tray_menu`.

use std::sync::mpsc::Sender;

use anyhow::Result;
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::RECT;

use super::controller::{Event, TrayAction};
use super::{MainRequest, post_to_main};

pub struct Tray {
    icon: TrayIcon,
    /// (recording, light taskbar) -> icon, built lazily.
    icons: std::cell::RefCell<std::collections::HashMap<(bool, bool), Icon>>,
}

/// The Snag glyph for the tray: light on a dark taskbar, dark on a light
/// one (Windows "light mode"), sized to the system's small-icon size. The
/// dot is Ember while recording and grey when stopped.
fn make_icon(recording: bool, light_taskbar: bool) -> Icon {
    use crate::brand;
    // SAFETY: plain metric query (16 px at 100% scaling, 32 at 200%).
    let size = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXSMICON)
    }
    .clamp(16, 64) as u32;
    let body = if light_taskbar { brand::DARK_GLYPH } else { brand::LIGHT };
    let dot = match (recording, light_taskbar) {
        (true, _) => brand::EMBER,
        (false, true) => brand::MUTED_ON_LIGHT,
        (false, false) => brand::MUTED,
    };
    Icon::from_rgba(brand::glyph_rgba(size, body, dot), size, size).expect("valid icon")
}

impl Tray {
    pub fn new(events: Sender<Event>) -> Result<Tray> {
        // Left-click on the icon opens the window; right-click shows the
        // menu (posted: opening it switches windows, and that shouldn't
        // happen inside the tray library's own window procedure).
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            let TrayIconEvent::Click { button, button_state: MouseButtonState::Up, rect, .. } = e else { return };
            match button {
                MouseButton::Left => {
                    let _ = events.send(Event::Tray(TrayAction::OpenTrimmer));
                }
                MouseButton::Right => {
                    let (left, top) = (rect.position.x as i32, rect.position.y as i32);
                    post_to_main(MainRequest::OpenTrayMenu(RECT {
                        left,
                        top,
                        right: left + rect.size.width as i32,
                        bottom: top + rect.size.height as i32,
                    }));
                }
                MouseButton::Middle => {}
            }
        }));

        let idle_icon = make_icon(false, crate::win::taskbar_is_light());
        let icon = TrayIconBuilder::new()
            .with_tooltip("Snag")
            .with_icon(idle_icon.clone())
            .build()?;
        Ok(Tray {
            icon,
            icons: Default::default(),
        })
    }

    /// Updates icon and tooltip.
    pub fn update(&self, recording: bool, tooltip: &str) {
        let light = crate::win::taskbar_is_light();
        let icon = self.icons.borrow_mut().entry((recording, light)).or_insert_with(|| make_icon(recording, light)).clone();
        let _ = self.icon.set_icon(Some(icon));
        // Windows limits tray tooltips to 127 characters.
        let tip: String = tooltip.chars().take(127).collect();
        let _ = self.icon.set_tooltip(Some(tip));
    }
}
