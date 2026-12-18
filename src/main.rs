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
    Note(playback::notes::Event),
    Translation(translation::Event),
    FollowingPage(u64, usize),
    FollowingPreview(u64, i64, String),
    PlayFollowing(u64, i64),
    Hover(Option<i64>),
    HoverSeek(i64, f32),
    HoverToggle(i64, PreviewControl),
    PreviewSettings(PreviewSettings),
    Display(DisplaySettings),
    Manage(library::manage::Command),
    Rescan,
    Control(PlayerAction, f32),
    Backdrop(bool),
    Filter(FeedQuery),
    Page(u64, usize),
    Reorder(u64, Vec<usize>),
    Preview(u64, i64, String),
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
    let paths = AppPaths::resolve()?;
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
    window.set_following(ModelRc::new(Cards::following(tx.clone())));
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
    window.on_hover_seek(move |key, fraction| {
        if let Ok(id) = key.parse() {
            let _ = seek.send(Request::HoverSeek(id, fraction));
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
    let play = tx.clone();
    window.on_play(move |key| {
        if let Ok(id) = key.parse::<i64>() {
            let _ = play.send(Request::Play(id));
        }
    });
    let mini = MiniWindow::new()?;
    library::manage::bind(&window, tx.clone());
    playback::notes::bind(&window, tx.clone());
    translation::bind(&window, tx.clone());
    surfaces::bind(&window, &mini, tx.clone());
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

    let library = library::Library::open(paths, tx.clone(), window.as_weak())?;
    apply_display(&window, library.display)?;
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
    let service = std::thread::Builder::new()
        .name("library-views".into())
        .spawn(move || library.run(rx))?;
    let _events = volume_events::listen(tx.clone());
    let updater = updates::bind(&window);
    let result = window.run();
    let _ = tx.send(Request::Quit);
    service.join().map_err(|_| "Library thread panicked")?;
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
        click(970., 442.);
        assert!(ui.get_updates_open());
        click(773., 117.);
        assert!(ui.get_preview_settings_open() && !ui.get_updates_open());
        click(970., 442.);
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
        click(550., 442.);
        assert!(ui.get_updates_open());
        click(707., 117.);
        assert!(!ui.get_updates_open());
        check_player_layout(&ui, advance);
        ui.hide().unwrap();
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
        ui.on_hover_seek(move |key, fraction| out.borrow_mut().push((key.to_string(), fraction)));
        let hovered = Rc::new(RefCell::new(Vec::new()));
        let out = hovered.clone();
        ui.on_hover_video(move |key| out.borrow_mut().push(key.to_string()));
        let toggles = Rc::new(RefCell::new(Vec::new()));
        let out = toggles.clone();
        ui.on_hover_toggle(move |key, control| {
            assert_eq!(key, "42");
            out.borrow_mut().push(control);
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
        let preview = window.take_snapshot().unwrap();
        // The red played section should fill just the first quarter of the track.
        let red = |x: usize| (344..350).any(|y| preview.as_slice()[y * 1220 + x].r > 225);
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
        drag(80., 347., 234.);
        assert_eq!(played.get(), 0);
        let fractions = seeks.borrow();
        assert_eq!(fractions.len(), 2);
        for ((key, fraction), want) in fractions.iter().zip([0.5, 0.75]) {
            assert_eq!(key, "42");
            assert!((fraction - want).abs() < 0.01);
        }
        click(110., 260.);
        assert_eq!(played.get(), 1);
        ui.set_library_focused(false);
        advance(20);
        assert_eq!(*hovered.borrow(), ["42", ""]);
        ui.set_library_focused(true);
        move_to(420., 410.);
        advance(20);
        assert_eq!(*hovered.borrow(), ["42", ""]);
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
        menu(469.);
        assert_eq!(*commands.borrow(), [(CopyPath, String::new())]);
        menu(598.);
        assert_eq!(ui.get_file_dialog(), Trash);
        click(475., 491.); // cancel, no delete command
        assert_eq!(ui.get_file_dialog(), Idle);
        assert_eq!(commands.borrow().len(), 1);
        menu(598.);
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
                (A::Fullscreen, 0.),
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
                (A::Fullscreen, 0.),
                (A::Fullscreen, 0.),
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
        let sent = edits.clone();
        ui.on_note(move |op, key, body| {
            sent.borrow_mut()
                .push((op, key.to_string(), body.to_string()))
        });
        use super::NoteAction as N;
        ui.set_note_time("0:01".into());
        ui.set_video_notes(
            [super::TimedNote {
                key: "11".into(),
                time: "0:00".into(),
                body: "Первая".into(),
            }]
            .as_slice()
            .into(),
        );
        click(712., 498.);
        assert!(ui.get_taking_notes());
        let _ = window.take_snapshot().unwrap();
        click(520., 465.);
        for text in ["а", "f", " ", "1"] {
            key(text.into());
        }
        key(Key::Return.into());
        assert!(actions.borrow().is_empty());
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Save, String::new(), "аf 1".into()))
        );
        ui.set_notes_revision(1);
        advance(20);
        click(715., 114.);
        assert_eq!(ui.get_editing_note(), "11");
        key(Key::Escape.into());
        assert_eq!(ui.get_editing_note(), "");
        click(755., 114.);
        let _ = window.take_snapshot().unwrap();
        click(685., 323.);
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Remove, "11".into(), String::new()))
        );
        click(466., 115.);
        assert_eq!(
            edits.borrow().last(),
            Some(&(N::Jump, "11".into(), String::new()))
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
        ui.set_following(cards.as_slice().into());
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
        ui.set_following(cards[..5].into());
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
        ui.set_following(cards[..1].into());
        wheel(330., 120., -64.);
        assert_eq!(settle().as_slice()[245 * 800 + 130], colors[0]);
        click(85., 85.);
        assert_ne!(settle().as_slice()[245 * 800 + 130], colors[0]);
        assert!(actions.borrow().is_empty());

        ui.set_following(Default::default());
        ui.set_has_next(false);
        wheel(220., 170., -60.);
        assert_eq!(
            settle().as_slice()[300 * 800 + 400],
            Rgba8Pixel::new(255, 255, 255, 255)
        );
        assert!(actions.borrow().is_empty());
        ui.invoke_hide_player();
        key("а".into());
        key("f".into());
        key("л".into());
        assert!(actions.borrow().is_empty());
        window.set_fullscreen(false);
        check_precise_seek(ui, &advance);
        check_mini(ui);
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

    fn check_mini(ui: &super::AppWindow) {
        use super::{MiniWindow, PlayerAction as A, Request};
        use slint::{
            ComponentHandle, LogicalPosition, LogicalSize,
            platform::{PointerEventButton, WindowEvent},
        };
        let mini = MiniWindow::new().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        super::surfaces::bind(ui, &mini, tx);
        // The library was already in a fullscreen Space. Neither Escape,
        // the player button, another video, nor PiP may take it out.
        let win = ui.window();
        win.set_size(LogicalSize::new(800., 600.));
        let screen_button = || {
            win.take_snapshot().unwrap();
            let position = LogicalPosition::new(760., 572.);
            let button = PointerEventButton::Left;
            win.dispatch_event(WindowEvent::PointerMoved { position });
            win.dispatch_event(WindowEvent::PointerPressed { position, button });
            win.dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        // The bottom-right exit button must use the same save/close path as Back.
        // Recreate the hide-player callback that the library posts after saving.
        for inherited in [false, true] {
            win.set_fullscreen(inherited);
            ui.invoke_show_player();
            if !inherited {
                screen_button();
                assert!(rx.try_recv().is_err());
            }
            assert!(ui.get_video_fullscreen());
            screen_button();
            assert!(matches!(rx.try_recv(), Ok(Request::Control(A::Back, _))));
            ui.invoke_hide_player();
            assert!(!ui.get_in_player());
            assert_eq!(win.is_fullscreen(), inherited);
            assert!(rx.try_recv().is_err());
        }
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
        mini.invoke_control(A::Fullscreen, 0.);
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

    #[test]
    fn sqlite_round_trips_unicode_path_as_data() -> rusqlite::Result<()> {
        let connection = Connection::open_in_memory()?;
        let path = "Семейное видео/Лето '26 — 100%_готово.MKV";
        let result: String = connection.query_row("SELECT ?1", params![path], |row| row.get(0))?;
        assert_eq!(result, path);
        Ok(())
    }
}
