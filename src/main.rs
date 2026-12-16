#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

use local_video_library::{
    config::AppPaths,
    db::Db,
    scanner::{media_tools::MediaTools, worker::IndexerController},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    debug_assert_eq!(
        rusqlite::version_number(),
        rusqlite::ffi::SQLITE_VERSION_NUMBER
    );
    let paths = AppPaths::resolve()?;
    let db = Db::open(&paths.db)?;
    let indexer = if db.library_root()?.is_some() {
        Some(IndexerController::start(paths, MediaTools::installed()?)?)
    } else {
        None
    };
    let window = AppWindow::new()?;
    window.run()?;
    if let Some(worker) = indexer {
        worker.shutdown();
    }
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
