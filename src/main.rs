#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod backdrop;
mod cards;
mod library;
mod picker;
mod playback;
mod timeline;
mod updates;
mod volume_events;

use cards::Cards;
use local_video_library::{
    config::AppPaths,
    db::{FeedQuery, Sort},
    scanner::worker::IndexEvent,
};
use slint::{ComponentHandle, ModelRc};
use std::sync::mpsc;

enum Request {
    Play(i64),
    Control(PlayerAction, f32),
    Backdrop(bool),
    Filter(FeedQuery),
    Page(u64, usize),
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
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
    let play = tx.clone();
    window.on_play(move |key| {
        if let Ok(id) = key.parse::<i64>() {
            let _ = play.send(Request::Play(id));
        }
    });
    let controls = tx.clone();
    let weak = window.as_weak();
    window.on_control(move |op, value| {
        if op == PlayerAction::Fullscreen {
            if let Some(window) = weak.upgrade() {
                window
                    .window()
                    .set_fullscreen(!window.window().is_fullscreen());
            }
        } else {
            let _ = controls.send(Request::Control(op, value));
        }
    });
    let backdrop = tx.clone();
    window.on_backdrop_needed(move |needed| {
        let _ = backdrop.send(Request::Backdrop(needed));
    });
    let queries = tx.clone();
    window.on_query(move |tab, dir, search, title| {
        let _ = queries.send(Request::Filter(FeedQuery {
            search: search.to_string(),
            rel_dir: (tab == 1).then(|| dir.to_string()),
            continuing: tab == 2,
            sort: if title { Sort::Title } else { Sort::Added },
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
    let service = std::thread::Builder::new()
        .name("library-views".into())
        .spawn(move || library.run(rx))?;
    let _events = volume_events::listen(tx.clone());
    updates::bind(&window);
    let result = window.run();
    let _ = tx.send(Request::Quit);
    service.join().map_err(|_| "Library thread panicked")?;
    result?;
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

        struct TestPlatform;
        impl Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        platform::set_platform(Box::new(TestPlatform)).unwrap();
        let ui = super::AppWindow::new().unwrap();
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
        ui.on_query(move |tab, _, search, _| events.borrow_mut().push((tab, search.to_string())));
        click(600., 58.);
        for key in ["f", "i", "l", "m"] {
            let text = key.into();
            window.dispatch_event(WindowEvent::KeyPressed { text });
            window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        }
        assert_eq!(ui.get_search(), "film");
        assert!(searches.borrow().is_empty());
        std::thread::sleep(std::time::Duration::from_millis(190));
        platform::update_timers_and_animations();
        assert_eq!(&*searches.borrow(), &[(0, "film".to_string())]);
        window.dispatch_event(WindowEvent::KeyPressed { text: "s".into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: "s".into() });
        click(610., 118.);
        assert_eq!(searches.borrow()[1], (1, "films".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(190));
        platform::update_timers_and_animations();
        assert_eq!(searches.borrow().len(), 2);
        ui.set_search("".into());

        for (x, section) in [(610., 1), (770., 2), (450., 0)] {
            click(x, 118.);
            assert_eq!(ui.get_section(), section);
        }
        click(1080., 172.);
        click(1050., 270.);
        assert!(ui.get_by_name());
        click(1165., 58.);
        assert!(ui.get_choosing());
        ui.set_choosing(false);

        // The update check has its own button and must not affect indexing.
        let weak = ui.as_weak();
        ui.on_check_updates(move || {
            let ui = weak.unwrap();
            assert!(!ui.get_checking_updates());
            ui.set_checking_updates(true);
        });
        click(1113., 58.);
        assert!(ui.get_updates_open());
        click(915., 217.);
        assert!(ui.get_checking_updates());
        click(915., 217.); // A second click while busy is ignored.
        assert!(!ui.get_paused());
        click(620., 300.);
        assert!(!ui.get_updates_open());
        window.set_size(LogicalSize::new(760., 520.));
        for (x, section) in [(380., 1), (520., 2), (240., 0)] {
            click(x, 118.);
            assert_eq!(ui.get_section(), section);
        }
        ui.set_source_name("".into());
        click(663., 58.);
        assert!(ui.get_updates_open());
        click(707., 117.);
        assert!(!ui.get_updates_open());
        check_player_layout(&ui);
        ui.hide().unwrap();
    }

    // Test the actual software-rendered pixels, including the edges of the
    // window. The same Slint platform is used for the library and the player.
    fn check_player_layout(ui: &super::AppWindow) {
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
        ui.invoke_hide_player();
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
