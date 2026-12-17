use super::{AppWindow, Crumb, FolderData, Request, cards::Cards, picker::PickerState};
use local_video_library::{
    config::AppPaths,
    db::{Db, FeedQuery, QueueCounts, SavedLibraryRoot},
    scanner::{
        media_tools::MediaTools,
        worker::{IndexEvent, IndexerController, Phase},
    },
    volume::{self, VolumeStatus},
};
use slint::{Image, Weak};
use std::{
    io,
    sync::mpsc::{Receiver, Sender},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const TOOLS_ERROR: &str = "Не удалось запустить FFmpeg или FFprobe. Проверьте установку Frame.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preparation {
    Scanning,
    Ready,
}

impl Preparation {
    // A committed snapshot remains usable offline or during a saved pause.
    fn show_cache(connected: bool, paused: bool, committed: bool, counts: QueueCounts) -> bool {
        if connected {
            paused && committed
        } else {
            committed || counts.pending == 0
        }
    }
}

pub struct Library {
    ui: Weak<AppWindow>,
    tx: Sender<Request>,
    base: AppPaths,
    paths: AppPaths,
    db: Db,
    root: Option<SavedLibraryRoot>,
    picker: PickerState,
    worker: Option<IndexerController>,
    session: u64,
    view: u64,
    query: FeedQuery,
    view_count: u32,
    counts: QueueCounts,
    preparation: Preparation,
    // Transient only. A changed mount point invalidates a running scanner,
    // even if removal and arrival are delivered in the same event batch.
    mount: Option<VolumeStatus>,
    problem: String,
}

impl Library {
    pub fn open(base: AppPaths, tx: Sender<Request>, ui: Weak<AppWindow>) -> Result<Self> {
        let slot = Db::open(&base.db)?.active_library()?;
        let paths = base.library(slot)?;
        let db = Db::open(&paths.db)?;
        let root = db.library_root()?;
        Ok(Self {
            ui,
            tx,
            base,
            paths,
            db,
            root,
            picker: PickerState::default(),
            worker: None,
            session: 0,
            view: 0,
            query: FeedQuery::default(),
            view_count: 0,
            counts: QueueCounts::default(),
            preparation: Preparation::Ready,
            mount: None,
            problem: String::new(),
        })
    }

