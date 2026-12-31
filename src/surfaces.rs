//! Presentation changes never open a new media or seek the current one.
use crate::{AppWindow, MiniWindow, PlayerAction, Request};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, Model, PhysicalPosition,
    winit_030::{
        EventResult, WinitWindowAccessor,
        winit::{
            event::{ElementState, WindowEvent},
            keyboard::{Key, NamedKey},
        },
    },
};
use std::{cell::Cell, sync::mpsc::Sender};

#[derive(Default)]
struct Fullscreen {
    restore_maximized: Cell<bool>,
}

impl Fullscreen {
    fn set(&self, window: &slint::Window, enter: bool) {
        if enter == window.is_fullscreen() {
            return;
        }
        // winit's Windows WM_NCCALCSIZE uses rcWork (taskbar excluded)
        // for an undecorated maximized HWND. Leave maximize first, in a
        // separate native window update, before requesting borderless mode.
        if enter && cfg!(windows) {
            let maximized = window
                .with_winit_window(|native| native.is_maximized())
                .unwrap_or_else(|| window.is_maximized());
            self.restore_maximized.set(maximized);
            if maximized {
                window.set_maximized(false);
                window.with_winit_window(|native| {
                    if native.is_maximized() {
                        native.set_maximized(false);
                    }
                });
            }
        }
        window.set_fullscreen(enter);
        if !enter && self.restore_maximized.replace(false) {
            window.set_maximized(true);
        }
    }
}

fn update(app: &AppWindow, mini: &MiniWindow) {
    mini.set_frame(app.get_player_frame());
    mini.set_caption(app.get_caption());
    mini.set_backdrop(app.get_player_backdrop());
    mini.set_lighting(app.get_lighting());
    mini.set_info(app.get_playback());
    mini.set_has_previous(app.get_has_previous());
    mini.set_has_next(app.get_has_next());
    mini.set_error(app.get_player_error());
    mini.set_audio_count(app.get_audio_tracks().row_count() as i32);
    mini.set_sub_count(app.get_subtitle_tracks().row_count() as i32);
}

fn restore(app: &AppWindow, mini: &MiniWindow, focus: bool) {
    mini.invoke_deactivate();
    let _ = mini.hide();
    mini.set_frame(Image::default());
    mini.set_backdrop(Image::default());
    app.invoke_attach();
    if focus {
        let w = app.window();
        if w.is_minimized() {
            w.set_minimized(false);
        }
        w.with_winit_window(|native| native.focus_window());
    }
}

fn detach(app: &AppWindow, mini: &MiniWindow) {
    update(app, mini);
    if let Err(e) = mini.show() {
        eprintln!("Mini player: {e}");
        return;
    }
    app.invoke_detach();
    mini.invoke_activate();
    // Use physical coordinates on the current monitor, including negative
    // origins. Leave room for the taskbar/Dock on its bottom edge.
    if let Some(Some(screen)) = app
        .window()
        .with_winit_window(|native| native.current_monitor())
    {
        let origin = screen.position();
        let size = screen.size();
        let scale = screen.scale_factor();
        let window = mini.window();
        let pic = window.size();
        let x = origin.x + (size.width as i32 - pic.width as i32 - (24. * scale) as i32).max(0);
        let y = origin.y + (size.height as i32 - pic.height as i32 - (82. * scale) as i32).max(0);
        window.set_position(PhysicalPosition::new(x, y));
    }
}

