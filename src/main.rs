#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod backdrop;
mod cards;
mod hover;
mod library;
mod picker;
mod playback;
mod share;
mod surfaces;
mod timeline;
mod translation;
mod updates;
mod volume_events;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;

use cards::Cards;
use local_video_library::{
    config::AppPaths,
    db::{DisplaySettings, FeedQuery, PreviewSettings, Sort},
    scanner::worker::IndexEvent,
};
use slint::{ComponentHandle, ModelRc};
use std::sync::mpsc;

enum Request {
    Play(i64),
    FrameReady,
    Catalog(library::catalog::Scope, Box<library::catalog::Response>),
    Note(playback::notes::Event),
    Translation(translation::Event),
    RemoveVot(u64, String, bool, bool, bool),
    VotRemoved(u64, i64, bool, bool, Result<usize, &'static str>),
    FollowingPage(u64, usize, std::sync::Weak<()>),
    FollowingPreview(u64, i64, std::sync::Weak<str>),
    PlayFollowing(u64, i64),
    Hover(Option<i64>),
    HoverSeek(i64, f32, i32),
    HoverToggle(i64, PreviewControl),
    PreviewSettings(PreviewSettings),
    Display(DisplaySettings),
    Manage(library::manage::Command),
    Downloaded(Box<library::download::Finish>),
    CancelDownload,
    Rescan,
    Control(PlayerAction, f32),
    Backdrop(bool),
    Viewport(u32, u32),
    CompactOutput(bool),
    PipOutput(Option<(u32, u32)>),
    Filter(FeedQuery),
    Page(u64, usize, std::sync::Weak<()>),
    Reorder(u64, Vec<(usize, std::sync::Weak<()>)>),
    Preview(u64, i64, std::sync::Weak<str>),
    Prioritize(u64, i64),
    Refresh(u64, i64),
    Index(u64, IndexEvent),
    Browse(i32),
    Toggle,
    Check,
    Quit,
}

// A system VLC installation can export its own plug-in directory. Keep the
// guard in the loader as well, including for direct users of the library.
fn isolate_vlc_plugins() -> std::io::Result<()> {
    if std::env::var_os("VLC_PLUGIN_PATH").is_none_or(|value| value.is_empty()) {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        use std::{os::unix::process::CommandExt, process::Command};
        // Replace this process before opening a database or creating the UI.
        // Mutating the environment of a running Unix process is not thread safe.
        Err(Command::new(std::env::current_exe()?)
            .args(std::env::args_os().skip(1))
            .env_remove("VLC_PLUGIN_PATH")
            .exec())
    }
    #[cfg(windows)]
    {
        // SAFETY: Rust guarantees process-local remove_var is safe on Windows.
        unsafe { std::env::remove_var("VLC_PLUGIN_PATH") };
        Ok(())
    }
}

fn apply_display(
    w: &AppWindow,
    settings: DisplaySettings,
) -> Result<(), slint::SelectBundledTranslationError> {
    use local_video_library::locale;
    let russian = match settings.language {
        1 => true,
        2 => false,
        _ => locale::system_russian(),
    };
    slint::select_bundled_translation(if russian { "ru" } else { "en" })?;
    locale::set_russian(russian);
    w.set_language(settings.language);
    w.set_theme_mode(settings.theme);
    w.set_show_paths(settings.show_paths);
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if updates::bootstrap()? {
        return Ok(());
    }
    isolate_vlc_plugins()?;
    // Let AppKit keep the traffic lights, dragging, and native fullscreen.
    // The content view, including video, extends behind the transparent bar.
    #[cfg(target_os = "macos")]
    {
        use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
        slint::BackendSelector::new()
            .with_winit_window_attributes_hook(|attrs| {
                attrs
                    .with_fullsize_content_view(true)
                    .with_titlebar_transparent(true)
                    .with_title_hidden(true)
            })
            .select()?;
    }
    let window = AppWindow::new()?;
    window.set_windows_controls(cfg!(windows));
    let (tx, rx) = mpsc::channel::<Request>();
    window.set_cards(ModelRc::new(Cards::new(tx.clone())));
    window.set_queue(ModelRc::new(Cards::following(tx.clone())));
    let weak = window.as_weak();
    window.on_play_following(move |key| {
        if let (Some(w), Ok(id)) = (weak.upgrade(), key.parse::<i64>()) {
            Cards::with_following(&w, |m| m.choose(id));
        }
    });
    let hover = tx.clone();
    window.on_hover_video(move |key| {
        let _ = hover.send(Request::Hover(key.parse().ok()));
    });
    let seek = tx.clone();
    window.on_hover_seek(move |key, fraction, serial| {
        if let Ok(id) = key.parse() {
            let _ = seek.send(Request::HoverSeek(id, fraction, serial));
        }
    });
    let toggle = tx.clone();
    window.on_hover_toggle(move |key, control| {
        if let Ok(id) = key.parse() {
            let _ = toggle.send(Request::HoverToggle(id, control));
        }
    });
    let settings = tx.clone();
    window.on_save_preview_settings(move |autoplay, history| {
        let _ = settings.send(Request::PreviewSettings(PreviewSettings {
            autoplay,
            history,
        }));
    });
    let rescan = tx.clone();
    window.on_rescan(move || {
        let _ = rescan.send(Request::Rescan);
    });
    let output = tx.clone();
    window.on_viewport(move |w, h| {
        if w > 0 && h > 0 {
            let _ = output.send(Request::Viewport(w as u32, h as u32));
        }
    });
    let play = tx.clone();
    let view = window.as_weak();
    window.on_play(move |key| {
        if let Some(ui) = view.upgrade() {
            let size = ui.window().size();
            ui.invoke_viewport(size.width as i32, size.height as i32);
        }
        if let Ok(id) = key.parse::<i64>() {
            let _ = play.send(Request::Play(id));
        }
    });
    let mini = MiniWindow::new()?;
    library::manage::bind(&window, tx.clone());
    let cancel = tx.clone();
    window.on_cancel_download(move || {
        let _ = cancel.send(Request::CancelDownload);
    });
    playback::notes::bind(&window, tx.clone());
    translation::bind(&window, tx.clone());
    surfaces::bind(&window, &mini, tx.clone());
    let output = tx.clone();
    window.on_compact_output(move |compact| {
        let _ = output.send(Request::CompactOutput(compact));
    });
    let output = tx.clone();
    mini.on_output_size(move |width, height| {
        let pixels = (width > 0 && height > 0).then_some((width as u32, height as u32));
        let _ = output.send(Request::PipOutput(pixels));
    });
    let backdrop = tx.clone();
    window.on_backdrop_needed(move |needed| {
        let _ = backdrop.send(Request::Backdrop(needed));
    });
    let queries = tx.clone();
    window.on_query(move |tab, dir, search, order| {
        let _ = queries.send(Request::Filter(FeedQuery {
            search: search.to_string(),
            rel_dir: (tab == 1).then(|| dir.to_string()),
            continuing: tab == 2,
            sort: match order {
                SortOrder::Date => Sort::Added,
                SortOrder::Title => Sort::Title,
                SortOrder::Shortest => Sort::Shortest,
                SortOrder::Longest => Sort::Longest,
            },
            ..Default::default()
        }));
    });
    let pause = tx.clone();
    window.on_toggle_pause(move || {
        let _ = pause.send(Request::Toggle);
    });
    let browse = tx.clone();
    window.on_browse(move |index| {
        let _ = browse.send(Request::Browse(index));
    });
    let check = tx.clone();
    window.on_check_volume(move || {
        let _ = check.send(Request::Check);
    });

    apply_display(&window, DisplaySettings::default())?;
    window.set_opening_library(true);
    let display = tx.clone();
    let weak = window.as_weak();
    window.on_save_display(move |language, theme, show_paths| {
        let value = DisplaySettings {
            language,
            theme,
            show_paths,
        };
        if let Some(w) = weak.upgrade() {
            let failed =
                apply_display(&w, value).is_err() || display.send(Request::Display(value)).is_err();
            w.set_preview_settings_error(failed);
        }
    });
    let updater = updates::bind(&window);
    window.show()?;
    // Opening the registry can migrate the entire old catalogue. Leave the
    // event loop free to paint, resize or close the shell in the meantime.
    let weak = window.as_weak();
    let requests = tx.clone();
    let (wake, ready) = mpsc::channel();
    let close = wake.clone();
    let service = std::thread::Builder::new()
        .name("library-views".into())
        .spawn(move || -> Result<(), String> {
            let opened = AppPaths::resolve()
                .map_err(|e| e.to_string())
                .and_then(|paths| {
                    library::Library::open(paths, requests, weak.clone()).map_err(|e| e.to_string())
                });
            let library = opened.inspect_err(|_| {
                let _ = weak.upgrade_in_event_loop(|w| w.set_open_failed(true));
            })?;
            let display = library.display;
            if weak
                .upgrade_in_event_loop(move |w| {
                    let ok = apply_display(&w, display).is_ok();
                    if ok {
                        w.set_opening_library(false);
                        updates::startup(&w);
                    } else {
                        w.set_open_failed(true);
                    }
                    let _ = wake.send(ok);
                })
                .is_ok()
                && ready.recv() == Ok(true)
            {
                library.run(rx);
            }
            Ok(())
        })?;
    // A damaged catalogue must not prevent recovery of a temporary Disk share.
    translation::maintenance(&window);
    let _events = volume_events::listen(tx.clone());
    let result = slint::run_event_loop();
    // Closing before the settings callback runs must also release the worker.
    let _ = close.send(false);
    let _ = tx.send(Request::Quit);
    let library_result = service.join();
    translation::finish_background_jobs();
    library_result.map_err(|_| "Library thread panicked")??;
    result?;
    updater.shutdown()?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};

