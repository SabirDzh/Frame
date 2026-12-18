//! Only the plain text array and target code enter the request body.
//! The service account key never goes into argv, the app database or logs.
use local_video_library::locale::tr;
use local_video_library::scanner::subtitles::Cue;
use rusqlite::{Connection, params};

fn malformed() -> &'static str {
    tr(
        "Не удалось прочитать ответ Яндекса.",
        "Couldn’t read the response from Yandex.",
    )
}
fn cancelled() -> &'static str {
    tr("Перевод отменён.", "Translation cancelled.")
}
type Result<T> = std::result::Result<T, &'static str>;

#[cfg(windows)]
use crate::updates::winhttp::translate as post;

#[cfg(target_os = "macos")]
fn post(key: &str, body: &[u8]) -> std::io::Result<(u32, Vec<u8>)> {
    use std::{
        io::{self, Write},
        process::{Command, Stdio},
    };
    // curl's config parser reads a quoted, escaped string from a private
    // pipe. Both header and JSON stay off the command line.
    let config = config(key, std::str::from_utf8(body).map_err(io::Error::other)?);
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-q",
            "--silent",
            "--proto",
            "=https",
            "--connect-timeout",
            "5",
            "--max-time",
            "25",
            "--max-filesize",
            "1048576",
            "--write-out",
            "\n%{http_code}",
            "--config",
            "-",
            "https://translate.api.cloud.yandex.net/translate/v2/translate",
        ])
        .env_remove("SSLKEYLOGFILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let sent = child.stdin.take().unwrap().write_all(config.as_bytes());
    let output = child.wait_with_output()?;
    sent?;
    let bad = || io::Error::other("Translate unavailable");
    let mut body = output.stdout;
    let offset = body.len().checked_sub(4).ok_or_else(bad)?;
    if !output.status.success() || offset > 1024 * 1024 || body[offset] != b'\n' {
        return Err(bad());
    }
    let code = std::str::from_utf8(&body[offset + 1..])
        .ok()
        .and_then(|v| v.parse().ok())
        .ok_or_else(bad)?;
    body.truncate(offset);
    Ok((code, body))
}

#[cfg(any(target_os = "macos", test))]
fn config(key: &str, json: &str) -> String {
    let escaped = json
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n");
    format!(
        "header = \"Authorization: Api-Key {key}\"\nheader = \"Content-Type: application/json\"\ndata-binary = \"{escaped}\"\n"
    )
}

pub(super) fn translate(
    cues: Vec<Cue>,
    language: &str,
    key: &str,
    progress: impl Fn(usize, usize) -> bool,
) -> Result<Vec<Cue>> {
    translate_via(cues, language, key, progress, post)
}

