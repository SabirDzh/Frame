//! One anonymous request at launch, then only on explicit user action.
//! This worker has neither a library handle nor access to media paths.
use crate::AppWindow;
use rusqlite::{Connection, params};
use slint::ComponentHandle;

mod install;
mod package;
mod transport;
#[cfg(windows)]
#[path = "updates/winhttp.rs"]
pub(crate) mod winhttp;
use std::io;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use transport::fetch;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = concat!("Frame/", env!("CARGO_PKG_VERSION"));
const HOST: &str = "api.github.com";
const RELEASE_PATH: &str = "/repos/SabirDzh/Frame/releases/latest";
const MAX_BYTES: usize = 256 * 1024;

#[derive(Debug, PartialEq)]
enum Check {
    Current,
    Ahead,
    New(String),
    Missing,
    Limited,
    Invalid,
    Unavailable,
    Incomplete,
}

fn parse_version(tag: &str) -> Option<[u64; 3]> {
    let mut parts = tag.strip_prefix('v').unwrap_or(tag).split('.');
    let mut version = [0; 3];
    for n in &mut version {
        let part = parts.next()?;
        if (part.len() > 1 && part.starts_with('0')) || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *n = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

fn compare(installed: &str, status: u32, body: &str) -> Check {
    match status {
        404 => return Check::Missing,
        403 | 429 => return Check::Limited,
        200 if body.len() <= MAX_BYTES => (),
        200 => return Check::Invalid,
        _ => return Check::Unavailable,
    }
    // Use the bundled SQLite JSON parser, isolated from the application database.
    // Never use links, markup or shell arguments from the response.
    let Ok(tag) = Connection::open_in_memory().and_then(|db| {
        db.query_row(
            "SELECT json_extract(?1,'$.tag_name')
             WHERE json_valid(?1)
               AND json_type(?1,'$.tag_name')='text'
               AND json_type(?1,'$.draft')='false'
               AND json_type(?1,'$.prerelease')='false'",
            params![body],
            |row| row.get::<_, String>(0),
        )
    }) else {
        return Check::Invalid;
    };
    let (Some(local), Some(remote)) = (parse_version(installed), parse_version(&tag)) else {
        return Check::Invalid;
    };
    match local.cmp(&remote) {
        std::cmp::Ordering::Less => Check::New(tag.trim_start_matches('v').to_owned()),
        std::cmp::Ordering::Equal => Check::Current,
        std::cmp::Ordering::Greater => Check::Ahead,
    }
}

#[derive(Debug, PartialEq)]
struct Asset {
    id: u64,
    size: usize,
    version: String,
    sha256: [u8; 32],
}

fn asset_name() -> &'static str {
    if cfg!(windows) {
        "Frame-Windows-x64.zip"
    } else if cfg!(target_arch = "aarch64") {
        "Frame-macOS-arm64.zip"
    } else {
        "Frame-macOS-x86_64.zip"
    }
}

fn asset(body: &str, version: &str) -> Option<Asset> {
    if body.len() > MAX_BYTES {
        return None;
    }
    let db = Connection::open_in_memory().ok()?;
    let (id, size, digest) = db.query_row(
        "SELECT json_extract(value,'$.id'),json_extract(value,'$.size'),json_extract(value,'$.digest')
         FROM json_each(?1,'$.assets')
         WHERE json_valid(?1) AND json_type(?1,'$.assets')='array'
           AND json_extract(value,'$.name')=?2 AND json_extract(value,'$.state')='uploaded'
           AND json_type(value,'$.id')='integer' AND json_type(value,'$.size')='integer'
         GROUP BY json_extract(value,'$.name') HAVING count(*)=1",
        params![body,asset_name()],
        |row| Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,String>(2)?))
    ).ok()?;
    let id = u64::try_from(id).ok()?;
    let size = usize::try_from(size).ok()?;
    let hex = digest.strip_prefix("sha256:")?;
    if id == 0 || size == 0 || size > 128 * 1024 * 1024 || hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut sha256 = [0; 32];
    for (byte, chunk) in sha256.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *byte = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
        if !chunk.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
    }
    Some(Asset {
        id,
        size,
        version: version.to_owned(),
        sha256,
    })
}

fn finish(window: &AppWindow, result: Check) {
    window.set_new_version("".into());
    let message;
    let status = match result {
        Check::New(version) => {
            message = format!("Доступно обновление {version}");
            window.set_new_version(version.into());
            message.as_str()
        }
        Check::Ahead | Check::Current => {
            if result == Check::Current {
                "Установлена последняя версия"
            } else {
                "Ваша версия новее опубликованной"
            }
        }
        Check::Missing => "На GitHub пока нет релиза",
        Check::Limited => "GitHub ограничил запросы. Повторите позже",
        Check::Invalid => "Не удалось прочитать версию релиза",
        Check::Incomplete => "На GitHub ещё нет сборки для вашей системы",
        Check::Unavailable => "GitHub недоступен. Повторите позже",
    };
    window.set_update_status(status.into());
    window.set_checking_updates(false);
}