// Handle media keys that are delivered to the focused window by the OS.
// Regular shortcuts use PlayerKeys and never consume text in the search bar.
fn media_keys(window: &slint::Window, app: &AppWindow, mini: bool) {
    let weak = app.as_weak();
    window.on_winit_window_event(move |_, event| {
        if !mini
            && let WindowEvent::Focused(focused) = event
            && let Some(app) = weak.upgrade()
        {
            app.set_library_focused(*focused);
        }
        let WindowEvent::KeyboardInput { event, .. } = event else {
            return EventResult::Propagate;
        };
        let Key::Named(key) = event.logical_key else {
            return EventResult::Propagate;
        };
        let Some(app) = weak.upgrade() else {
            return EventResult::Propagate;
        };
        if !app.get_in_player()
            || app.get_translating()
            || app.get_taking_notes()
            || app.get_refining()
            || app.get_pip() != mini
            || event.state != ElementState::Pressed
            || event.repeat
        {
            return EventResult::Propagate;
        }
        let action = match key {
            NamedKey::MediaPlayPause => PlayerAction::Toggle,
            NamedKey::MediaPlay if !app.get_playback().playing => PlayerAction::Toggle,
            NamedKey::MediaPause if app.get_playback().playing => PlayerAction::Toggle,
            NamedKey::MediaTrackNext => PlayerAction::Next,
            NamedKey::MediaTrackPrevious => PlayerAction::Previous,
            NamedKey::MediaStop | NamedKey::BrowserBack => PlayerAction::Back,
            _ => return EventResult::Propagate,
        };
        app.invoke_control(action, 0.);
        EventResult::PreventDefault
    });
}

pub fn bind(app: &AppWindow, mini: &MiniWindow, tx: Sender<Request>) {
    let weak = app.as_weak();
    mini.on_margins_changed(move |shown| {
        if let Some(app) = weak.upgrade() {
            app.set_mini_margins(shown);
        }
    });
    let full = Fullscreen::default();
    let main = app.as_weak();
    app.on_native_fullscreen(move |enter| {
        if let Some(app) = main.upgrade() {
            full.set(app.window(), enter);
        }
    });
    let (main, pop) = (app.as_weak(), mini.as_weak());
    app.on_control(move |op, value| {
        let (Some(app), Some(mini)) = (main.upgrade(), pop.upgrade()) else {
            return;
        };
        match op {
            PlayerAction::Fullscreen if app.get_in_player() => {
                let enter = !app.get_video_fullscreen();
                if app.get_pip() {
                    restore(&app, &mini, true);
                } else if app.get_docked() {
                    app.invoke_attach();
                }
                app.invoke_set_video_fullscreen(enter);
            }
            PlayerAction::Dock => {
                // The fullscreen exit button is available before the first frame.
                if app.get_in_player() && (app.get_has_frame() || app.get_video_fullscreen()) {
                    if app.get_pip() {
                        restore(&app, &mini, true);
                    }
                    app.invoke_dock();
                }
            }
            PlayerAction::Pip if app.get_pip() => restore(&app, &mini, true),
            PlayerAction::Pip => {
                if app.get_in_player() && app.get_has_frame() {
                    detach(&app, &mini);
                }
            }
            _ => {
                let _ = tx.send(Request::Control(op, value));
            }
        }
    });
    let (main, pop) = (app.as_weak(), mini.as_weak());
    app.on_sync_mini(move || {
        if let (Some(app), Some(mini)) = (main.upgrade(), pop.upgrade()) {
            if app.get_in_player() {
                update(&app, &mini);
            } else {
                restore(&app, &mini, false);
            }
        }
    });
    let main = app.as_weak();
    mini.on_control(move |op, value| {
        if let Some(w) = main.upgrade()
            && w.get_pip()
        {
            w.invoke_control(op, value);
        }
    });
    let main = app.as_weak();
    mini.window().on_close_requested(move || {
        if let Some(w) = main.upgrade()
            && w.get_pip()
        {
            w.invoke_control(PlayerAction::Back, 0.);
        }
        CloseRequestResponse::HideWindow
    });
    let pop = mini.as_weak();
    app.window().on_close_requested(move || {
        if let Some(mini) = pop.upgrade()
            && mini.window().is_visible()
        {
            let _ = mini.hide();
        }
        CloseRequestResponse::HideWindow
    });
    media_keys(app.window(), app, false);
    media_keys(mini.window(), app, true);
}