    #[test]
    fn library_controls_and_video_layout() {
        use slint::platform::{
            self, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        };
        use slint::{ComponentHandle, LogicalPosition, LogicalSize};
        use std::rc::Rc;

        // Advance the frame clock explicitly so no animation depends on host load.
        struct TestPlatform(Rc<std::cell::Cell<u64>>, Rc<std::cell::RefCell<String>>);
        impl Platform for TestPlatform {
            fn clipboard_text(&self, _: platform::Clipboard) -> Option<String> {
                Some(self.1.borrow().clone())
            }
            fn set_clipboard_text(&self, text: &str, _: platform::Clipboard) {
                *self.1.borrow_mut() = text.to_string();
            }
            fn duration_since_start(&self) -> std::time::Duration {
                std::time::Duration::from_millis(self.0.get())
            }

            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        let clock = Rc::new(std::cell::Cell::new(0));
        let clipboard = Rc::new(std::cell::RefCell::new(String::new()));
        platform::set_platform(Box::new(TestPlatform(clock.clone(), clipboard.clone()))).unwrap();
        let advance = |ms| {
            clock.set(clock.get() + ms);
            platform::update_timers_and_animations();
        };
        let ui = super::AppWindow::new().unwrap();
        ui.set_theme_mode(1);
        let weak = ui.as_weak();
        ui.on_save_display(move |language, theme, paths| {
            let w = weak.unwrap();
            slint::select_bundled_translation(if language == 1 { "ru" } else { "en" }).unwrap();
            w.set_language(language);
            w.set_theme_mode(theme);
            w.set_show_paths(paths);
        });
        ui.invoke_copy_path("/Видео/Моя папка/1.mp4".into());
        assert_eq!(clipboard.borrow().as_str(), "/Видео/Моя папка/1.mp4");
        ui.set_source_name("Кино".into());
        ui.set_working(true);
        ui.set_scanning(true);
        let weak = ui.as_weak();
        ui.on_toggle_pause(move || {
            let ui = weak.unwrap();
            ui.set_paused(!ui.get_paused());
        });
        ui.show().unwrap();
        let window = ui.window();
        window.set_size(LogicalSize::new(1220., 812.));
        let click = |x, y| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        click(610., 382.); // Center of the ring.
        assert!(ui.get_paused());
        click(610., 517.); // Former standalone button.
        assert!(ui.get_paused());
        click(658., 382.); // Outer dots are part of the same target.
        assert!(!ui.get_paused());
        ui.set_scanning(false);
        ui.set_loading(false);
        click(938., 172.); // Compact ring beside the sort button.
        assert!(ui.get_paused());
        click(938., 172.);
        assert!(!ui.get_paused());
        ui.set_working(false);
        click(938., 172.);
        assert!(!ui.get_paused());

        check_overlay_motion(&ui, &advance, &click);

        // Download to a chosen folder, return to the feed, reopen and cancel.
        let weak = ui.as_weak();
        ui.on_manage(move |op, _, path, value| {
            let w = weak.unwrap();
            match op {
                super::FileAction::Prepare => {
                    w.set_selectable_destination(true);
                    w.set_destination("Загрузки".into());
                    w.set_download_install(true);
                    w.invoke_folders_ready();
                }
                super::FileAction::InstallDownload => {
                    assert_eq!(path, "Загрузки");
                    assert_eq!(value, "https://youtu.be/abcd");
                    w.invoke_download_started();
                }
                _ => panic!("unexpected download command"),
            }
        });
        let weak = ui.as_weak();
        ui.on_cancel_download(move || weak.unwrap().invoke_download_finished("".into(), false));
        click(1061., 57.);
        advance(20);
        assert_eq!(ui.get_file_dialog(), super::FileAction::Download);
        for c in "https://youtu.be/typed".chars() {
            window.dispatch_event(WindowEvent::KeyPressed {
                text: c.to_string().into(),
            });
            window.dispatch_event(WindowEvent::KeyReleased {
                text: c.to_string().into(),
            });
        }
        click(818., 232.); // Clear the typed URL.
        *clipboard.borrow_mut() = "https://youtu.be/abcd".into();
        click(818., 232.); // Paste without a keyboard shortcut.
        click(723., 615.);
        advance(20);
        assert!(ui.get_download_active() && ui.get_download_open());
        click(715., 455.);
        assert!(!ui.get_download_open() && ui.get_download_active());
        click(1061., 57.);
        assert!(ui.get_download_open());
        click(460., 455.);
        assert!(!ui.get_download_open() && !ui.get_download_active());
        assert_eq!(ui.get_file_dialog(), super::FileAction::Idle);
        let searches = Rc::new(std::cell::RefCell::new(Vec::new()));
        let events = searches.clone();
        let last_order = Rc::new(std::cell::Cell::new(super::SortOrder::Date));
        let order_changed = last_order.clone();
        ui.on_query(move |tab, _, search, order| {
            order_changed.set(order);
            events.borrow_mut().push((tab, search.to_string()));
        });
        click(600., 58.);
        for key in ["f", "i", "l", "m"] {
            let text = key.into();
            window.dispatch_event(WindowEvent::KeyPressed { text });
            window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        }
        assert_eq!(ui.get_search(), "film");
        assert!(searches.borrow().is_empty());
        advance(190);
        assert_eq!(&*searches.borrow(), &[(0, "film".to_string())]);
        window.dispatch_event(WindowEvent::KeyPressed { text: "s".into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: "s".into() });
        click(610., 118.);
        assert_eq!(searches.borrow()[1], (1, "films".to_string()));
        advance(190);
        assert_eq!(searches.borrow().len(), 2);
        ui.set_search("".into());
        click(600., 58.);
        for key in ["а", "л", "ь", "ш"] {
            window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        }
        assert_eq!(ui.get_search(), "альш");
        assert!(!window.is_fullscreen() && !ui.get_pip());
        ui.set_search("".into());

        for (x, section) in [(610., 1), (770., 2), (450., 0)] {
            click(x, 118.);
            assert_eq!(ui.get_section(), section);
        }
        check_section_drag(&ui, &advance, || searches.borrow().len());
        click(1080., 172.);
        click(1050., 270.);
        use super::SortOrder;
        assert_eq!(last_order.get(), SortOrder::Title);
        click(1080., 172.);
        click(1050., 350.);
        assert_eq!(last_order.get(), SortOrder::Shortest);
        click(610., 118.);
        assert_eq!(last_order.get(), SortOrder::Shortest);
        click(770., 118.);
        assert_eq!(last_order.get(), SortOrder::Date);
        click(1080., 172.);
        click(1050., 395.);
        assert_eq!(last_order.get(), SortOrder::Longest);
        click(450., 118.);
        assert_eq!(last_order.get(), SortOrder::Shortest);
        click(1080., 172.);
        click(1050., 225.);
        assert_eq!(last_order.get(), SortOrder::Date);
        click(1165., 58.);
        assert!(ui.get_choosing());
        ui.set_choosing(false);

        // Updating Frame from settings must not affect indexing.
        let weak = ui.as_weak();
        ui.on_check_updates(move || {
            let ui = weak.unwrap();
            assert!(!ui.get_checking_updates());
            ui.set_checking_updates(true);
        });
        click(1113., 58.);
        assert!(ui.get_preview_settings_open() && !ui.get_updates_open());
        click(1110., 166.); // English
        click(1110., 214.); // Light
        click(1145., 276.);
        advance(190);
        assert_eq!(
            (ui.get_language(), ui.get_theme_mode(), ui.get_show_paths()),
            (2, 2, false)
        );
        assert!(window.take_snapshot().unwrap().as_slice()[0].r > 225);
        click(1010., 166.); // Russian
        click(1010., 214.); // Dark
        click(1145., 276.);
        advance(190);
        assert_eq!(
            (ui.get_language(), ui.get_theme_mode(), ui.get_show_paths()),
            (1, 1, true)
        );
        assert!(window.take_snapshot().unwrap().as_slice()[0].r < 40);
        click(970., 421.);
        assert!(ui.get_updates_open());
        click(773., 117.);
        assert!(ui.get_preview_settings_open() && !ui.get_updates_open());
        click(970., 421.);
        click(945., 377.);
        assert!(ui.get_checking_updates());
        click(945., 377.); // A second click while busy is ignored.
        assert!(!ui.get_paused());
        ui.set_checking_updates(false);
        ui.set_new_version("2.0.0".into());
        ui.set_update_status(super::UpdateStatus::Available);
        let installed = Rc::new(std::cell::Cell::new(0));
        let actions = installed.clone();
        let weak = ui.as_weak();
        ui.on_install_update(move || {
            actions.set(actions.get() + 1);
            weak.unwrap().set_installing(true);
        });
        click(1090., 377.);
        assert_eq!(installed.get(), 1);
        click(1090., 377.);
        click(620., 300.);
        assert_eq!(installed.get(), 1);
        assert!(ui.get_updates_open());
        ui.set_installing(false);
        ui.set_new_version("".into());
        click(620., 300.);
        assert!(!ui.get_updates_open());
        check_card_highlight(&ui, advance);
        check_inline_preview(&ui, advance);

        // The first card of row two moves as the grid grows, up to five columns.
        let cards: Vec<_> = (1..=6)
            .map(|id| super::VideoData {
                key: id.to_string().into(),
                ..Default::default()
            })
            .collect();
        ui.set_cards(cards.as_slice().into());
        let selected = Rc::new(std::cell::Cell::new(0));
        let result = selected.clone();
        ui.on_play(move |key| result.set(key.parse::<i32>().unwrap()));
        for (width, first_on_second_row) in
            [(760., 3), (1024., 4), (1220., 5), (1920., 6), (2560., 6)]
        {
            window.set_size(LogicalSize::new(width, 812.));
            window.take_snapshot().unwrap();
            click(80., 590.);
            assert_eq!(selected.take(), first_on_second_row, "window width {width}");
        }
        ui.set_cards(Default::default());
        window.set_size(LogicalSize::new(760., 520.));
        for (x, section) in [(380., 1), (520., 2), (240., 0)] {
            click(x, 118.);
            assert_eq!(ui.get_section(), section);
        }
        ui.set_source_name("".into());
        click(663., 58.);
        assert!(ui.get_preview_settings_open());
        click(550., 421.);
        assert!(ui.get_updates_open());
        click(707., 117.);
        assert!(!ui.get_updates_open());
        check_player_layout(&ui, advance);
        ui.hide().unwrap();
    }

    fn check_overlay_motion(
        ui: &super::AppWindow,
        advance: &impl Fn(u64),
        click: &impl Fn(f32, f32),
    ) {
        use slint::{
            ComponentHandle,
            platform::{Key, WindowEvent},
        };
        let window = ui.window();
        let sample = |delay, x: usize, y: usize| {
            advance(delay);
            window.take_snapshot().unwrap().as_slice()[y * 1220 + x].r
        };
        let escape = || {
            window.dispatch_event(WindowEvent::KeyPressed {
                text: Key::Escape.into(),
            });
            window.dispatch_event(WindowEvent::KeyReleased {
                text: Key::Escape.into(),
            });
        };

        // The selected theme segment must actually fade in and out.
        let header = |delay| sample(delay, 981, 211);
        let idle = header(250);
        click(1113., 58.);
        let _ = header(1);
        let opening = header(35);
        let shown = header(200);
        assert!(
            idle < opening && opening < shown,
            "{idle} → {opening} → {shown}"
        );
        // The panel background must remain opaque throughout both page changes.
        let panel = |delay| sample(delay, 1030, 120);
        let background = panel(0);
        click(970., 421.);
        assert!(ui.get_updates_open());
        assert_eq!(panel(1), background);
        assert_eq!(panel(80), background);
        click(773., 117.);
        assert!(ui.get_preview_settings_open());
        assert_eq!(panel(1), background);
        assert_eq!(header(200), shown);
        click(1156., 117.);
        assert!(!ui.get_preview_settings_open());
        let first = header(1);
        let closing = header(28);
        assert!(
            idle < closing && closing < shown,
            "{shown} → {first} → {closing} → {idle}"
        );
        assert_eq!(header(140), idle);

        // The folder picker dims the library, then releases input immediately
        // on Escape, even if its exit has not finished painting.
        let backdrop = |delay| sample(delay, 64, 680);
        let clear = backdrop(0);
        click(1165., 58.);
        assert!(ui.get_choosing());
        let _ = backdrop(1);
        let dimming = backdrop(45);
        let dimmed = backdrop(200);
        assert!(
            clear > dimming && dimming > dimmed,
            "{clear} → {dimming} → {dimmed}"
        );
        escape();
        assert!(!ui.get_choosing());
        let _ = backdrop(1);
        let brightening = backdrop(28);
        assert!(dimmed < brightening && brightening < clear);
        click(1113., 58.);
        assert!(ui.get_preview_settings_open());
        assert_eq!(backdrop(1), clear);
        escape();
        assert!(!ui.get_preview_settings_open());
        assert_eq!(header(250), idle);
    }

    fn check_section_drag(
        ui: &super::AppWindow,
        advance: &impl Fn(u64),
        queries: impl Fn() -> usize,
    ) {
        use slint::{
            ComponentHandle, LogicalPosition,
            platform::{Key, PointerEventButton, WindowEvent},
        };
        let window = ui.window();
        let button = PointerEventButton::Left;
        let move_to = |x| {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, 118.),
            })
        };
        let down = |x| {
            move_to(x);
            window.dispatch_event(WindowEvent::PointerPressed {
                position: LogicalPosition::new(x, 118.),
                button,
            });
        };
        let up = |x, y| {
            window.dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(x, y),
                button,
            })
        };
        let frame = |delay| {
            advance(delay);
            window.take_snapshot().unwrap()
        };
        let initial = queries();
        let at = |x: usize, y: usize| y * 1220 + x;
        let idle = frame(250);
        // Hold off-centre, cross two boundaries and reverse before release.
        down(477.);
        frame(1);
        let short = frame(90);
        frame(50);
        let held = frame(185);
        assert_eq!(idle.as_slice()[at(450, 95)], short.as_slice()[at(450, 95)]);
        assert_ne!(idle.as_slice()[at(450, 95)], held.as_slice()[at(450, 95)]);
        move_to(565.);
        let between = frame(1);
        assert_ne!(
            held.as_slice()[at(580, 95)],
            between.as_slice()[at(580, 95)]
        );
        move_to(797.);
        let last = frame(1);
        assert_ne!(idle.as_slice()[at(770, 95)], last.as_slice()[at(770, 95)]);
        move_to(628.);
        frame(1);
        assert_eq!((ui.get_section(), queries()), (0, initial));
        up(628., 118.);
        assert_eq!((ui.get_section(), queries()), (1, initial + 1));
        frame(1);
        let snapped = frame(240);
        assert_eq!(
            snapped.as_slice()[at(550, 118)],
            idle.as_slice()[at(390, 118)]
        );
        // Cancellation must not reset a nested folder or refresh its model.
        ui.set_directory("nested".into());
        down(610.);
        move_to(770.);
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        });
        window.dispatch_event(WindowEvent::KeyReleased {
            text: Key::Escape.into(),
        });
        up(770., 118.);
        assert_eq!(ui.get_directory().as_str(), "nested", "escape");
        down(610.);
        move_to(450.);
        ui.set_library_focused(false);
        advance(1);
        ui.set_library_focused(true);
        up(450., 118.);
        assert_eq!(ui.get_directory().as_str(), "nested", "focus");
        down(610.);
        move_to(770.);
        up(770., 270.);
        assert_eq!(ui.get_directory().as_str(), "nested", "outside");
        down(610.);
        advance(145);
        up(610., 118.);
        assert_eq!(ui.get_directory().as_str(), "nested");
        assert_eq!((ui.get_section(), queries()), (1, initial + 1));
        // A hold can start on another segment. Preserve the grab offset.
        ui.set_theme_mode(2);
        let light = frame(240);
        down(740.);
        frame(140);
        let raised = frame(185);
        assert_ne!(
            light.as_slice()[at(770, 95)],
            raised.as_slice()[at(770, 95)]
        );
        move_to(680.);
        up(680., 118.);
        assert_eq!((ui.get_section(), queries()), (2, initial + 2));
        assert!(ui.get_directory().is_empty());
        ui.set_theme_mode(1);
        // An immediate swipe also works, including past the end of the bar.
        down(770.);
        move_to(320.);
        up(320., 118.);
        assert_eq!((ui.get_section(), queries()), (0, initial + 3));
    }

    fn check_card_highlight(ui: &super::AppWindow, advance: impl Fn(u64)) {
        use slint::{
            Color, ComponentHandle, Image, LogicalPosition, Rgb8Pixel, SharedPixelBuffer,
            platform::WindowEvent,
        };
        let window = ui.window();
        let move_to = |x, y| {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, y),
            })
        };
        ui.set_preview_autoplay(false);
        let mut pixels = SharedPixelBuffer::new(32, 18);
        pixels.make_mut_slice().fill(Rgb8Pixel::new(193, 26, 34));
        ui.set_cards(
            [
                super::VideoData {
                    key: "1".into(),
                    title: "Тёплый свет".into(),
                    folder: "Кино".into(),
                    ready: true,
                    preview: Image::from_rgb8(pixels),
                    palette: super::CardPalette {
                        surface: Color::from_rgb_u8(40, 20, 20),
                        title: Color::from_rgb_u8(255, 224, 224),
                        detail: Color::from_rgb_u8(220, 164, 164),
                    },
                    ..Default::default()
                },
                super::VideoData {
                    key: "2".into(),
                    ..Default::default()
                },
            ]
            .as_slice()
            .into(),
        );
        move_to(12., 150.);
        advance(340);
        let at = |x: usize, y: usize| y * 1220 + x;
        let panel = at(27, 278);
        let idle = window.take_snapshot().unwrap();
        move_to(102., 381.); // Hovering the caption highlights the whole card.
        advance(1);
        window.take_snapshot().unwrap();
        advance(100);
        let entering = window.take_snapshot().unwrap();
        advance(235);
        let active = window.take_snapshot().unwrap();
        let bg = idle.as_slice()[panel];
        let red = active.as_slice()[panel];
        assert!(red.r > red.g + 15 && red.r < 50, "missing tint {red:?}");
        for (x, y) in [(165, 198), (314, 278), (170, 420)] {
            assert_eq!(active.as_slice()[at(x, y)], red, "border at {x},{y}");
        }
        assert_ne!(entering.as_slice()[at(31, 278)], bg);
        assert_eq!(entering.as_slice()[at(22, 278)], bg);
        // The thumbnail itself should not shift, darken or acquire a play overlay.
        for y in 222..342 {
            let row = at(50, y)..at(288, y);
            assert_eq!(&active.as_slice()[row.clone()], &idle.as_slice()[row]);
        }
        move_to(444., 265.);
        advance(1);
        window.take_snapshot().unwrap();
        advance(210);
        let next = window.take_snapshot().unwrap();
        assert_eq!(next.as_slice()[panel], bg);
        let grey = next.as_slice()[at(322, 278)];
        assert!(grey.r > bg.r && grey.r == grey.b && grey.g == grey.r);
        move_to(12., 150.);
        advance(1);
        advance(340);
        ui.set_cards(Default::default());
    }

    fn check_inline_preview(ui: &super::AppWindow, advance: impl Fn(u64)) {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::{ComponentHandle, Image, LogicalPosition, Rgba8Pixel, SharedPixelBuffer};
        use std::{
            cell::{Cell, RefCell},
            rc::Rc,
        };

        let window = ui.window();
        let point = |x, y| LogicalPosition::new(x, y);
        let move_to = |x, y| {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: point(x, y),
            })
        };
        let button = PointerEventButton::Left;
        let drag = |x, y, to| {
            move_to(x, y);
            window.dispatch_event(WindowEvent::PointerPressed {
                position: point(x, y),
                button,
            });
            move_to(to, y);
            window.dispatch_event(WindowEvent::PointerReleased {
                position: point(to, y),
                button,
            });
        };
        let click = |x, y| drag(x, y, x);
        ui.set_preview_autoplay(true);
        ui.set_preview_history(true);
        let weak = ui.as_weak();
        ui.on_save_preview_settings(move |autoplay, history| {
            let ui = weak.unwrap();
            ui.set_preview_autoplay(autoplay);
            ui.set_preview_history(history);
        });
        let played = Rc::new(Cell::new(0));
        let out = played.clone();
        ui.on_play(move |_| out.set(out.get() + 1));
        let seeks = Rc::new(RefCell::new(Vec::new()));
        let out = seeks.clone();
        ui.on_hover_seek(move |key, fraction, serial| {
            out.borrow_mut().push((key.to_string(), fraction, serial));
        });
        let hovered = Rc::new(RefCell::new(Vec::new()));
        let out = hovered.clone();
        ui.on_hover_video(move |key| out.borrow_mut().push(key.to_string()));
        let toggles = Rc::new(RefCell::new(Vec::new()));
        let out = toggles.clone();
        ui.on_hover_toggle(move |key, control| {
            assert_eq!(key, "42");
            out.borrow_mut().push(control);
        });
        let picked = Rc::new(RefCell::new(Vec::new()));
        let records = picked.clone();
        ui.on_share_card_selected(move |path, token| {
            records
                .borrow_mut()
                .push((path.to_string(), token.to_string()))
        });
        let shared = Rc::new(RefCell::new(Vec::new()));
        let out = shared.clone();
        ui.on_share_card(move |path, x, y| {
            assert!(
                (x - 290.).abs() < 3. && (y - 382.).abs() < 3.,
                "anchor {x} {y}"
            );
            out.borrow_mut().push(path.to_string());
        });
        ui.set_cards(
            [super::VideoData {
                key: "42".into(),
                file_token: "42:144:1".into(),
                relative: "Папка/Тест.mp4".into(),
                title: "Тест".into(),
                duration: "01:00:00".into(),
                ..Default::default()
            }]
            .as_slice()
            .into(),
        );
        advance(20);
        window.take_snapshot().unwrap();
        click(1113., 57.);
        assert!(ui.get_preview_settings_open());
        click(1140., 364.);
        assert!(ui.get_preview_autoplay() && !ui.get_preview_history());
        click(1140., 320.);
        click(600., 110.);
        assert!(!ui.get_preview_settings_open() && !ui.get_preview_autoplay());
        move_to(90., 280.);
        advance(10);
        advance(600);
        assert!(hovered.borrow().is_empty());
        click(1113., 57.);
        click(1140., 320.);
        click(600., 110.);
        assert!(ui.get_preview_autoplay() && !ui.get_preview_history());
        move_to(90., 280.);
        advance(5);
        advance(400);
        assert!(hovered.borrow().is_empty());
        advance(80);
        assert_eq!(*hovered.borrow(), ["42"]);
        let mut frame = SharedPixelBuffer::new(320, 180);
        frame
            .make_mut_slice()
            .fill(Rgba8Pixel::new(10, 40, 120, 255));
        ui.set_hover_image(Image::from_rgba8(frame));
        ui.set_hover_elapsed(900.);
        ui.set_hover_duration(3600.);
        ui.set_hover_id("42".into());
        advance(160);
        let red = |x: usize| {
            let preview = window.take_snapshot().unwrap();
            (344..350).any(|y| {
                let pixel = preview.as_slice()[y * 1220 + x];
                pixel.r > 225 && pixel.g < 100
            })
        };
        // The red played section should fill just the first quarter of the track.
        assert!(red(75) && !red(140));
        click(280., 233.);
        click(280., 275.);
        assert!(toggles.borrow().is_empty());
        assert_eq!(played.get(), 0);
        ui.set_hover_tracks(super::PreviewTracks {
            has_audio: true,
            has_subtitles: true,
            ..Default::default()
        });
        click(280., 233.);
        advance(20);
        click(280., 275.);
        advance(20);
        assert_eq!(
            *toggles.borrow(),
            [
                super::PreviewControl::Audio,
                super::PreviewControl::Subtitles
            ]
        );
        assert_eq!(*hovered.borrow(), ["42"]);
        click(170., 347.);
        // Releasing the pointer must keep the new position until the preview catches up.
        assert!(red(140));
        advance(280);
        assert!(red(140));
        drag(80., 347., 234.);
        assert!(red(210));
        assert_eq!(played.get(), 0);
        assert_eq!(seeks.borrow().len(), 2);
        for ((key, fraction, _), want) in seeks.borrow().iter().zip([0.5, 0.75]) {
            assert_eq!(key, "42");
            assert!((fraction - want).abs() < 0.01);
        }
        // A delayed reply to the click must not undo the subsequent drag.
        ui.set_hover_elapsed(1800.);
        ui.set_hover_seek_ack(seeks.borrow()[0].2);
        advance(20);
        assert!(red(210));
        ui.set_hover_elapsed(2700.);
        ui.set_hover_seek_ack(seeks.borrow()[1].2);
        assert!(red(210) && !red(260));
        ui.set_hover_elapsed(3300.);
        assert!(red(260));
        click(100., 347.);
        assert!(!red(140));
        ui.set_hover_elapsed(3310.);
        assert!(!red(140));
        click(110., 260.);
        assert_eq!(played.get(), 1);
        ui.set_library_focused(false);
        advance(20);
        assert_eq!(*hovered.borrow(), ["42", ""]);
        ui.set_library_focused(true);
        move_to(420., 410.);
        advance(20);
        assert_eq!(*hovered.borrow(), ["42", ""]);
        // Leaving before a seek completes must not pin the next preview.
        ui.set_hover_elapsed(1800.);
        move_to(90., 280.);
        advance(5);
        advance(480);
        assert_eq!(*hovered.borrow(), ["42", "", "42"]);
        assert!(red(140) && !red(210));
        ui.set_preview_autoplay(false);
        click(290., 382.);
        advance(20);
        click(95., 270.);
        assert!(shared.borrow().is_empty());
        assert_eq!(played.get(), 1);
        click(290., 382.);
        advance(20);
        click(210., 430.);
        advance(20);
        assert_eq!(*shared.borrow(), ["Папка/Тест.mp4"]);
        assert_eq!(
            picked.borrow().last(),
            Some(&(String::from("Папка/Тест.mp4"), String::from("42:144:1")))
        );
        assert_eq!(played.get(), 1);
        use super::FileAction::*;
        let commands = Rc::new(RefCell::new(Vec::new()));
        let records = commands.clone();
        let weak = ui.as_weak();
        ui.on_manage(move |op, token, path, value| {
            let w = weak.unwrap();
            if op == Prepare {
                if w.get_file_dialog() == Create {
                    w.set_selectable_destination(false);
                    w.set_destination("".into());
                    w.set_destinations(["Кино".into()].as_slice().into());
                    w.invoke_folders_ready();
                } else {
                    assert_eq!(path, "Архив");
                    w.set_selectable_destination(false);
                    w.set_destination("".into());
                    w.set_destinations(["Кино".into()].as_slice().into());
                    w.invoke_folder_ready("100:200".into());
                }
                return;
            }
            if op == Create {
                assert_eq!(path, "Кино");
            } else if matches!(w.get_file_dialog(), RenameFolder | MoveFolder | TrashFolder) {
                assert_eq!(path, "Архив");
                assert_eq!(token, "100:200");
            } else if w.get_file_dialog() != Create {
                assert_eq!(token, "42:144:1");
                assert_eq!(path, "Папка/Тест.mp4");
            }
            if op == Browse {
                w.set_selectable_destination(!value.is_empty());
                w.set_destination(value.clone());
                w.set_destinations(["Кино".into()].as_slice().into());
                w.invoke_folders_ready();
            } else {
                records.borrow_mut().push((op, value.to_string()));
                w.invoke_file_result("".into(), false);
            }
        });
        let menu = |y| {
            click(290., 382.);
            advance(20);
            click(210., y);
            advance(20);
            window.take_snapshot().unwrap();
        };
        let type_key = |key: &str| {
            window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        };
        let removed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let requests = removed.clone();
        ui.on_remove_vot(move |_, token, player, audio, subs| {
            requests
                .borrow_mut()
                .push((token.to_string(), player, audio, subs))
        });
        menu(592.);
        assert!(removed.borrow().is_empty());
        click(475., 501.); // cancel without removing
        assert!(removed.borrow().is_empty());
        menu(592.);
        click(430., 403.); // keep voice
        click(720., 501.);
        assert_eq!(
            *removed.borrow(),
            [("42:144:1".to_owned(), false, false, true)]
        );
        menu(469.);
        assert_eq!(*commands.borrow(), [(CopyPath, String::new())]);
        menu(638.);
        assert_eq!(ui.get_file_dialog(), Trash);
        click(475., 491.); // cancel, no delete command
        assert_eq!(ui.get_file_dialog(), Idle);
        assert_eq!(commands.borrow().len(), 1);
        menu(638.);
        click(720., 491.);
        assert_eq!(commands.borrow().last().unwrap().0, Trash);
        menu(511.);
        assert_eq!(ui.get_file_dialog(), Rename);
        type_key("Ж");
        click(720., 491.);
        assert_eq!(commands.borrow().last(), Some(&(Rename, "Ж".to_owned())));
        menu(552.);
        assert_eq!(ui.get_file_dialog(), MoveFile);
        click(540., 329.);
        advance(20);
        assert_eq!(ui.get_destination(), "Кино");
        click(722., 594.);
        assert_eq!(
            commands.borrow().last(),
            Some(&(MoveFile, "Кино".to_owned()))
        );
        assert_eq!(played.get(), 1);
        ui.set_section(1);
        advance(20);
        click(883., 173.);
        advance(20);
        window.take_snapshot().unwrap();
        assert_eq!(ui.get_file_dialog(), Create);
        type_key("Я");
        click(720., 615.); // A read-only parent is not a valid destination.
        assert_eq!(ui.get_file_dialog(), Create);
        click(540., 335.);
        advance(20);
        click(720., 615.);
        assert_eq!(commands.borrow().last(), Some(&(Create, "Я".to_owned())));
        ui.set_folders(
            [super::FolderData {
                name: "Архив".into(),
                count: 1,
            }]
            .as_slice()
            .into(),
        );
        let folder_menu = |y| {
            advance(20);
            window.take_snapshot().unwrap();
            click(282., 244.);
            advance(20);
            click(210., y);
            advance(20);
            window.take_snapshot().unwrap();
        };
        folder_menu(290.);
        assert_eq!(ui.get_file_dialog(), RenameFolder);
        type_key("Б");
        click(720., 491.);
        assert_eq!(
            commands.borrow().last(),
            Some(&(RenameFolder, "Б".to_owned()))
        );
        folder_menu(331.);
        assert_eq!(ui.get_file_dialog(), MoveFolder);
        click(540., 329.);
        advance(20);
        click(722., 594.);
        assert_eq!(
            commands.borrow().last(),
            Some(&(MoveFolder, "Кино".to_owned()))
        );
        folder_menu(380.);
        assert_eq!(ui.get_file_dialog(), TrashFolder);
        click(475., 491.);
        assert_eq!(ui.get_file_dialog(), Idle);
        assert_eq!(commands.borrow().last().unwrap().0, MoveFolder);
        folder_menu(380.);
        click(720., 491.);
        assert_eq!(commands.borrow().last().unwrap().0, TrashFolder);
        ui.set_folders(Default::default());
        ui.set_section(0);
        ui.set_preview_autoplay(true);
        ui.set_cards(Default::default());
        ui.set_hover_id(Default::default());
        ui.set_hover_image(Image::default());
    }

    // Test the actual software-rendered pixels, including the edges of the
    // window. The same Slint platform is used for the library and the player.
    fn check_player_layout(ui: &super::AppWindow, advance: impl Fn(u64)) {
        use local_video_library::player::Frame;
        use slint::{ComponentHandle, Image, LogicalSize, Rgba8Pixel};

        let window = ui.window();
        let picture = Rgba8Pixel::new(220, 100, 40, 255);
        let bg = Rgba8Pixel::new(132, 60, 24, 255);
        let render = |w, h| {
            let mut frame = Frame::new(w, h);
            frame.make_mut_slice().fill(picture);
            ui.set_player_backdrop(Image::from_rgb8(crate::backdrop::blurred(
                &frame,
                &mut Vec::new(),
            )));
            ui.set_player_frame(Image::from_rgba8(frame));
            ui.set_has_frame(true);
            window.take_snapshot().unwrap()
        };
        ui.invoke_show_player();
        window.set_size(LogicalSize::new(800., 600.));
        let portrait = render(90, 160);
        let row = &portrait.as_slice()[300 * 800..301 * 800];
        assert_eq!((row[0], row[210], row[590], row[799]), (bg, bg, bg, bg));
        assert_eq!((row[240], row[560]), (picture, picture));
        assert_eq!(portrait.as_slice()[400], picture);
        ui.set_lighting(false);
        let dark = window.take_snapshot().unwrap();
        assert_eq!(dark.as_slice()[300 * 800], Rgba8Pixel::new(0, 0, 0, 255));
        assert_eq!(dark.as_slice()[300 * 800 + 400], picture);
        ui.set_lighting(true);
        assert_eq!(window.take_snapshot().unwrap().as_slice()[300 * 800], bg);
        let wide = render(240, 100);
        assert_eq!(wide.as_slice()[400], bg);
        assert_eq!(wide.as_slice()[450 * 800 + 400], picture);
        // The controls darken the bottom edge but the image still shows through.
        assert!(wide.as_slice()[500 * 800 + 400].r > 0);
        let exact = render(160, 120);
        assert_eq!(
            (exact.as_slice()[0], exact.as_slice()[799]),
            (picture, picture)
        );
        // Fullscreen navigation is always reachable, even with no next item.
        let actions = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sent = actions.clone();
        ui.on_control(move |action, value| sent.borrow_mut().push((action, value)));
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        window.set_fullscreen(true);
        let point = slint::LogicalPosition::new(32., 32.);
        window.dispatch_event(WindowEvent::PointerMoved { position: point });
        for pressed in [true, false] {
            let button = PointerEventButton::Left;
            window.dispatch_event(if pressed {
                WindowEvent::PointerPressed {
                    position: point,
                    button,
                }
            } else {
                WindowEvent::PointerReleased {
                    position: point,
                    button,
                }
            });
        }
        let key = |text: slint::SharedString| {
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        };
        key(Key::F11.into());
        key("л".into());
        key("7".into());
        key(Key::LeftArrow.into());
        key("i".into());
        let keys = actions.borrow();
        use super::PlayerAction as A;
        assert_eq!(
            &keys[..],
            &[
                (A::Back, 0.),
                (A::Dock, 0.),
                (A::Toggle, 0.),
                (A::Seek, 0.7),
                (A::Skip, -5.),
                (A::Pip, 0.)
            ]
        );
        drop(keys);
        actions.borrow_mut().clear();
        // Exercise the real key events and pointer hit targets on the last frame.
        ui.set_playback(super::PlaybackInfo {
            ended: true,
            volume: 75,
            paused: true,
            rate: 3,
            ..Default::default()
        });
        let click = |x: f32, y: f32| {
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let _ = window.take_snapshot().unwrap();
        click(306., 300.);
        click(494., 300.);
        assert!(actions.borrow().is_empty());
        ui.set_has_previous(true);
        ui.set_has_next(true);
        click(306., 300.);
        click(400., 300.);
        click(494., 300.);
        key(" ".into());
        key("а".into());
        key("А".into());
        key("ь".into());
        key("о".into());
        key("д".into());
        assert_eq!(
            &actions.borrow()[..],
            &[
                (A::Previous, 0.),
                (A::Toggle, 0.),
                (A::Next, 0.),
                (A::Toggle, 0.),
                (A::Dock, 0.),
                (A::Dock, 0.),
                (A::Volume, 0.),
                (A::Skip, -10.),
                (A::Skip, 10.)
            ]
        );
        actions.borrow_mut().clear();
        // The extra group is above the scrubber and aligned to the right.
        assert!(ui.get_video_fullscreen());
        let shares = std::rc::Rc::new(std::cell::Cell::new(0));
        let shared = shares.clone();
        ui.on_share(move || shared.set(shared.get() + 1));
        click(760., 498.);
        assert_eq!(shares.get(), 1);
        let edits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        super::playback::notes::bind(ui, std::sync::mpsc::channel().0);
        let sent = edits.clone();
        ui.on_note(move |op, key, body| {
            sent.borrow_mut().push((
                op,
                key.to_string(),
                body.body.to_string(),
                body.time.to_string(),
            ))
        });
        use super::NoteAction as N;
        ui.set_note_time("0:01".into());
        ui.set_video_notes(
            [super::TimedNote {
                key: "11".into(),
                time: "0:00".into(),
                body: "0:02 **Первая** заметка, *важно* и ~~лишнее~~".into(),
                rendered: slint::StyledText::from_markdown(
                    "[0:02](0:02) **Первая** заметка, *важно* и ~~лишнее~~",
                )
                .unwrap(),
                links: true,
                picture: ui.get_player_frame(),
            }]
            .as_slice()
            .into(),
        );
        click(712., 498.);
        assert!(ui.get_taking_notes());
        let _ = window.take_snapshot().unwrap();
        advance(250);
        let _ = window.take_snapshot().unwrap();
        click(469., 140.);
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Jump, "11".into(), String::new(), "0:02".into()))
        );
        click(480., 197.);
        assert_eq!(edits.borrow().last().unwrap().0, N::View);
        let tools = ui.global::<super::NoteTools>();
        tools.set_enlarged(ui.get_player_frame());
        let _ = window.take_snapshot().unwrap();
        key(Key::Escape.into());
        assert!(ui.get_taking_notes() && tools.get_enlarged().size().width == 0);
        click(520., 465.);
        for text in ["а", "f", " ", "1"] {
            key(text.into());
        }
        key(Key::Return.into());
        assert!(actions.borrow().is_empty());
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Save, String::new(), "аf 1".into(), "0:01".into()))
        );
        ui.set_notes_revision(1);
        advance(20);
        click(725., 420.);
        advance(20);
        key("0:03".into());
        key(Key::Return.into());
        click(458., 540.); // Bold at an empty caret.
        key("Тест".into());
        key(Key::RightArrow.into());
        key(Key::RightArrow.into());
        key(" ".into());
        click(545., 540.); // Insert the pinned time, not the edited note time.
        click(725., 540.);
        assert_eq!(
            edits.borrow().last(),
            Some(&(
                N::Save,
                String::new(),
                "**Тест** 0:01".into(),
                "0:03".into()
            ))
        );
        click(640., 540.); // Cancel clears the draft and restores the pinned time.
        key("Новая".into());
        key(Key::Return.into());
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Save, String::new(), "Новая".into(), "0:01".into()))
        );
        ui.set_notes_revision(2);
        advance(20);
        let weak = ui.as_weak();
        tools.on_pick(move || {
            let ui = weak.unwrap();
            ui.global::<super::NoteTools>()
                .set_picture(ui.get_player_frame());
        });
        click(575., 540.);
        assert!(tools.get_picture().size().width > 0);
        advance(40);
        let _ = window.take_snapshot().unwrap();

        click(520., 463.);
        assert_eq!(tools.get_picture().size().width, 0);
        click(715., 114.);
        assert_eq!(ui.get_editing_note(), "11");
        assert!(tools.get_picture().size().width > 0);
        key(Key::Escape.into());
        assert_eq!(ui.get_editing_note(), "");
        assert_eq!(tools.get_picture().size().width, 0);
        click(755., 114.);
        let _ = window.take_snapshot().unwrap();
        click(685., 323.);
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Remove, "11".into(), String::new(), String::new()))
        );
        click(466., 115.);
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Jump, "11".into(), String::new(), String::new()))
        );
        key(Key::Escape.into());
        assert!(!ui.get_taking_notes());
        assert_eq!(edits.borrow().last().unwrap().0, N::Close);
        ui.set_options(super::PlaybackOptions {
            can_balance: true,
            can_voice: true,
            ..Default::default()
        });
        click(712., 572.);
        click(750., 168.);
        click(750., 216.);
        click(750., 264.);
        assert!(!ui.get_lighting());
        click(750., 264.);
        assert!(ui.get_lighting());
        click(475., 456.);
        click(638., 311.);
        assert_eq!(
            &actions.borrow()[..],
            &[(A::Balance, 1.), (A::Voice, 1.), (A::Sleep, 3.)]
        );
        actions.borrow_mut().clear();
        let defaults = ui.get_options();
        assert_eq!(defaults.quality, 0);
        assert!(!defaults.sharpen);
        for quality in 0..8 {
            click(712., 572.);
            click(750., 120.);
            if quality == 0 {
                // The switch stays on the quality page and follows the
                // options acknowledged by the playback worker.
                click(750., 504.);
                assert_eq!(actions.take(), [(A::Sharpen, 1.)]);
                ui.set_options(super::PlaybackOptions {
                    sharpen: true,
                    ..defaults.clone()
                });
                click(750., 504.);
                assert_eq!(actions.take(), [(A::Sharpen, 0.)]);
                ui.set_options(defaults.clone());
            }
            click(570., 148. + 44. * quality as f32);
            assert_eq!(actions.take(), [(A::Quality, quality as f32)]);
        }
        // At minimum height the list scrolls independently of its footer.
        window.set_size(LogicalSize::new(800., 520.));
        click(712., 492.);
        click(750., 46.);
        let _ = window.take_snapshot().unwrap();
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(570., 320.),
            delta_x: 0.,
            delta_y: -180.,
        });
        advance(250);
        let _ = window.take_snapshot().unwrap();
        click(750., 424.);
        click(570., 364.);
        assert_eq!(actions.take(), [(A::Sharpen, 1.), (A::Quality, 7.)]);
        window.set_size(LogicalSize::new(800., 600.));
        // Opening the translation form is local. Text entry must not trigger player keys.
        let inspected = std::rc::Rc::new(std::cell::Cell::new(0));
        let visits = inspected.clone();
        ui.on_inspect_captions(move || visits.set(visits.get() + 1));
        let submitted = std::rc::Rc::new(std::cell::Cell::new(false));
        let tick = submitted.clone();
        ui.on_translate_captions(move |source, lang, key| {
            assert_eq!(source, 1);
            assert_eq!(lang, "en");
            assert_eq!(key, "аf");
            tick.set(true);
        });
        let options = if window.is_fullscreen() { 712. } else { 664. };
        click(options, 572.);
        click(475., 408.);
        slint::platform::update_timers_and_animations();
        assert!(ui.get_translating());
        assert_eq!(inspected.get(), 1);
        assert!(!submitted.get());
        ui.set_sources(
            [slint::SharedString::from("Первый"), "Второй".into()]
                .as_slice()
                .into(),
        );
        let _ = window.take_snapshot().unwrap();
        click(573., 245.);
        click(355., 325.);
        click(321., 383.);
        key("а".into());
        key("f".into());
        assert!(actions.borrow().is_empty());
        click(554., 463.);
        assert!(submitted.get());
        assert!(actions.borrow().is_empty());
        key(Key::Escape.into());
        assert!(!ui.get_translating());
        let vot = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let requests = vot.clone();
        ui.on_translate_link(move |link, from, to, mode| {
            assert_eq!(link, "https://youtu.be/jNQXAC9IVRw");
            assert_eq!((from.as_str(), to.as_str()), ("en", "ru"));
            requests.borrow_mut().push(mode);
        });
        ui.set_vot_link("https://youtu.be/jNQXAC9IVRw".into());
        click(options, 572.);
        click(475., 408.);
        advance(20);
        assert!(ui.get_translating());
        click(400., 125.);
        advance(20);
        assert!(vot.borrow().is_empty());
        window.take_snapshot().unwrap();
        click(554., 463.);
        click(428., 369.);
        click(554., 463.);
        click(428., 369.);
        click(554., 463.);
        assert_eq!(*vot.borrow(), [0, 1, 2]);
        let disk = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sent = disk.clone();
        ui.on_translate_disk(move |track, from, to, mode, auth, remember| {
            assert_eq!((from.as_str(), to.as_str(), mode), ("en", "ru", 2));
            sent.borrow_mut().push((track, auth.to_string(), remember));
        });
        ui.set_disk_tracks(
            [
                slint::SharedString::from("1 · AAC · ENG"),
                "2 · AAC · DEU".into(),
            ]
            .as_slice()
            .into(),
        );
        click(548., 125.);
        advance(250);
        window.take_snapshot().unwrap();
        assert!(disk.borrow().is_empty());
        click(239., 206.);
        click(481., 206.);
        key("a".into());
        key("b".into());
        assert!(disk.borrow().is_empty());
        click(554., 483.);
        click(182., 392.);
        click(554., 483.);
        assert_eq!(
            *disk.borrow(),
            [(1, "ab".to_owned(), false), (1, String::new(), true)]
        );
        let forgotten = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = forgotten.clone();
        ui.on_forget_disk(move || flag.set(true));
        ui.set_disk_saved(true);
        ui.set_disk_pending(true);
        advance(20);
        window.take_snapshot().unwrap();
        click(182., 392.);
        assert!(forgotten.get());
        ui.set_disk_saved(false);
        ui.set_disk_pending(false);
        advance(20);
        assert_eq!(*vot.borrow(), [0, 1, 2]);
        assert!(actions.borrow().is_empty());
        let removed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let requests = removed.clone();
        ui.on_remove_vot(move |_, token, player, audio, subs| {
            requests
                .borrow_mut()
                .push((token.to_string(), player, audio, subs))
        });
        ui.set_media_token("21".into());
        click(225., 483.);
        advance(20);
        window.take_snapshot().unwrap();
        key(Key::Escape.into());
        advance(20);
        assert!(ui.get_translating() && removed.borrow().is_empty());
        click(225., 483.);
        advance(20);
        window.take_snapshot().unwrap();
        click(215., 335.); // keep subtitles
        click(512., 392.);
        assert_eq!(
            removed.borrow().last(),
            Some(&("21".to_owned(), true, true, false))
        );
        assert!(!ui.get_translating());
        // The audio page has an offline export action separate from VOT.
        let exported = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let output = exported.clone();
        ui.on_export_audio(move |track, bitrate| output.borrow_mut().push((track, bitrate)));
        let choices = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let picked = choices.clone();
        ui.on_choose_export_folder(move |reset| picked.borrow_mut().push(reset));
        ui.set_audio_tracks(ui.get_disk_tracks());
        click(options, 572.);
        click(475., 312.);
        advance(30);
        click(575., 503.);
        advance(30);
        assert!(ui.get_exporting());
        let _ = window.take_snapshot().unwrap();
        click(360., 180.);
        click(540., 472.);
        click(530., 230.);
        click(540., 472.);
        click(591., 285.);
        click(560., 377.);
        ui.set_export_folder("Interviews".into());
        let _ = window.take_snapshot().unwrap();
        click(540., 472.);
        ui.set_folder_error("Read-only".into());
        click(540., 472.);
        click(550., 336.);
        assert_eq!(*choices.borrow(), [false, true]);
        assert_eq!(*exported.borrow(), [(1, 0), (1, 192), (1, 320)]);
        assert_eq!(disk.borrow().len(), 2);
        key(Key::Escape.into());
        assert!(!ui.get_exporting() && !ui.get_translating());
        let picked = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
        let target = picked.clone();
        ui.on_play_following(move |id| *target.borrow_mut() = id.to_string());
        // A wheel gesture reveals the same three-column overlay in both
        // modes. Solid thumbnails let us test the real clip and hit bounds.
        let colors = [
            Rgba8Pixel::new(0, 115, 186, 255),
            Rgba8Pixel::new(30, 197, 50, 255),
            Rgba8Pixel::new(203, 15, 75, 255),
            Rgba8Pixel::new(100, 160, 180, 255),
        ];
        let cards = (0..30)
            .map(|i| {
                let mut frame = Frame::new(16, 9);
                frame.make_mut_slice().fill(colors[i % colors.len()]);
                super::VideoData {
                    key: (i + 1).to_string().into(),
                    title: format!("Серия {}", i + 1).into(),
                    preview: Image::from_rgba8(frame),
                    ready: true,
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();
        ui.set_queue(cards.as_slice().into());
        let wheel = |x, y, delta_y| {
            window.dispatch_event(WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(x, y),
                delta_x: 0.,
                delta_y,
            });
        };
        let settle = || {
            let _ = window.take_snapshot().unwrap();
            advance(425);
            window.take_snapshot().unwrap()
        };
        let assert_grid = |shot: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
            // The movie must remain edge to edge, even when the drawer is open.
            assert_eq!(shot.as_slice()[90 * 800 + 36], picture);
            for (i, x) in [130, 400, 670].into_iter().enumerate() {
                assert_eq!(shot.as_slice()[245 * 800 + x], colors[i], "column {i}");
            }
        };
        wheel(330., 120., -64.);
        let _ = window.take_snapshot().unwrap();
        advance(180);
        let halfway = window.take_snapshot().unwrap();
        assert_eq!(halfway.as_slice()[90 * 800 + 36], picture);
        assert_eq!(halfway.as_slice()[470 * 800 + 130], colors[0]);
        assert_ne!(halfway.as_slice()[245 * 800 + 130], colors[0]);
        assert_grid(&settle());
        wheel(130., 245., -230.);
        let scrolled = settle();
        assert_eq!(scrolled.as_slice()[245 * 800 + 130], colors[3]);
        // The first upward scroll returns to row one. The next one dismisses.
        wheel(130., 245., 550.);
        assert_grid(&settle());
        wheel(130., 245., 60.);
        assert_eq!(
            settle().as_slice()[300 * 800 + 400],
            Rgba8Pixel::new(255, 255, 255, 255)
        );
        assert!(actions.borrow().is_empty());
        click(400., 572.);
        assert_grid(&settle());
        click(400., 152.);
        assert_ne!(settle().as_slice()[245 * 800 + 400], colors[1]);
        assert!(actions.borrow().is_empty());
        window.set_fullscreen(false);
        let _ = window.take_snapshot().unwrap();
        click(760., 498.);
        assert_eq!(shares.get(), 1);
        // A click in the same place in windowed mode reaches the picture.
        advance(250);
        assert_eq!(&*actions.borrow(), &[(A::Toggle, 0.)]);
        actions.borrow_mut().clear();
        wheel(120., 145., -60.);
        assert_grid(&settle());
        key(Key::Escape.into());
        assert_ne!(settle().as_slice()[245 * 800 + 130], colors[0]);
        assert!(actions.borrow().is_empty());
        click(400., 572.);
        assert_grid(&settle());
        click(670., 245.);
        assert_eq!(&*picked.borrow(), "3");
        let _ = settle();

        // A short final row stays left aligned. Scrolling over the exposed
        // movie must also move the grid, without seeking or pausing.
        ui.set_queue(cards[..5].into());
        wheel(250., 100., -60.);
        assert_grid(&settle());
        wheel(250., 100., -500.);
        let last = settle();
        assert_eq!(last.as_slice()[430 * 800 + 130], colors[3]);
        assert_eq!(last.as_slice()[430 * 800 + 400], colors[0]);
        click(670., 430.);
        assert_eq!(&*picked.borrow(), "3");
        click(400., 430.);
        assert_eq!(&*picked.borrow(), "5");
        let _ = settle();

        // With just one remaining video, a click above the short grid
        // dismisses it without toggling playback, even after the click delay.
        ui.set_queue_index(3);
        ui.set_queue(cards[..5].into());
        wheel(330., 120., -64.);
        assert_eq!(settle().as_slice()[245 * 800 + 130], colors[0]);
        click(85., 85.);
        assert_ne!(settle().as_slice()[245 * 800 + 130], colors[0]);
        assert!(actions.borrow().is_empty());

        ui.set_queue_index(4); // No following entries, despite a non-empty queue.
        ui.set_has_next(false);
        wheel(220., 170., -60.);
        assert_eq!(
            settle().as_slice()[300 * 800 + 400],
            Rgba8Pixel::new(255, 255, 255, 255)
        );
        assert!(actions.borrow().is_empty());
        ui.set_queue(Default::default());
        ui.set_queue_index(-1);
        ui.invoke_hide_player();
        key("а".into());
        key("f".into());
        key("л".into());
        assert!(actions.borrow().is_empty());
        window.set_fullscreen(false);
        check_precise_seek(ui, &advance);
        check_mini(ui, &advance);
        check_player_card(ui, &advance);
    }

    fn check_precise_seek(ui: &super::AppWindow, advance: &impl Fn(u64)) {
        use super::PlayerAction as A;
        use slint::{
            ComponentHandle, Image, LogicalPosition, Rgb8Pixel, SharedPixelBuffer,
            platform::{Key, PointerEventButton, WindowEvent},
        };
        use std::{cell::RefCell, rc::Rc};
        let window = ui.window();
        let actions = Rc::new(RefCell::new(Vec::new()));
        let sent = actions.clone();
        ui.on_control(move |a, v| sent.borrow_mut().push((a, v)));
        let jobs = Rc::new(RefCell::new(Vec::new()));
        let requests = jobs.clone();
        ui.on_request_samples(move |t, step, radius, length| {
            requests.borrow_mut().push((t, step, radius, length));
        });
        ui.on_preview(|t, _, rev| {
            let mut pixels = SharedPixelBuffer::new(16, 9);
            pixels
                .make_mut_slice()
                .fill(Rgb8Pixel::new(23, t as u8, rev as u8));
            Image::from_rgb8(pixels)
        });
        ui.set_playback(super::PlaybackInfo {
            seconds: 600.,
            fraction: 0.1,
            paused: true,
            ..Default::default()
        });
        ui.invoke_show_player();
        let drag = |x, y, ex, ey| {
            let button = PointerEventButton::Left;
            let position = LogicalPosition::new(x, y);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            let position = LogicalPosition::new(ex, ey);
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let key = |text: slint::SharedString| {
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        };
        let draw = || {
            let _ = window.take_snapshot().unwrap();
            advance(120);
            window.take_snapshot().unwrap()
        };
        let _ = draw();
        drag(400., 541., 400., 541.);
        assert_eq!(actions.take(), [(A::Seek, 0.5)]);
        let _ = draw();
        assert!(
            jobs.borrow()
                .iter()
                .any(|&(t, step, _, _)| t == 300. && step == 0.)
        );
        // A pull consumes the original release, and showing the strip does
        // not seek the movie or change playback history.
        drag(400., 541., 400., 457.);
        ui.set_preview_revision(116);
        let pixels = draw();
        assert_eq!(actions.take(), [(A::BeginScrub, 0.)]);
        assert!(
            jobs.borrow().iter().any(|&(t, step, radius, len)| t == 300.
                && step == 10.
                && radius >= 3
                && len == 600.)
        );
        assert_eq!(pixels.as_slice()[552 * 800 + 400].r, 255);
        assert_eq!(pixels.as_slice()[552 * 800 + 335].b, 116);
        drag(400., 555., 552., 555.);
        key(Key::RightArrow.into());
        key(" ".into());
        let result = actions.take();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, A::PlayAt);
        assert!((result[0].1 - 291. / 600.).abs() < 0.0001);
        assert_eq!(jobs.borrow().last().unwrap().0, -1.);
        window.set_fullscreen(true);
        for cancel_key in [true, false] {
            let _ = draw();
            drag(206., 541., 206., 480.);
            let _ = draw();
            if cancel_key {
                key(Key::Escape.into());
            } else {
                drag(770., 478., 770., 478.);
            }
            assert_eq!(actions.take(), [(A::BeginScrub, 0.), (A::CancelScrub, 0.)]);
            assert!(window.is_fullscreen());
        }
        ui.invoke_hide_player();
        window.set_fullscreen(false);
    }

    fn check_mini(ui: &super::AppWindow, advance: &impl Fn(u64)) {
        use super::{MiniWindow, PlayerAction as A, Request};
        use slint::{
            ComponentHandle, LogicalPosition, LogicalSize,
            platform::{PointerEventButton, WindowEvent},
        };
        let mini = MiniWindow::new().unwrap();
        let pixels = std::rc::Rc::new(std::cell::Cell::new((0, 0)));
        let observed = pixels.clone();
        mini.on_output_size(move |w, h| observed.set((w, h)));
        let (tx, rx) = std::sync::mpsc::channel();
        super::surfaces::bind(ui, &mini, tx);
        // The library was already in a fullscreen Space. Neither Escape,
        // the player button, another video, nor PiP may take it out.
        let win = ui.window();
        win.set_size(LogicalSize::new(800., 600.));
        let click = |x, y| {
            win.take_snapshot().unwrap();
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            win.dispatch_event(WindowEvent::PointerMoved { position });
            win.dispatch_event(WindowEvent::PointerPressed { position, button });
            win.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let screen_button = || click(760., 572.);
        let settle = || {
            win.take_snapshot().unwrap();
            advance(320);
            win.take_snapshot().unwrap();
        };
        check_fullscreen_keys(ui, &settle);
        assert!(rx.try_recv().is_err());
        // The exit button only changes presentation, even while the first
        // frame is pending. No stop, pause or seek should reach the worker.
        for (inherited, playing, ready) in [
            (false, true, true),
            (true, false, true),
            (false, false, false),
        ] {
            ui.set_has_frame(ready);
            let info = super::PlaybackInfo {
                playing,
                paused: ready && !playing,
                fraction: if ready { 0.36 } else { 0. },
                ..Default::default()
            };
            ui.set_playback(info.clone());
            win.set_fullscreen(inherited);
            ui.invoke_show_player();
            if !inherited {
                screen_button();
                assert!(rx.try_recv().is_err());
            }
            assert!(ui.get_video_fullscreen());
            screen_button();
            assert!(
                ui.get_in_player() && ui.get_docked() && !ui.get_video_fullscreen(),
                "exit failed, inherited={inherited}, ready={ready}"
            );
            assert!(!ui.get_pip() && !mini.window().is_visible());
            assert_eq!(ui.get_playback(), info);
            settle();
            assert_eq!(win.is_fullscreen(), inherited);
            assert!(rx.try_recv().is_err());
            // Return via the top-left card button, then exit with a single
            // click. Neither cycle may change who owns the fullscreen Space.
            click(476., 348.);
            assert!(ui.get_video_fullscreen());
            settle();
            assert!(ui.get_watching() && !ui.get_docked());
            assert!(ui.get_video_fullscreen() && win.is_fullscreen());
            screen_button();
            settle();
            assert!(ui.get_docked() && !ui.get_video_fullscreen());
            assert_eq!(win.is_fullscreen(), inherited);
            assert_eq!(ui.get_playback(), info);
            assert!(rx.try_recv().is_err());
            ui.invoke_hide_player();
        }
        ui.set_has_frame(true);
        // Cancelling a restore before the picture has expanded must not
        // enter a new Space later, nor leave an orphaned fullscreen request.
        ui.invoke_show_player();
        screen_button();
        screen_button();
        settle();
        click(476., 348.);
        advance(90);
        assert!(ui.get_video_fullscreen() && !win.is_fullscreen());
        ui.invoke_control(A::Fullscreen, 0.);
        settle();
        assert!(ui.get_watching() && !ui.get_video_fullscreen() && !win.is_fullscreen());
        assert!(rx.try_recv().is_err());
        ui.invoke_hide_player();
        win.set_fullscreen(true);
        ui.invoke_show_player();
        assert!(ui.get_video_fullscreen());
        let escape = slint::platform::Key::Escape;
        win.dispatch_event(WindowEvent::KeyPressed {
            text: escape.into(),
        });
        win.dispatch_event(WindowEvent::KeyReleased {
            text: escape.into(),
        });
        assert!(
            win.is_fullscreen(),
            "Esc left the library's fullscreen Space"
        );
        assert!(!ui.get_video_fullscreen());
        assert!(rx.try_recv().is_err());
        ui.invoke_control(A::Fullscreen, 0.);
        ui.invoke_show_player();
        assert!(ui.get_video_fullscreen());
        ui.invoke_control(A::Pip, 0.);
        assert!(win.is_fullscreen() && ui.get_pip());
        let pip = mini.window();
        pip.set_size(LogicalSize::new(700., 400.));
        pip.take_snapshot().unwrap();
        advance(120);
        pip.take_snapshot().unwrap();
        assert_eq!(pixels.get(), (700, 400));
        mini.invoke_control(A::Fullscreen, 0.);
        advance(120);
        assert_eq!(pixels.get(), (0, 0));
        assert!(win.is_fullscreen() && !ui.get_pip() && ui.get_video_fullscreen());
        ui.invoke_hide_player();
        assert!(win.is_fullscreen());
        // A player that requested native fullscreen must release it on Back.
        win.set_fullscreen(false);
        ui.invoke_show_player();
        ui.invoke_control(A::Fullscreen, 0.);
        ui.invoke_show_player();
        assert!(win.is_fullscreen());
        ui.invoke_hide_player();
        assert!(!win.is_fullscreen());
        ui.set_playback(super::PlaybackInfo {
            rate: local_video_library::player::NORMAL_RATE,
            volume: 35,
            paused: true,
            fraction: 0.36,
            ..Default::default()
        });
        ui.invoke_show_player();
        ui.invoke_control(A::Pip, 0.);
        let window = mini.window();
        window.set_size(LogicalSize::new(640., 360.));
        assert!(ui.get_pip() && ui.get_in_player() && window.is_visible());
        assert_eq!(mini.get_frame().size(), ui.get_player_frame().size());
        assert_eq!(mini.get_info().fraction, 0.36);
        let click = |x, y| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let expect = |op, value: f32| {
            let Request::Control(action, v) = rx.try_recv().unwrap() else {
                panic!("expected a player action")
            };
            assert_eq!(action, op);
            assert!((v - value).abs() < 0.005);
        };
        click(281., 326.);
        expect(A::Skip, -5.);
        click(320., 326.);
        expect(A::Toggle, 0.);
        click(358., 326.);
        expect(A::Skip, 5.);
        click(320., 296.);
        expect(A::Seek, 0.5);
        click(531., 326.);
        click(465., 248.);
        expect(A::Speed, 4.);
        click(352., 248.);
        expect(A::Speed, 0.);
        click(578., 248.);
        expect(A::Speed, 11.);
        click(531., 326.);
        ui.set_has_previous(true);
        ui.set_has_next(false);
        ui.set_playback(super::PlaybackInfo {
            ended: true,
            paused: true,
            rate: 3,
            ..Default::default()
        });
        ui.invoke_sync_mini();
        let _ = window.take_snapshot().unwrap();
        click(384., 180.);
        assert!(rx.try_recv().is_err());
        click(256., 180.);
        expect(A::Previous, 0.);
        click(320., 180.);
        expect(A::Toggle, 0.);
        click(608., 28.);
        assert!(!ui.get_pip() && ui.get_in_player() && !window.is_visible());
        assert!(rx.try_recv().is_err());
        ui.invoke_control(A::Pip, 0.);
        click(30., 28.);
        expect(A::Back, 0.);
        ui.invoke_hide_player();
        ui.invoke_sync_mini();
        assert!(!ui.get_pip() && !window.is_visible());
    }

    fn check_fullscreen_keys(ui: &super::AppWindow, settle: &impl Fn()) {
        use slint::{
            ComponentHandle, SharedString,
            platform::{Key, WindowEvent},
        };
        let win = ui.window();
        let press = |text: SharedString, alt: bool| {
            if alt {
                win.dispatch_event(WindowEvent::KeyPressed {
                    text: Key::Alt.into(),
                });
            }
            win.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            // Holding a shortcut must not undo the switch after focus moves.
            win.dispatch_event(WindowEvent::KeyPressRepeated { text: text.clone() });
            win.dispatch_event(WindowEvent::KeyReleased { text });
            if alt {
                win.dispatch_event(WindowEvent::KeyReleased {
                    text: Key::Alt.into(),
                });
            }
            settle();
        };
        ui.set_has_frame(true);
        for (text, alt, inherited) in [
            (SharedString::from("f"), false, true),
            ("F".into(), false, false),
            ("а".into(), false, false),
            ("А".into(), false, true),
            (Key::F11.into(), false, false),
            (Key::Return.into(), true, false),
        ] {
            win.set_fullscreen(inherited);
            ui.invoke_show_player();
            if !inherited {
                press(text.clone(), alt);
            }
            assert!(ui.get_video_fullscreen() && win.is_fullscreen());
            press(text.clone(), alt);
            assert!(
                ui.get_docked() && !ui.get_video_fullscreen(),
                "exit {text:?}"
            );
            assert_eq!(win.is_fullscreen(), inherited);
            press(text.clone(), alt);
            assert!(
                ui.get_watching() && ui.get_video_fullscreen(),
                "restore {text:?}"
            );
            assert!(win.is_fullscreen());
            ui.invoke_hide_player();
            assert_eq!(win.is_fullscreen(), inherited);
        }
        win.set_fullscreen(false);
    }

    fn check_player_card(ui: &super::AppWindow, advance: &impl Fn(u64)) {
        use super::{MiniWindow, PlayerAction as A, Request, VideoData};
        use slint::{
            ComponentHandle, Image, LogicalPosition, LogicalSize, Rgba8Pixel, SharedPixelBuffer,
            platform::{Key, PointerEventButton, WindowEvent},
        };
        use std::{cell::RefCell, rc::Rc};

        let mini = MiniWindow::new().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        super::surfaces::bind(ui, &mini, tx);
        let win = ui.window();
        let click = |x, y| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            win.dispatch_event(WindowEvent::PointerMoved { position });
            win.dispatch_event(WindowEvent::PointerPressed { position, button });
            win.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        let key = |text: slint::SharedString| {
            win.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            win.dispatch_event(WindowEvent::KeyReleased { text });
        };
        let shift_key = |text| {
            win.dispatch_event(WindowEvent::KeyPressed {
                text: Key::Shift.into(),
            });
            key(text);
            win.dispatch_event(WindowEvent::KeyReleased {
                text: Key::Shift.into(),
            });
        };
        let settle = || {
            win.take_snapshot().unwrap();
            advance(250);
            win.take_snapshot().unwrap()
        };
        let compact = Rc::new(RefCell::new(Vec::new()));
        let changes = compact.clone();
        ui.on_compact_output(move |value| changes.borrow_mut().push(value));
        let picked = Rc::new(RefCell::new(String::new()));
        let chosen = picked.clone();
        ui.on_play_following(move |id| *chosen.borrow_mut() = id.to_string());
        ui.on_play(|_| panic!("click passed through the player card"));
        let cards: Vec<_> = (1..=120)
            .map(|i| {
                let mut pixels = SharedPixelBuffer::new(32, 18);
                pixels
                    .make_mut_slice()
                    .fill(Rgba8Pixel::new(30 + i, 90, 150, 255));
                VideoData {
                    key: i.to_string().into(),
                    title: format!("Серия {i}").into(),
                    duration: "19:55".into(),
                    folder: "Кино".into(),
                    ready: true,
                    preview: Image::from_rgba8(pixels),
                    ..Default::default()
                }
            })
            .collect();
        ui.set_source_name("Кино".into());
        ui.set_cards(cards.as_slice().into());
        ui.set_queue(cards.as_slice().into());
        ui.set_player_title("Серия 101. Очень длинное название для проверки обрезки текста".into());
        ui.set_player_key("101".into());
        ui.set_queue_index(100);
        ui.set_player_frame(cards[100].preview.clone());
        ui.set_has_frame(true);
        ui.set_playback(super::PlaybackInfo {
            fraction: 0.25,
            seconds: 1195.,
            elapsed: "4:59".into(),
            duration: "19:55".into(),
            paused: true,
            ..Default::default()
        });
        win.set_size(LogicalSize::new(1220., 812.));
        ui.invoke_show_player();
        // The former card button above PiP is now ordinary video, including hit testing.
        let player = settle();
        assert_eq!(
            player.as_slice()[488 * 1220 + 1183],
            player.as_slice()[488 * 1220 + 1123]
        );
        click(1183., 488.);
        advance(250);
        assert!(ui.get_watching() && !ui.get_docked());
        assert!(matches!(rx.try_recv(), Ok(Request::Control(A::Toggle, _))));
        // Halfway in either direction, the library is exposed on the left,
        // but the live picture still extends beyond the card's final bounds.
        let frame = Rgba8Pixel::new(131, 90, 150, 255);
        let check_motion = || {
            win.take_snapshot().unwrap();
            advance(120);
            let mid = win.take_snapshot().unwrap();
            assert_ne!(mid.as_slice()[320 * 1220 + 96], frame);
            assert_eq!(mid.as_slice()[520 * 1220 + 750], frame);
        };
        assert_eq!(player.as_slice()[320 * 1220 + 96], frame);
        shift_key("I".into());
        check_motion();
        assert!(compact.borrow().is_empty());
        let small = settle();
        assert_eq!(&*compact.borrow(), &[true]);
        assert_ne!(small.as_slice()[520 * 1220 + 750], frame);
        assert!(ui.get_docked() && ui.get_in_player() && !ui.get_watching());
        assert!(!mini.window().is_visible() && !ui.get_pip());
        assert!(rx.try_recv().is_err());
        let accent = Rgba8Pixel::new(255, 0, 51, 255);
        assert_eq!(small.as_slice()[718 * 1220 + 862], accent);
        assert_ne!(small.as_slice()[718 * 1220 + 950], accent);
        click(986., 606.);
        assert!(matches!(rx.try_recv(), Ok(Request::Control(A::Toggle, _))));
        click(1086., 715.);
        assert!(matches!(rx.try_recv(), Ok(Request::Control(A::Seek, 0.75))));
        // Search and library navigation remain active behind the card.
        click(610., 56.);
        key("i".into());
        key("f".into());
        key("а".into());
        key(" ".into());
        assert_eq!(ui.get_search(), "ifа ");
        key(Key::Escape.into());
        assert!(ui.get_docked() && rx.try_recv().is_err());
        click(1150., 758.);
        settle();
        click(1010., 572.); // One preceding entry is visible across the page boundary.
        assert_eq!(&*picked.borrow(), "100");
        click(1010., 700.);
        assert_eq!(&*picked.borrow(), "102");
        win.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(1010., 700.),
            delta_x: 0.,
            delta_y: -128.,
        });
        settle();
        click(1010., 700.);
        assert!(picked.borrow().parse::<i32>().unwrap() > 102);
        ui.set_queue_index(101);
        ui.set_player_key("102".into());
        ui.set_player_title("Серия 102".into());
        ui.invoke_show_player(); // Switching tracks keeps the presentation.
        settle();
        assert!(ui.get_docked());
        key(Key::Escape.into());
        settle();
        click(806., 515.);
        assert!(ui.get_watching() && !ui.get_docked());
        assert!(!ui.get_video_fullscreen() && !win.is_fullscreen());
        assert!(rx.try_recv().is_err());
        check_motion();
        assert_eq!(&*compact.borrow(), &[true, false]);
        click(140., 320.); // Visible library tile behind the expanding picture.
        // Reverse mid-flight without pausing or reopening the video.
        shift_key("Ш".into());
        assert!(ui.get_docked());
        ui.set_playback(super::PlaybackInfo {
            playing: true,
            paused: false,
            ..ui.get_playback()
        });
        win.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(60., 250.),
        });
        let playing = settle();
        assert_eq!(playing.as_slice()[610 * 1220 + 986], frame);
        key(" ".into());
        assert!(matches!(rx.try_recv(), Ok(Request::Control(A::Toggle, _))));
        win.set_size(LogicalSize::new(760., 520.));
        settle();
        click(700., 466.);
        settle();
        click(570., 472.);
        assert_eq!(&*picked.borrow(), "103");
        click(716., 140.);
        assert!(matches!(rx.try_recv(), Ok(Request::Control(A::Back, _))));
        assert!(rx.try_recv().is_err());
        ui.invoke_hide_player();
        assert!(!ui.get_docked() && !ui.get_in_player());
    }

    #[test]
    fn sqlite_round_trips_unicode_path_as_data() -> rusqlite::Result<()> {
        let connection = Connection::open_in_memory()?;
        let path = "Семейное видео/Лето '26 — 100%_готово.MKV";
        let result: String = connection.query_row("SELECT ?1", params![path], |row| row.get(0))?;
        assert_eq!(result, path);
        Ok(())
    }
}
