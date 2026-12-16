#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod cards;
mod library;
mod picker;
mod playback;
mod timeline;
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
    Filter(FeedQuery),
    Page(u64, usize),
    Preview(u64, i64, String),
    Refresh(u64, i64),
    Index(u64, IndexEvent),
    Browse(i32),
    Toggle,
    Check,
    Quit,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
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
    fn sqlite_round_trips_unicode_path_as_data() -> rusqlite::Result<()> {
        let connection = Connection::open_in_memory()?;
        let path = "Семейное видео/Лето '26 — 100%_готово.MKV";
        let result: String = connection.query_row("SELECT ?1", params![path], |row| row.get(0))?;
        assert_eq!(result, path);
        Ok(())
    }
}