fn translate_via(
    mut cues: Vec<Cue>,
    language: &str,
    key: &str,
    progress: impl Fn(usize, usize) -> bool,
    mut send: impl FnMut(&str, &[u8]) -> std::io::Result<(u32, Vec<u8>)>,
) -> Result<Vec<Cue>> {
    // Preserve the casing of regional/script variants in Yandex's published
    // language list. The UI normalizes typed codes to lowercase.
    let language = match language {
        "pt-br" => "pt-BR",
        "sr-latn" => "sr-Latn",
        "kazlat" | "uzbcyr" => language,
        _ if (2..=3).contains(&language.len())
            && language.bytes().all(|b| b.is_ascii_lowercase()) =>
        {
            language
        }
        _ => {
            return Err(tr(
                "Проверьте код языка перевода.",
                "Check the target language code.",
            ));
        }
    };
    if key.is_empty()
        || key.len() > 512
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.=".contains(&b))
    {
        return Err(tr(
            "Проверьте API-ключ сервисного аккаунта.",
            "Check your service account API key.",
        ));
    }
    let db = Connection::open_in_memory().map_err(|_| malformed())?;
    let mut quote = db
        .prepare("SELECT json_quote(?1)")
        .map_err(|_| malformed())?;
    let mut start = 0;
    while start < cues.len() {
        if !progress(start, cues.len()) {
            return Err(cancelled());
        }
        let mut texts = String::new();
        let mut count = 0;
        for cue in cues[start..].iter().take(80) {
            let item: String = quote
                .query_row(params![cue.text], |r| r.get(0))
                .map_err(|_| malformed())?;
            // 9000 UTF-8 bytes is also below the 10000 character limit.
            if texts.len() + item.len() + 1 > 9000 {
                break;
            }
            if count != 0 {
                texts.push(',');
            }
            texts.push_str(&item);
            count += 1;
        }
        if count == 0 {
            return Err(tr(
                "Реплика слишком длинная для перевода.",
                "Subtitle too long to translate.",
            ));
        }
        let body = format!(
            r#"{{"targetLanguageCode":"{language}","format":"PLAIN_TEXT","texts":[{texts}]}}"#
        );
        let (status, result) = send(key, body.as_bytes()).map_err(|_| {
            tr(
                "Нет ответа от Яндекса. Проверьте подключение.",
                "No response from Yandex. Check your connection.",
            )
        })?;
        match status {
            200 => {}
            400 => {
                return Err(tr(
                    "Яндекс отклонил запрос. Проверьте код языка.",
                    "Yandex rejected the request. Check the language code.",
                ));
            }
            401 | 403 => {
                return Err(tr(
                    "Проверьте API-ключ и разрешение на перевод.",
                    "Check your API key and translation permissions.",
                ));
            }
            429 => {
                return Err(tr(
                    "Превышен лимит запросов Яндекса. Попробуйте позже.",
                    "Yandex request limit reached. Try again later.",
                ));
            }
            _ => {
                return Err(tr(
                    "Сервис перевода временно недоступен.",
                    "Translation temporarily unavailable.",
                ));
            }
        }
        let response = std::str::from_utf8(&result).map_err(|_| malformed())?;
        let mut query = db
            .prepare(
                "SELECT value ->> 'text' FROM json_each(?1,'$.translations')
            WHERE json_type(?1,'$.translations')='array' ORDER BY key LIMIT ?2",
            )
            .map_err(|_| malformed())?;
        let translations = query
            .query_map(params![response, (count + 1) as i64], |r| {
                r.get::<_, String>(0)
            })
            .map_err(|_| malformed())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| malformed())?;
        if translations.len() != count {
            return Err(malformed());
        }
        for (cue, text) in cues[start..].iter_mut().zip(translations) {
            if text.trim().is_empty() || text.len() > 16384 || text.contains('\0') {
                return Err(malformed());
            }
            cue.text = text;
        }
        start += count;
    }
    Ok(cues)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn line() -> Cue {
        Cue {
            start: 125,
            end: 5022,
            text: "Say \"Hi\" \\тест\nline".into(),
        }
    }
    #[test]
    fn only_selected_cue_text_leaves_device_and_timing_stays_local() {
        let result=translate_via(vec![line()],"ru","example-key",|_,_|true,|key,body|{
            let data=std::str::from_utf8(body).unwrap();
            assert_eq!(data,r#"{"targetLanguageCode":"ru","format":"PLAIN_TEXT","texts":["Say \"Hi\" \\тест\nline"]}"#);
            assert!(!data.contains(key));
            assert_eq!(config(key,data).lines().count(),3);
            Ok((200,r#"{"translations":[{"text":"Привет"}]}"#.as_bytes().to_vec()))
        }).unwrap();
        assert_eq!(
            (result[0].start, result[0].end, result[0].text.as_str()),
            (125, 5022, "Привет")
        );
    }
    #[test]
    fn regional_codes_keep_the_service_spelling() {
        for (code, expected) in [
            ("pt-br", "pt-BR"),
            ("sr-latn", "sr-Latn"),
            ("kazlat", "kazlat"),
            ("uzbcyr", "uzbcyr"),
        ] {
            let translated = translate_via(
                vec![line()],
                code,
                "example",
                |_, _| true,
                |_, body| {
                    assert!(
                        std::str::from_utf8(body)
                            .unwrap()
                            .contains(&format!(r#""targetLanguageCode":"{expected}""#))
                    );
                    Ok((200, br#"{"translations":[{"text":"Ola"}]}"#.to_vec()))
                },
            )
            .unwrap();
            assert_eq!(translated[0].text, "Ola");
        }
    }

    #[test]
    fn batch_order_and_cancellation_are_enforced() {
        let mut calls = 0;
        let result = translate_via(
            vec![line(); 81],
            "eng",
            "key",
            |start, _| start == 0,
            |_, _| {
                calls += 1;
                Ok((
                    200,
                    format!(
                        r#"{{"translations":[{}]}}"#,
                        vec![r#"{"text":"hello"}"#; 80].join(",")
                    )
                    .into_bytes(),
                ))
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(result.unwrap_err(), cancelled());
        for (key, lang) in [("bad\nheader", "ru"), ("key", "ru/"), ("", "de")] {
            assert!(translate_via(vec![line()], lang, key, |_, _| true, |_, _| panic!()).is_err());
        }
        for (status, body) in [
            (403, ""),
            (429, ""),
            (200, r#"{"translations":[]}"#),
            (200, "invalid"),
        ] {
            assert!(
                translate_via(
                    vec![line()],
                    "en",
                    "key",
                    |_, _| true,
                    |_, _| Ok((status, body.as_bytes().to_vec()))
                )
                .is_err()
            );
        }
    }
}