    fn send(&self, apply: impl FnOnce(AppWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(apply);
    }

    fn label(&self) -> String {
        #[cfg(windows)]
        if let Some(VolumeStatus::Available(path)) = &self.mount
            && self
                .root
                .as_ref()
                .is_some_and(|r| r.relative_root.is_empty())
        {
            return format!(
                "Диск {}",
                path.display().to_string().trim_start_matches(r"\\?\")
            );
        }
        self.root
            .as_ref()
            .map(|r| r.label.clone())
            .unwrap_or_default()
    }

    fn choose(&mut self) -> Result<()> {
        let path = self.picker.selected()?;
        if path.starts_with(&self.base.data) {
            return Err(io::Error::other("App storage cannot be indexed").into());
        }
        let saved = volume::save_root(&path)?;
        if volume::resolve_root_path(&saved) == VolumeStatus::Disconnected {
            return Err(io::Error::other("Cannot resolve the selected root").into());
        }
        let registry = Db::open(&self.base.db)?;
        let slot = registry.library_slot(&saved)?;
        let paths = self.base.library(slot)?;
        let db = Db::open(&paths.db)?;
        db.save_library_root(&saved)?;
        registry.activate_library(slot)?;
        self.worker.take();
        self.paths = paths;
        self.db = db;
        self.root = Some(saved);
        self.query = FeedQuery::default();
        self.send(|w| {
            w.set_loading(true);
            w.invoke_selected();
        });
        self.start()
    }

    fn start(&mut self) -> Result<()> {
        self.session += 1;
        self.preparation = Preparation::Scanning;
        // Invalidate queued page/preview replies from the previous library.
        self.view += 1;
        let view = self.view;
        self.send(move |w| {
            w.set_loading(true);
            w.set_working(false);
            w.set_found(0);
            w.set_folders(Default::default());
            w.set_crumbs(Default::default());
            Cards::with(&w, |m| m.reset(view, 0));
        });
        self.problem.clear();
        self.counts = self.db.queue_counts()?;
        self.mount = self.root.as_ref().map(volume::resolve_root_path);
        let label = self.label();
        self.send(move |w| w.set_source_name(label.into()));
        if matches!(self.mount, Some(VolumeStatus::Available(_))) {
            let tx = self.tx.clone();
            let session = self.session;
            let worker = MediaTools::installed().map_err(|_| TOOLS_ERROR).and_then(|tools| {
                IndexerController::start_notifying(self.paths.clone(), tools, move |event| {
                    let _ = tx.send(Request::Index(session, event));
                }).map_err(|_| "Индексация недоступна. Проверьте доступ к библиотеке и другие окна Frame.")
            });
            match worker {
                Ok(w) => self.worker = Some(w),
                Err(message) => self.problem = message.into(),
            }
        }
        if Preparation::show_cache(
            self.worker.is_some(),
            self.db.user_paused()?,
            self.db.snapshot_ready()?,
            self.counts,
        ) {
            self.preparation = Preparation::Ready;
            self.load_view(true)?;
        }
        self.status();
        Ok(())
    }

    fn check(&mut self) -> Result<()> {
        if self.root.is_none() {
            return Ok(());
        }
        let mount = self.root.as_ref().map(volume::resolve_root_path);
        if self.mount != mount
            || !self.problem.is_empty()
            || self
                .worker
                .as_ref()
                .is_some_and(|w| matches!(w.state().phase, Phase::Faulted | Phase::Disconnected))
        {
            self.worker.take();
            self.start()?;
        }
        Ok(())
    }

    fn status(&self) {
        let state = self.worker.as_ref().map(|w| w.state());
        let total = self.counts.pending + self.counts.done + self.counts.failed;
        let phase = state.as_ref().map_or(Phase::Idle, |s| s.phase);
        let paused = state.as_ref().is_some_and(|s| s.user_paused);
        let working = matches!(phase, Phase::Scanning | Phase::Indexing | Phase::Paused) || paused;
        let scanning = working && self.preparation == Preparation::Scanning;
        let completed = self.counts.done
            + self.counts.failed
            + state
                .as_ref()
                .map_or(0, |s| (s.generated + s.failed) as i64);
        let failures = self.counts.failed + state.as_ref().map_or(0, |s| s.failed as i64);
        let progress = if total > 0 {
            (completed as f32 / total as f32).clamp(0., 1.)
        } else {
            0.
        };
        let text = if state.as_ref().is_some_and(|s| s.player_active) {
            "Индексация приостановлена".into()
        } else if scanning {
            String::new()
        } else if paused {
            format!("Пауза  ·  {completed} из {total}")
        } else if working {
            format!("Превью  ·  {completed} из {total}")
        } else if failures > 0 {
            format!("Без превью  ·  {failures}")
        } else {
            String::new()
        };
        let offline =
            self.mount == Some(VolumeStatus::Disconnected) || phase == Phase::Disconnected;
        let problem = if state.as_ref().is_some_and(|s| s.tools_unavailable) {
            TOOLS_ERROR.into()
        } else if phase == Phase::Faulted {
            "Ошибка индексации. Проверьте доступ к папке.".into()
        } else {
            self.problem.clone()
        };
        self.send(move |w| {
            w.set_offline(offline);
            w.set_problem(problem.into());
            w.set_scanning(scanning);
            w.set_missing_previews(failures > 0);
            w.set_working(working);
            w.set_paused(paused);
            w.set_progress(progress);
            w.set_total(total.min(i32::MAX as i64) as i32);
            w.set_status(text.into());
        });
    }

    fn load_view(&mut self, rewind: bool) -> Result<()> {
        if self.preparation != Preparation::Ready {
            return Ok(());
        }
        let label = self.label();
        let count = self.db.count_feed(&self.query)?;
        self.view_count = count;
        let mut crumbs = vec![(label, String::new())];
        let folders = if let Some(dir) = self.query.rel_dir.as_deref() {
            let mut path = String::new();
            for component in dir.split('/').filter(|s| !s.is_empty()) {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(component);
                crumbs.push((component.to_string(), path.clone()));
            }
            self.db.child_folders(dir, &self.query.search)?
        } else {
            Vec::new()
        };
        self.view += 1;
        let view = self.view;
        // Child folders are disjoint and their counts already include the
        // search filter. Use those counts without querying the disk again.
        let matches = folders.iter().fold(count, |n, f| n.saturating_add(f.count));
        self.send(move |w| {
            w.set_view_count(matches.min(i32::MAX as u32) as i32);
            w.set_crumbs(
                crumbs
                    .into_iter()
                    .map(|(name, path)| Crumb {
                        name: name.into(),
                        path: path.into(),
                    })
                    .collect::<Vec<_>>()
                    .as_slice()
                    .into(),
            );
            w.set_folders(
                folders
                    .into_iter()
                    .map(|f| FolderData {
                        name: f.name.into(),
                        count: f.count as i32,
                    })
                    .collect::<Vec<_>>()
                    .as_slice()
                    .into(),
            );
            Cards::with(&w, |m| m.reset(view, count));
            if rewind {
                w.invoke_rewind();
            }
            w.set_loading(false);
        });
        Ok(())
    }

    fn handle(&mut self, msg: Request) -> Result<()> {
        match msg {
            Request::Browse(i) => {
                let result = if i == -3 {
                    self.choose()
                } else {
                    self.picker.browse(i, &self.ui).map_err(Into::into)
                };
                if result.is_err() {
                    self.send(|w| {
                        w.set_choose_error(
                            "Не удалось открыть папку. Выберите доступную локальную папку.".into(),
                        );
                        w.invoke_directory_ready();
                    });
                }
            }
            Request::Filter(query) => {
                self.query = query;
                self.load_view(true)?;
            }
            Request::Page(view, start) if view == self.view => {
                let label = self.label();
                let rows = self.db.query_feed_page(
                    &FeedQuery {
                        offset: u32::try_from(start)?,
                        limit: super::cards::PAGE as u32,
                        ..self.query.clone()
                    },
                    self.view_count,
                )?;
                self.send(move |w| Cards::with(&w, |m| m.insert(view, start, rows, &label)));
            }
            Request::Prioritize(view, id) if view == self.view => {
                if let Some(worker) = &self.worker {
                    worker.prioritize(id);
                }
            }
            Request::Refresh(view, id) if view == self.view => {
                if let Some(row) = self.db.video_card(id)? {
                    let label = self.label();
                    self.send(move |w| Cards::with(&w, |m| m.update(view, row, &label)));
                }
            }
            Request::Preview(view, id, name) if view == self.view => {
                let pixels = self
                    .paths
                    .preview_bytes(id, &name)
                    .and_then(|bytes| Image::load_from_data(&bytes, Some("jpg")).ok())
                    .and_then(|image| image.to_rgb8());
                self.send(move |w| Cards::with(&w, |m| m.preview(view, id, pixels)));
            }
            Request::Index(session, event) if session == self.session => {
                match event {
                    IndexEvent::Progress(found) => {
                        self.send(move |w| w.set_found(found.min(i32::MAX as u64) as i32));
                        return Ok(());
                    }
                    IndexEvent::Scanned(counts) => {
                        if let Some(worker) = &self.worker {
                            let found = worker.state().scanned.min(i32::MAX as u64) as i32;
                            self.send(move |w| w.set_found(found));
                        }
                        self.counts = counts;
                        self.preparation = Preparation::Ready;
                        self.load_view(true)?;
                    }
                    IndexEvent::Card(id) if self.preparation == Preparation::Ready => {
                        self.send(move |w| Cards::with(&w, |m| m.refresh(id)));
                    }
                    IndexEvent::Card(_) | IndexEvent::State => {}
                }
                if let Some(worker) = &self.worker {
                    let phase = worker.state().phase;
                    if phase == Phase::Disconnected {
                        self.mount = Some(VolumeStatus::Disconnected);
                    }
                }
                self.status();
            }
            Request::Toggle => {
                if let Some(worker) = &self.worker {
                    if worker.state().user_paused {
                        worker.resume_user()
                    } else {
                        worker.pause_user()
                    }
                    self.status();
                }
            }
            Request::Check => self.check()?,
            _ => {}
        }
        Ok(())
    }

    fn error(&mut self) {
        self.problem = "Не удалось загрузить библиотеку. Проверьте доступ к базе.".into();
        self.status();
    }

    fn leave_player(&mut self, playback: &mut super::playback::Playback) -> Result<()> {
        playback.close(&self.db, self.worker.as_ref(), &self.ui)?;
        if self.query.continuing {
            self.load_view(false)?;
        }
        Ok(())
    }

    fn dispatch(
        &mut self,
        playback: &mut super::playback::Playback,
        msg: Option<Request>,
    ) -> Result<()> {
        use super::{PlayerAction, playback::Advance};
        let advance = match msg {
            Some(Request::Play(id))
                if !playback.visible() && self.preparation == Preparation::Ready =>
            {
                Advance::Play(id)
            }
            Some(Request::Control(PlayerAction::Back, _)) => Advance::Close,
            Some(Request::Backdrop(needed)) => {
                playback.set_backdrop_needed(needed, &self.ui);
                Advance::Stay
            }
            Some(Request::Control(op, value)) => playback
                .command(&self.db, op, value)?
                .map_or(Advance::Stay, Advance::Play),
            Some(Request::Check) if playback.visible() => {
                if self.mount != self.root.as_ref().map(volume::resolve_root_path) {
                    self.leave_player(playback)?;
                    self.check()?;
                }
                Advance::Stay
            }
            Some(Request::Browse(_) | Request::Toggle | Request::Filter(_))
                if playback.visible() =>
            {
                Advance::Stay
            }
            Some(other) => {
                self.handle(other)?;
                Advance::Stay
            }
            None => Advance::Stay,
        };
        let advance = match advance {
            Advance::Stay if playback.ticking() => playback.tick(&self.db, &self.ui)?,
            other => other,
        };
        match advance {
            Advance::Play(id) => playback.open(
                &self.db,
                self.root.as_ref(),
                self.worker.as_ref(),
                &self.ui,
                id,
            )?,
            Advance::Close => self.leave_player(playback)?,
            Advance::Stay => {}
        }
        Ok(())
    }

    pub fn run(mut self, rx: Receiver<Request>) {
        use std::{sync::mpsc::RecvTimeoutError, time::Duration};
        let mut playback = super::playback::Playback::default();
        if self.start().is_err() {
            self.error();
        }
        loop {
            let msg = if playback.ticking() {
                match rx.recv_timeout(Duration::from_millis(12)) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else if let Ok(msg) = rx.recv() {
                Some(msg)
            } else {
                break;
            };
            if matches!(msg, Some(Request::Quit)) {
                break;
            }
            if let Err(err) = self.dispatch(&mut playback, msg) {
                eprintln!("Library: {err}");
                if playback.visible() {
                    playback.failed(&self.db, self.worker.as_ref(), &self.ui);
                    let _ = self.check();
                } else {
                    self.error();
                }
            }
        }
        if playback.visible() {
            if let Some(worker) = &self.worker {
                worker.shutdown();
            }
            if let Err(e) = playback.close(&self.db, None, &self.ui) {
                eprintln!("Playback: {e}");
            }
        }
        self.worker.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_library_requires_a_complete_snapshot_even_if_paused() {
        let counts = QueueCounts {
            pending: 11000,
            ..Default::default()
        };
        assert!(!Preparation::show_cache(true, false, false, counts));
        assert!(!Preparation::show_cache(true, true, false, counts));
        assert!(!Preparation::show_cache(false, false, false, counts));
        assert!(Preparation::show_cache(false, false, true, counts));
        assert!(Preparation::show_cache(true, true, true, counts));
        assert!(!Preparation::show_cache(true, false, true, counts));
    }
}
