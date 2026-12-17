//! One anonymous request at launch, then only on explicit user action.
//! This worker has neither a library handle nor access to media paths.
use crate::AppWindow;
use rusqlite::{Connection, params};
use slint::ComponentHandle;

#[cfg(windows)]
#[path = "updates/winhttp.rs"]
mod winhttp;
#[cfg(windows)]
use winhttp::fetch;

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

fn finish(window: &AppWindow, result: Check) {
    let message;
    let status = match result {
        Check::New(version) => {
            message = format!("Доступно обновление {version}");
            window.set_new_version(version.into());
            message.as_str()
        }
        Check::Ahead | Check::Current => {
            window.set_new_version("".into());
            if result == Check::Current {
                "Установлена последняя версия"
            } else {
                "Ваша версия новее опубликованной"
            }
        }
        Check::Missing => "На GitHub пока нет релиза",
        Check::Limited => "GitHub ограничил запросы. Повторите позже",
        Check::Invalid => "Не удалось прочитать версию релиза",
        Check::Unavailable => "GitHub недоступен. Повторите позже",
    };
    window.set_update_status(status.into());
    window.set_checking_updates(false);
}

fn start(window: &AppWindow) {
    if window.get_checking_updates() {
        return;
    }
    window.set_checking_updates(true);
    let weak = window.as_weak();
    if std::thread::Builder::new()
        .name("release-check".into())
        .spawn(move || {
            let result = match fetch() {
                Some((code, body)) => compare(VERSION, code, &body),
                None => Check::Unavailable,
            };
            let _ = weak.upgrade_in_event_loop(move |window| finish(&window, result));
        })
        .is_err()
    {
        finish(window, Check::Unavailable);
    }
}

pub(super) fn bind(window: &AppWindow) {
    window.set_app_version(VERSION.into());
    let weak = window.as_weak();
    window.on_check_updates(move || {
        if let Some(window) = weak.upgrade() {
            start(&window);
        }
    });
    start(window);
}

#[cfg(target_os = "macos")]
fn fetch() -> Option<(u32, String)> {
    use std::{
        io::Read,
        process::{Command, Stdio},
    };
    // Use the system TLS client. -q must be first to skip user curl configuration.
    // No -L, cookies, credentials, retry, or user-supplied arguments.
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-q",
            "--silent",
            "--proto",
            "=https",
            "--connect-timeout",
            "4",
            "--max-time",
            "10",
            "--max-filesize",
            &MAX_BYTES.to_string(),
            "--user-agent",
            USER_AGENT,
            "--header",
            "Accept: application/vnd.github+json",
            "--write-out",
            "\n%{http_code}",
            &format!("https://{HOST}{RELEASE_PATH}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut response = Vec::new();
    let result = child
        .stdout
        .take()?
        .take(MAX_BYTES as u64 + 5)
        .read_to_end(&mut response);
    if result.is_err() || response.len() > MAX_BYTES + 4 {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if !child.wait().ok()?.success() {
        return None;
    }
    let mut body = String::from_utf8(response).ok()?;
    let (json, code) = body.rsplit_once('\n')?;
    let status = code.parse().ok()?;
    body.truncate(json.len());
    Some((status, body))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn fetch() -> Option<(u32, String)> {
    None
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
}
