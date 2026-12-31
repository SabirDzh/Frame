//! One explicit import at a time. The background task owns only staging
//! files. Publishing and the database update belong to the library thread.
mod process;
mod tools;
pub(crate) use tools::vot_runtime;

use super::Library;
use crate::{AppWindow, Request, updates::DownloadCancel};
use local_video_library::{
    locale::tr,
    scanner::{
        files::{
            LibraryFiles,
            import::{Destination, Pending},
        },
        media_tools::MediaTools,
        worker::ImportSlot,
    },
    volume,
};
use std::{
    fs,
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle},
};

pub(crate) struct Finish {
    session: u64,
    public_url: Option<String>,
    result: Result<Pending, &'static str>,
    offer_update: bool,
}

pub(super) struct Job {
    cancel: Arc<DownloadCancel>,
    handle: JoinHandle<()>,
}
impl Job {
    pub(super) fn stop(&self) {
        self.cancel.cancel();
    }
    pub(super) fn shutdown(self) {
        self.stop();
        let _ = self.handle.join();
    }
}

struct Progress {
    cancel: Arc<DownloadCancel>,
    window: slint::Weak<AppWindow>,
    session: u64,
}
impl Progress {
    fn cancelled(&self) -> bool {
        self.cancel.cancelled()
    }
    fn check(&self) -> io::Result<()> {
        if self.cancelled() {
            return Err(ErrorKind::Interrupted.into());
        }
        Ok(())
    }
    fn set(&self, label: &'static str, percent: i32) {
        let session = self.session;
        let _ = self.window.upgrade_in_event_loop(move |w| {
            if w.get_catalog_token().parse::<u64>() == Ok(session) && w.get_download_active() {
                w.set_download_label(label.into());
                w.set_download_percent(percent);
            }
        });
    }
}
struct Scratch(PathBuf);
impl Scratch {
    fn new(base: &Path) -> io::Result<Self> {
        if volume::local_directory(base)? != base {
            return Err(ErrorKind::InvalidInput.into());
        }
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = base.join(format!("transfer-{}-{time}", std::process::id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        #[cfg(windows)]
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if volume::local_directory(&self.0).as_ref().ok() == Some(&self.0) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

struct Transfer {
    url: String,
    dest: Destination,
    slot: ImportSlot,
    base: PathBuf,
    install: bool,
    retry: bool,
}
impl Transfer {
    fn run(self, progress: &Progress, offer_update: &mut bool) -> Result<Pending, &'static str> {
        let storage = tr(
            "Проверьте доступ к папке и свободное место.",
            "Check folder access and free space.",
        );
        let scratch = Scratch::new(&self.base).map_err(|_| storage)?;
        let tools = tools::resolve(&self.base, &scratch.0, self.install, self.retry, progress)
            .map_err(|err| {
                if err.kind() == ErrorKind::AlreadyExists {
                    tr(
                        "Непроверенный файл мешает установить yt-dlp или Deno. Закройте Frame и переместите этот файл из каталога данных приложения (см. README).",
                        "An unverified file blocks the yt-dlp or Deno cache. Close Frame and move that file out of the application data directory (see README).",
                    )
                } else {
                    tr(
                        "Не удалось получить или проверить yt-dlp и Deno.",
                        "Couldn’t obtain or verify yt-dlp and Deno.",
                    )
                }
            })?;
        let media = MediaTools::installed().map_err(|_| {
            tr(
                "В сборке отсутствуют FFmpeg или FFprobe.",
                "Bundled FFmpeg or FFprobe is missing.",
            )
        })?;
        progress.check().map_err(|_| storage)?;
        progress.set(tr("Получение видео…", "Finding the video…"), -1);
        if let Err(err) = process::fetch(&tools, &scratch.0, &self.url, progress) {
            if err.kind() == ErrorKind::FileTooLarge {
                return Err(tr("Видео превышает 16 ГиБ.", "Video exceeds 16 GiB."));
            }
            if err.kind() == ErrorKind::TimedOut {
                return Err(tr(
                    "Сайт не отвечает. Повторите попытку.",
                    "The site timed out. Try again.",
                ));
            }
            if tools.system_yt && err.kind() == ErrorKind::Unsupported {
                *offer_update = true;
                return Err(tr(
                    "Загрузка не удалась. Можно повторить с версией yt-dlp для Frame.",
                    "Download failed. Retry with Frame’s version of yt-dlp.",
                ));
            }
            return Err(
                if matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::Unsupported
                ) {
                    tr(
                        "Сайт ограничил доступ или требует входа.",
                        "The site denied access or requires sign-in.",
                    )
                } else {
                    tr(
                        "Проверьте ссылку и сеть. Сайт или формат могут не поддерживаться.",
                        "Check the link and connection. The site or format may be unsupported.",
                    )
                },
            );
        }
        let prepared = self
            .slot
            .assemble(&media, &scratch.0, &|| progress.cancelled(), &|waiting| {
                progress.set(
                    if waiting {
                        tr(
                            "Ожидание плеера или индексации…",
                            "Waiting for playback or indexing…",
                        )
                    } else {
                        tr("Проверка видео и звука…", "Checking video and audio…")
                    },
                    -1,
                );
            })
            .map_err(|_| {
                tr(
                    "Не удалось собрать видео. Проверьте формат и свободное место.",
                    "Couldn’t assemble the video. Check the format and free space.",
                )
            })?;
        let mut title = String::new();
        if let Ok(f) = fs::File::open(scratch.0.join("title.txt")) {
            let _ = f.take(2048).read_to_string(&mut title);
        }
        progress.set(tr("Сохранение в библиотеку…", "Saving to the library…"), -1);
        self.dest
            .stage(prepared, title.lines().next().unwrap_or("Video"), &|| {
                progress.cancelled()
            })
            .map_err(|_| storage)
    }
}

impl Library {
    pub(super) fn offer_tools(&self) {
        let missing = tools::missing(&self.base.data, self.retry_download);
        self.send(move |w| w.set_download_install(missing));
    }

    pub(super) fn begin_download(&mut self, dir: &str, url: &str, install: bool) {
        if self.download.is_some() || !process::valid_link(url.trim()) {
            self.send(|w| {
                w.invoke_file_result(
                    tr(
                        "Вставьте одну HTTPS-ссылку на видео.",
                        "Paste a single HTTPS video link.",
                    )
                    .into(),
                    true,
                )
            });
            return;
        }
        let Some(dest) = self.root.as_ref().and_then(|saved| {
            LibraryFiles::open(&self.db, saved, &self.base.data)
                .and_then(|f| f.destination(dir))
                .ok()
        }) else {
            self.send(|w| {
                w.invoke_file_result(
                    tr("Выберите доступную папку.", "Choose a writable folder.").into(),
                    true,
                )
            });
            return;
        };
        let session = self.session;
        let tx = self.tx.clone();
        let Some(worker) = self.worker.as_ref() else {
            self.send(|w| {
                w.invoke_file_result(
                    tr(
                        "Проверьте установку Frame и подключение диска.",
                        "Check the Frame installation and the drive.",
                    )
                    .into(),
                    true,
                )
            });
            return;
        };
        let task = Transfer {
            slot: worker.import_slot(),
            url: url.trim().into(),
            dest,
            install,
            base: self.base.data.clone(),
            retry: self.retry_download,
        };
        let cancel = Arc::new(DownloadCancel::default());
        let progress = Progress {
            session,
            window: self.ui.clone(),
            cancel: cancel.clone(),
        };
        self.send(|w| {
            w.set_download_label(Default::default());
            w.set_download_percent(-1);
            w.invoke_download_started();
        });
        match thread::Builder::new()
            .name("video-download".into())
            .spawn(move || {
                let mut offer_update = false;
                let public_url = crate::translation::public_url(&task.url);
                let result = task.run(&progress, &mut offer_update);
                let _ = tx.send(Request::Downloaded(Box::new(Finish {
                    session,
                    public_url,
                    result,
                    offer_update,
                })));
            }) {
            Ok(handle) => self.download = Some(Job { cancel, handle }),
            Err(_) => self.send(|w| {
                w.invoke_download_finished(
                    tr(
                        "Не удалось начать загрузку.",
                        "Couldn’t start the download.",
                    )
                    .into(),
                    true,
                )
            }),
        }
    }

    pub(super) fn finish_download(&mut self, finish: Finish) {
        let Some(job) = self.download.take() else {
            return;
        };
        let _ = job.handle.join();
        if finish.session != self.session || job.cancel.cancelled() {
            self.send(|w| {
                w.invoke_download_finished(
                    tr("Загрузка отменена", "Download cancelled").into(),
                    false,
                )
            });
            return;
        }
        self.retry_download = finish.offer_update;
        self.offer_tools();
        let result = finish.result.and_then(|pending| {
            let saved = self
                .root
                .as_ref()
                .ok_or(tr("Диск отключён", "Drive disconnected"))?;
            LibraryFiles::open(&self.db, saved, &self.base.data)
                .and_then(|f| f.publish_download(pending))
                .map_err(|_| {
                    tr(
                        "Папка изменилась или недоступна.",
                        "The folder changed or is unavailable.",
                    )
                })
        });
        match result {
            Ok((_, id)) => {
                if let (Some(id), Some(url)) = (id, finish.public_url) {
                    let _ = self.db.remember_video_source(id, &url);
                }
                if let Some(worker) = &self.worker {
                    if let Some(id) = id {
                        worker.imported(id);
                    } else {
                        worker.request_scan();
                    }
                }
                if let Ok(counts) = self.db.queue_counts() {
                    self.counts = counts;
                }
                let ok = self.load_view(false).is_ok() && id.is_some();
                self.status();
                self.send(move |w| {
                    w.invoke_download_finished(
                        if ok {
                            tr("Видео сохранено", "Video saved")
                        } else {
                            tr(
                                "Видео сохранено. Обновите список.",
                                "Video saved. Refresh the library.",
                            )
                        }
                        .into(),
                        false,
                    )
                });
            }
            Err(message) => self.send(move |w| w.invoke_download_finished(message.into(), true)),
        }
    }
}