fn start(window: &AppWindow) {
    if window.get_checking_updates() || window.get_installing() {
        return;
    }
    window.set_checking_updates(true);
    let weak = window.as_weak();
    if std::thread::Builder::new()
        .name("release-check".into())
        .spawn(move || {
            let result = match fetch() {
                Some((code, body)) => match compare(VERSION, code, &body) {
                    Check::New(version) if asset(&body, &version).is_none() => Check::Incomplete,
                    other => other,
                },
                None => Check::Unavailable,
            };
            let _ = weak.upgrade_in_event_loop(move |window| finish(&window, result));
        })
        .is_err()
    {
        finish(window, Check::Unavailable);
    }
}

type Prepared = Arc<Mutex<Option<install::Staged>>>;

#[derive(Default)]
pub(super) struct Updater {
    cancel: Arc<AtomicBool>,
    prepared: Prepared,
    worker: std::rc::Rc<std::cell::RefCell<Option<JoinHandle<()>>>>,
}

impl Updater {
    pub fn shutdown(self) -> io::Result<()> {
        self.cancel.store(true, Ordering::Release);
        if let Some(worker) = self.worker.borrow_mut().take() {
            worker
                .join()
                .map_err(|_| io::Error::other("Update worker stopped"))?;
        }
        let job = self.prepared.lock().unwrap().take();
        if let Some(job) = job {
            job.activate()?;
        }
        Ok(())
    }
}

fn prepare(
    version: &str,
    cancel: &AtomicBool,
    ui: &slint::Weak<AppWindow>,
) -> Result<install::Staged, &'static str> {
    // Re-check the exact offer on click. Never silently install a different
    // release, or trust a stale tag after a release was withdrawn.
    let (code, body) = fetch().ok_or("Нет связи с GitHub. Повторите позже.")?;
    if compare(VERSION, code, &body) != Check::New(version.to_owned()) {
        return Err("Релиз изменился. Проверьте обновления ещё раз.");
    }
    let asset = asset(&body, version).ok_or("Нет проверенной сборки для этой платформы.")?;
    let stage = install::Staged::new(version)
        .map_err(|_| "Папка Frame недоступна для обновления. Проверьте права на запись.")?;
    package::receive(&asset, stage.dir(), |percent| {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::other("Cancelled"));
        }
        let _ = ui.upgrade_in_event_loop(move |w| {
            w.set_update_progress(percent.min(100));
            if percent > 100 {
                w.set_update_status("Проверяем и распаковываем…".into());
            } else {
                w.set_update_status(format!("Загрузка Frame  ·  {percent}%").into());
            }
        });
        Ok(())
    })
    .map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData => "Проверка SHA-256 не пройдена. Повторите загрузку.",
        io::ErrorKind::StorageFull => "Не хватает места для обновления.",
        io::ErrorKind::PermissionDenied => "Не удалось записать обновление в папку Frame.",
        _ => "Не удалось загрузить или проверить сборку. Ваша версия сохранена.",
    })?;
    #[cfg(windows)]
    let stage = {
        let mut job = stage;
        job.seal()
            .map_err(|_| "Не удалось подготовить перезапуск Frame.")?;
        job
    };
    Ok(stage)
}

pub(super) fn bootstrap() -> io::Result<bool> {
    install::bootstrap()
}

