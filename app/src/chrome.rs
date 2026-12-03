//! The window's title bar. On macOS the system one is hidden: the traffic lights sit at the left of the app's
//! own top bar, which then moves and zooms the window the way a title bar does. Elsewhere the system title bar
//! stays and the top bar is only the app's.

use egui::{Context, PointerButton, Rect, Sense, Ui, ViewportCommand};

/// Height of the app's top bar when the system draws the title bar.
pub const BAR_HEIGHT: f32 = 40.0;

/// Where the traffic lights are, in points from the window's top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lights {
    /// Right edge of the zoom button.
    pub right: f32,
    /// Height of the title bar area the lights are centred in.
    pub height: f32,
}

#[derive(Default)]
pub struct Chrome {
    #[cfg(target_os = "macos")]
    window: Option<objc2::rc::Retained<objc2_app_kit::NSWindow>>,
    /// Stands in for the traffic lights in tests, which have no window.
    #[cfg(test)]
    pub fake_lights: Option<Lights>,
}

impl Chrome {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Chrome {
        #[cfg(target_os = "macos")]
        {
            let chrome = Chrome {
                window: mac::hide_title_bar(cc),
                #[cfg(test)]
                fake_lights: None,
            };
            tracing::debug!("traffic lights: {:?}", chrome.window.as_deref().and_then(mac::lights));
            chrome
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cc;
            Chrome::default()
        }
    }

    /// The traffic lights the top bar makes room for, if they're showing (not in full screen).
    pub fn lights(&self, ctx: &Context) -> Option<Lights> {
        if ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) {
            return None;
        }
        #[cfg(test)]
        if self.fake_lights.is_some() {
            return self.fake_lights;
        }
        #[cfg(target_os = "macos")]
        if let Some(w) = &self.window {
            return mac::lights(w);
        }
        None
    }

    /// The top bar's height.
    pub fn bar_height(&self, ctx: &Context) -> f32 {
        self.lights(ctx).map_or(BAR_HEIGHT, |l| l.height.max(BAR_HEIGHT))
    }

    /// Makes the empty parts of `rect` move the window when dragged and zoom it when double-clicked, as the
    /// system title bar did. Call before adding the bar's buttons and tabs, so they stay on top of it.
    pub fn title_bar_area(&self, ui: &mut Ui, rect: Rect) {
        if !self.is_custom() {
            return;
        }
        let resp = ui.interact(rect, ui.scope_id().with("title-bar"), Sense::click_and_drag());
        if resp.drag_started_by(PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if resp.double_clicked() {
            self.double_click(ui.ctx());
        }
    }

    fn is_custom(&self) -> bool {
        #[cfg(target_os = "macos")]
        return self.window.is_some();
        #[cfg(not(target_os = "macos"))]
        false
    }

    fn double_click(&self, ctx: &Context) {
        #[cfg(target_os = "macos")]
        if let Some(w) = &self.window {
            mac::double_click(w);
            return;
        }
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSTitlebarSeparatorStyle, NSToolbar, NSView, NSWindow, NSWindowButton, NSWindowToolbarStyle};
    use objc2_foundation::{NSUserDefaults, ns_string};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::Lights;

    /// The window's content already runs under the title bar (see `main`); an empty toolbar makes the bar as
    /// tall as the app's top bar and centres the traffic lights in it.
    pub fn hide_title_bar(cc: &eframe::CreationContext<'_>) -> Option<Retained<NSWindow>> {
        let mtm = MainThreadMarker::new()?;
        let RawWindowHandle::AppKit(handle) = cc.window_handle().ok()?.as_raw() else { return None };
        // SAFETY: AppKit handles point at the window's content view, which lives as long as the window.
        let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
        let window = view.window()?;
        window.setToolbar(Some(&NSToolbar::new(mtm)));
        window.setToolbarStyle(NSWindowToolbarStyle::UnifiedCompact);
        window.setTitlebarSeparatorStyle(NSTitlebarSeparatorStyle::None);
        Some(window)
    }

    pub fn lights(window: &NSWindow) -> Option<Lights> {
        let zoom = window.standardWindowButton(NSWindowButton::ZoomButton)?;
        if zoom.isHidden() {
            return None;
        }
        // Window coordinates: origin at the bottom left.
        let r = zoom.convertRect_toView(zoom.bounds(), None);
        let height = window.frame().size.height - window.contentLayoutRect().size.height;
        Some(Lights { right: (r.origin.x + r.size.width) as f32, height: height as f32 })
    }

    /// What the system does on a title bar double-click: zoom, minimise, or nothing (System Settings › Desktop
    /// & Dock).
    pub fn double_click(window: &NSWindow) {
        let action = NSUserDefaults::standardUserDefaults().stringForKey(ns_string!("AppleActionOnDoubleClick"));
        match action.map(|a| a.to_string()).as_deref() {
            Some("Minimize") => window.miniaturize(None),
            Some("None") => {}
            _ => window.zoom(None),
        }
    }
}
