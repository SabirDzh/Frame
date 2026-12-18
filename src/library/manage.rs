use super::{Library, Preparation};
use crate::{AppWindow, FileAction, Request};
use local_video_library::{locale::tr, scanner::files::LibraryFiles};
use slint::ComponentHandle;
use std::{
    io::{self, ErrorKind},
    sync::mpsc::Sender,
    time::Duration,
};

pub(crate) struct Command {
    session: u64,
    action: FileAction,
    token: String,
    original: String,
    value: String,
}

pub(crate) fn bind(window: &AppWindow, tx: Sender<Request>) {
    let weak = window.as_weak();
    window.on_manage(move |action, token, original, value| {
        if let Some(w) = weak.upgrade() {
            let cmd = Command {
                session: w.get_catalog_token().parse().unwrap_or_default(),
                action,
                token: token.to_string(),
                original: original.to_string(),
                value: value.to_string(),
            };
            if tx.send(Request::Manage(cmd)).is_err() {
                w.invoke_file_result(
                    tr("Библиотека недоступна", "Library unavailable").into(),
                    true,
                );
            }
        }
    });
}

impl Library {
    pub(super) fn manage(&mut self, cmd: Command, playing: bool) {
        use FileAction::*;
        let writing = matches!(cmd.action, Rename | MoveFile | Trash | Create);
        let busy = tr(
            "Дождитесь остановки плеера или индексатора.",
            "Wait for playback or indexing to stop.",
        );
        if cmd.session != self.session || self.preparation != Preparation::Ready {
            return;
        }
        let worker = self.worker.as_ref();
        if writing
            && (playing || worker.is_none_or(|w| !w.pause_for_playback(Duration::from_secs(2))))
        {
            self.send(move |w| w.invoke_file_result(busy.into(), true));
            return;
        }
        let result = self.perform(&cmd);
        if writing && let Some(worker) = worker {
            if result.is_ok() {
                worker.files_changed();
                if let Ok(counts) = self.db.queue_counts() {
                    self.counts = counts;
                }
            } else if result
                .as_ref()
                .is_err_and(|e| e.get_ref().is_some_and(|e| e.is::<rusqlite::Error>()))
            {
                // A failed commit after the OS call requires reconciliation.
                worker.request_scan();
            }
            worker.set_player_active(false);
        }
        match result {
            Ok(()) if writing => {
                if self.load_view(false).is_err() {
                    self.error();
                }
                self.status();
                let text = match cmd.action {
                    Create => tr("Папка создана", "Folder created"),
                    Trash => tr("Видео перемещено в корзину", "Video moved to trash"),
                    MoveFile => tr("Видео перемещено", "Video moved"),
                    _ => tr("Видео переименовано", "Video renamed"),
                };
                self.send(move |w| w.invoke_file_result(text.into(), false));
            }
            Ok(()) => {}
            Err(err) => {
                let text = match err.kind() {
                    ErrorKind::AlreadyExists => tr(
                        "Имя уже занято. Выберите другое имя или папку.",
                        "Name already in use. Choose another name or folder.",
                    ),
                    ErrorKind::NotFound => tr(
                        "Файл или папка изменились. Обновите список.",
                        "File or folder changed. Refresh the list.",
                    ),
                    ErrorKind::InvalidInput => tr(
                        "Укажите допустимое имя без разделителей пути.",
                        "Enter a valid name without path separators.",
                    ),
                    _ if cmd.action == Trash => tr(
                        "Не удалось переместить видео в корзину.",
                        "Couldn’t move the video to the system trash.",
                    ),
                    _ => tr(
                        "Операция недоступна. Проверьте диск и права доступа.",
                        "Operation unavailable. Check the drive and permissions.",
                    ),
                };
                self.send(move |w| {
                    if cmd.action == Browse {
                        w.set_selectable_destination(false);
                    }
                    w.invoke_file_result(text.into(), true);
                });
            }
        }
    }

    fn perform(&self, cmd: &Command) -> io::Result<()> {
        use FileAction::*;
        let root = self.root.as_ref().ok_or(ErrorKind::NotFound)?;
        let files = LibraryFiles::open(&self.db, root, &self.base.data)?;
        match cmd.action {
            Create if self.query.rel_dir.as_ref() == Some(&cmd.original) => {
                files.create(&cmd.original, &cmd.value)
            }
            Browse => {
                let names = files.children(&cmd.value)?;
                let dir = cmd.value.clone();
                let different = cmd
                    .original
                    .rsplit_once('/')
                    .map_or("", |(parent, _)| parent)
                    != dir;
                self.send(move |w| {
                    w.set_selectable_destination(different);
                    w.set_destination_parent(
                        dir.rsplit_once('/').map_or("", |(parent, _)| parent).into(),
                    );
                    w.set_destination(dir.into());
                    w.set_destinations(
                        names
                            .into_iter()
                            .map(slint::SharedString::from)
                            .collect::<Vec<_>>()
                            .as_slice()
                            .into(),
                    );
                    w.invoke_folders_ready();
                });
                Ok(())
            }
            CopyPath | Rename | MoveFile | Trash => {
                let card = files.card(&cmd.original, &cmd.token)?;
                match cmd.action {
                    CopyPath => {
                        let path = files.absolute(&card)?;
                        self.send(move |w| {
                            w.invoke_copy_path(path.into());
                            w.invoke_file_result(
                                tr("Путь скопирован", "Path copied").into(),
                                false,
                            );
                        });
                        Ok(())
                    }
                    Rename => files.rename(&card, &cmd.value),
                    MoveFile => files.move_file(&card, &cmd.value),
                    Trash => files.recycle(&card),
                    _ => unreachable!(),
                }
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
}