pub(super) fn bind(window: &AppWindow) -> Updater {
    let updater = Updater::default();
    let prepared = updater.prepared.clone();
    let worker = updater.worker.clone();
    let cancel = updater.cancel.clone();
    let weak = window.as_weak();
    window.on_install_update(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let version = window.get_new_version().to_string();
        if window.get_checking_updates() || window.get_installing() || version.is_empty() {
            return;
        }
        window.set_installing(true);
        window.set_update_progress(0);
        window.set_update_status("Подготовка загрузки…".into());
        cancel.store(false, Ordering::Release);
        let (ui, prepared, cancel) = (weak.clone(), prepared.clone(), cancel.clone());
        let work = std::thread::Builder::new()
            .name("frame-update".into())
            .spawn(move || {
                let result = prepare(&version, &cancel, &ui);
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let _ = ui.upgrade_in_event_loop(move |w| {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    match result {
                        Ok(job) => {
                            w.set_update_status("Устанавливаем и перезапускаем Frame…".into());
                            *prepared.lock().unwrap() = Some(job);
                            let _ = slint::quit_event_loop();
                        }
                        Err(message) => {
                            w.set_update_status(message.into());
                            w.set_installing(false);
                            w.set_update_progress(0);
                        }
                    }
                });
            });
        match work {
            Ok(handle) => *worker.borrow_mut() = Some(handle),
            Err(_) => {
                window.set_update_status("Не удалось начать загрузку.".into());
                window.set_installing(false);
            }
        }
    });
    window.set_app_version(VERSION.into());
    let weak = window.as_weak();
    window.on_check_updates(move || {
        if let Some(window) = weak.upgrade() {
            start(&window);
        }
    });
    if let Some(message) = install::startup_notice() {
        window.set_update_status(message.into());
        window.invoke_show_update_result();
    } else {
        start(window);
    }
    updater
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str) -> String {
        format!(r#"{{"tag_name":"{tag}","draft":false,"prerelease":false}}"#)
    }

    #[test]
    fn compares_release_components_numerically() {
        for tag in ["v0.10.0", "0.9.11", "v1.0.0"] {
            assert!(matches!(
                compare("0.9.9", 200, &release(tag)),
                Check::New(_)
            ));
        }
        assert_eq!(compare("0.9.9", 200, &release("v0.9.9")), Check::Current);
        assert_eq!(compare("0.10.0", 200, &release("v0.9.99")), Check::Ahead);
    }

    #[test]
    fn rejects_bad_versions_and_non_stable_releases() {
        for tag in [
            "",
            "v0.1",
            "v01.1.1",
            "v1.0.0-beta",
            "v1.0.0/evil",
            "+1.2.3",
            "v9999999999999999999999.1.3",
            "v1.2.3.4",
            "v1.2.3' OR 1=1",
        ] {
            assert_eq!(compare("0.1.1", 200, &release(tag)), Check::Invalid);
        }
        let valid = release("v1.2.3");
        for doc in [
            "null".to_owned(),
            "not json".into(),
            "{}".into(),
            valid.replace("draft\":false", "draft\":true"),
            valid.replace("prerelease\":false", "prerelease\":true"),
            valid.replace("\"v1.2.3\"", "123"),
            format!("{}{}", valid, " ".repeat(MAX_BYTES)),
        ] {
            assert_eq!(compare("0.1.1", 200, &doc), Check::Invalid);
        }
    }

    #[test]
    fn never_treats_failed_http_as_current_or_available() {
        for (code, expected) in [
            (404, Check::Missing),
            (403, Check::Limited),
            (429, Check::Limited),
            (302, Check::Unavailable),
            (500, Check::Unavailable),
        ] {
            assert_eq!(compare("0.1.1", code, &release("v1.0.0")), expected);
        }
    }

    #[test]
    fn packaged_versions_match_cargo() {
        let version = env!("CARGO_PKG_VERSION");
        assert!(parse_version(version).is_some());
        let info = include_str!("../assets/Info.plist");
        let rc = include_str!("../assets/Frame.rc");
        assert!(info.contains(&format!("<string>{version}</string>")));
        let build = info
            .split_once("<key>CFBundleVersion</key><string>")
            .unwrap()
            .1
            .split_once("</string>")
            .unwrap()
            .0;
        for key in ["FILEVERSION", "PRODUCTVERSION"] {
            assert!(rc.contains(&format!("{key} {},{build}", version.replace('.', ","))));
        }
        for key in ["FileVersion", "ProductVersion"] {
            assert!(rc.contains(&format!(r#""{key}", "{version}.{build}""#)));
        }
    }
    #[test]
    fn only_a_complete_matching_asset_is_selected() {
        let pkg = format!(
            r#"{{"state":"uploaded","size":12345,"id":82,"name":"{}","digest":"sha256:{}"}}"#,
            asset_name(),
            "08".repeat(32)
        );
        let other = pkg.replace(asset_name(), "Frame-Sources.zip");
        let body = |assets: &str| format!(r#"{{"assets":[{assets}]}}"#);
        let a = asset(&body(&format!("{other},{pkg}")), "1.4.0").unwrap();
        assert_eq!((a.id, a.size, a.sha256), (82, 12345, [8; 32]));
        for bad in [
            other,
            format!("{pkg},{pkg}"),
            pkg.replace("uploaded", "open"),
            pkg.replace("12345", "-1"),
            pkg.replace("12345", "134217729"),
            pkg.replace("82", "0"),
            pkg.replace("sha256:", "md5:"),
            pkg.replace("08", "zz"),
            pkg.replace("08", "+2"),
        ] {
            assert!(asset(&body(&bad), "1.4.0").is_none());
        }
    }
}
