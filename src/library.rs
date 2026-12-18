pub(crate) mod manage;
use super::{AppWindow, Crumb, FolderData, Request, cards::Cards, picker::PickerState};
use local_video_library::locale::tr;
use local_video_library::{
    config::AppPaths,
    db::{Db, DisplaySettings, FeedQuery, PreviewSettings, QueueCounts, SavedLibraryRoot, Sort},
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
const INDEX_ERROR: &str =
    "Индексация недоступна. Проверьте доступ к библиотеке и другие окна Frame.";
const DB_ERROR: &str = "Не удалось загрузить библиотеку. Проверьте доступ к базе.";
const TOOLS_ERROR: &str = "Не удалось запустить FFmpeg или FFprobe. Проверьте установку Frame.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preparation {
    Scanning,
    Ready,
}

impl Preparation {
    // Do not expose a partial first import. A committed list is always
    // usable, including during a manual pause or after a remount.
    fn show_cache(connected: bool, committed: bool, counts: QueueCounts) -> bool {
        committed || (!connected && counts.pending == 0)
    }
}

pub struct Library {
    ui: Weak<AppWindow>,
    tx: Sender<Request>,
    base: AppPaths,
    paths: AppPaths,
    db: Db,
    previews: PreviewSettings,
    pub display: DisplaySettings,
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
        let registry = Db::open(&base.db)?;
        let slot = registry.active_library()?;
        let previews = registry.preview_settings()?;
        let paths = base.library(slot)?;
        let db = Db::open(&paths.db)?;
        let root = db.library_root()?;
        Ok(Self {
            ui,
            tx,
            base,
            paths,
            db,
            previews,
            display: registry.display_settings()?,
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

    fn publish_preview_settings(&self, failed: bool) {
        let settings = self.previews;
        self.send(move |w| {
            w.set_preview_autoplay(settings.autoplay);
            w.set_preview_history(settings.history);
            w.set_preview_settings_error(failed);
        });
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
                "{} {}",
                tr("Диск", "Drive"),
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
        let root = self.root.clone();
        let session = self.session;
        self.send(move |w| {
            crate::share::bind_catalog(&w, root, session);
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
            #[cfg(target_os = "macos")]
            local_video_library::player::prepare_playback();
            let tx = self.tx.clone();
            let session = self.session;
            let worker = MediaTools::installed()
                .map_err(|_| TOOLS_ERROR)
                .and_then(|tools| {
                    IndexerController::start_notifying(self.paths.clone(), tools, move |event| {
                        let _ = tx.send(Request::Index(session, event));
                    })
                    .map_err(|_| INDEX_ERROR)
                });
            match worker {
                Ok(w) => self.worker = Some(w),
                Err(message) => self.problem = message.into(),
            }
        }
        if Preparation::show_cache(
            self.worker.is_some(),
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
        let completed = self.counts.done
            + self.counts.failed
            + state
                .as_ref()
                .map_or(0, |s| (s.generated + s.failed) as i64);
        // A playback lock also pauses an idle worker. That is not new work,
        // and must not flash the indexer's controls on every card hover.
        let working = matches!(phase, Phase::Scanning | Phase::Indexing)
            || paused
            || (phase == Phase::Paused && completed < total);
        let scanning = working && self.preparation == Preparation::Scanning;
        let failures = self.counts.failed + state.as_ref().map_or(0, |s| s.failed as i64);
        let progress = if total > 0 {
            (completed as f32 / total as f32).clamp(0., 1.)
        } else {
            0.
        };
        let text = if working && state.as_ref().is_some_and(|s| s.player_active) {
            tr("Индексация приостановлена", "Indexing paused").into()
        } else if scanning {
            String::new()
        } else if paused {
            format!(
                "{}  ·  {completed} {} {total}",
                tr("Пауза", "Paused"),
                tr("из", "of")
            )
        } else if phase == Phase::Scanning {
            tr("Обновление списка…", "Refreshing library…").into()
        } else if working {
            format!(
                "{}  ·  {completed} {} {total}",
                tr("Превью", "Previews"),
                tr("из", "of")
            )
        } else if failures > 0 {
            format!("{}  ·  {failures}", tr("Без превью", "No preview"))
        } else {
            String::new()
        };
        let offline =
            self.mount == Some(VolumeStatus::Disconnected) || phase == Phase::Disconnected;
        let problem = if state.as_ref().is_some_and(|s| s.tools_unavailable) {
            TOOLS_ERROR.into()
        } else if phase == Phase::Faulted {
            tr(
                "Ошибка индексации. Проверьте доступ к папке.",
                "Indexing failed. Check folder access.",
            )
            .into()
        } else {
            self.problem.clone()
        };
        let problem = match problem.as_str() {
            TOOLS_ERROR => tr(
                TOOLS_ERROR,
                "Couldn’t start FFmpeg or FFprobe. Check the Frame installation.",
            )
            .to_owned(),
            INDEX_ERROR => tr(
                INDEX_ERROR,
                "Indexing unavailable. Check folder access and other Frame windows.",
            )
            .to_owned(),
            DB_ERROR => tr(
                DB_ERROR,
                "Couldn’t load the library. Check database access.",
            )
            .to_owned(),
            _ => problem,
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
            Request::Display(value) => {
                let changed = self.display.language != value.language;
                let saved = Db::open(&self.base.db)
                    .and_then(|db| db.save_display_settings(value))
                    .is_ok();
                if saved {
                    self.display = value;
                }
                let previous = self.display;
                self.send(move |w| {
                    if !saved {
                        let _ = super::apply_display(&w, previous);
                    }
                    w.set_preview_settings_error(!saved);
                });
                if changed {
                    self.status();
                    let label = self.label();
                    self.send(move |w| w.set_source_name(label.into()));
                    self.load_view(false)?;
                }
            }
            Request::PreviewSettings(settings) => {
                let result =
                    Db::open(&self.base.db).and_then(|db| db.save_preview_settings(settings));
                if result.is_ok() {
                    self.previews = settings;
                }
                self.publish_preview_settings(result.is_err());
            }
            Request::Browse(i) => {
                let result = if i == -3 {
                    self.choose()
                } else {
                    self.picker.browse(i, &self.ui).map_err(Into::into)
                };
                if result.is_err() {
                    self.send(|w| {
                        w.set_choose_error(
                            tr(
                                "Не удалось открыть папку. Выберите доступную локальную папку.",
                                "Couldn’t open this folder. Choose an accessible local folder.",
                            )
                            .into(),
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
            Request::Reorder(view, starts) if view == self.view => {
                // A newly known duration can turn a recent item into a
                // completed video, which also changes the size of the list.
                if self.query.continuing && self.db.count_feed(&self.query)? != self.view_count {
                    self.load_view(false)?;
                } else {
                    let label = self.label();
                    let pages = self
                        .db
                        .reordered_pages(&self.query, self.view_count, &starts)?;
                    self.send(move |w| Cards::with(&w, |m| m.reorder(view, pages, &label)));
                }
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
                        if self.preparation == Preparation::Scanning {
                            self.send(move |w| w.set_found(found.min(i32::MAX as u64) as i32));
                        }
                        return Ok(());
                    }
                    IndexEvent::Scanned(counts, changed) => {
                        if let Some(worker) = &self.worker {
                            let found = worker.state().scanned.min(i32::MAX as u64) as i32;
                            self.send(move |w| w.set_found(found));
                        }
                        self.counts = counts;
                        let first = self.preparation != Preparation::Ready;
                        self.preparation = Preparation::Ready;
                        if first || changed {
                            self.load_view(first)?;
                        }
                    }
                    IndexEvent::Card(id) if self.preparation == Preparation::Ready => {
                        if matches!(self.query.sort, Sort::Shortest | Sort::Longest) {
                            let view = self.view;
                            self.send(move |w| Cards::schedule_reorder(&w, view));
                        } else {
                            self.send(move |w| Cards::with(&w, |m| m.refresh(id)));
                        }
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
            Request::Rescan => {
                self.check()?;
                if let Some(worker) = &self.worker
                    && worker.state().phase != Phase::Scanning
                {
                    worker.request_scan();
                    self.status();
                }
            }
            Request::Check => self.check()?,
            _ => {}
        }
        Ok(())
    }

    fn error(&mut self) {
        self.problem = DB_ERROR.into();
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
        handoff: Option<i64>,
    ) -> Result<()> {
        use super::{PlayerAction, playback::Advance};
        let previous = playback.current_id();
        let session = self.session;
        let advance = match msg {
            Some(Request::Play(id))
                if !playback.visible() && self.preparation == Preparation::Ready =>
            {
                Advance::Play(id, handoff)
            }
            Some(Request::Manage(command)) => {
                self.manage(command, playback.visible());
                Advance::Stay
            }
            Some(Request::Note(event)) => playback.note(&self.db, &self.ui, event)?,
            Some(Request::Translation(event)) => {
                playback.translate(event, self.root.as_ref(), &self.ui, self.tx.clone());
                Advance::Stay
            }
            Some(Request::PlayFollowing(serial, id)) => {
                playback.choose_following(&self.db, serial, id)?
            }
            Some(Request::FollowingPage(serial, start)) => {
                if let Some(anchor) = playback.catalog_anchor(serial) {
                    let label = self.label();
                    let rows = self.db.following_page(anchor, start, super::cards::PAGE)?;
                    self.send(move |w| {
                        Cards::with_following(&w, |m| m.insert(serial, start, rows, &label))
                    });
                }
                Advance::Stay
            }
            Some(Request::FollowingPreview(serial, id, name)) => {
                if playback.catalog_anchor(serial).is_some() {
                    let pixels = self
                        .paths
                        .preview_bytes(id, &name)
                        .and_then(|bytes| Image::load_from_data(&bytes, Some("jpg")).ok())
                        .and_then(|image| image.to_rgb8());
                    self.send(move |w| {
                        Cards::with_following(&w, |m| m.preview(serial, id, pixels))
                    });
                }
                Advance::Stay
            }
            Some(Request::Control(PlayerAction::Back, _)) => Advance::Close,
            Some(Request::Control(
                op @ (PlayerAction::Sleep | PlayerAction::Voice | PlayerAction::Balance),
                value,
            )) => {
                playback.configure(&self.ui, op, value);
                Advance::Stay
            }
            Some(Request::Backdrop(needed)) => {
                playback.set_backdrop_needed(needed, &self.ui);
                Advance::Stay
            }
            Some(Request::Control(op, value)) => playback.command(&self.db, op, value)?,
            Some(Request::Check) if playback.visible() => {
                if self.mount != self.root.as_ref().map(volume::resolve_root_path) {
                    self.leave_player(playback)?;
                    self.check()?;
                }
                Advance::Stay
            }
            Some(Request::Browse(-3)) if playback.visible() => {
                self.leave_player(playback)?;
                self.handle(Request::Browse(-3))?;
                Advance::Stay
            }
            Some(other) => {
                self.handle(other)?;
                Advance::Stay
            }
            None => Advance::Stay,
        };
        let advance = match advance {
            Advance::Stay
                if playback.ticking() || playback.timer_wait().is_some_and(|d| d.is_zero()) =>
            {
                playback.tick(&self.db, &self.ui)?
            }
            other => other,
        };
        match advance {
            Advance::Play(id, restart) => playback.open(
                &self.db,
                self.root.as_ref(),
                self.worker.as_ref(),
                &self.ui,
                id,
                restart,
            )?,
            Advance::Close => self.leave_player(playback)?,
            Advance::Stay => {}
        }
        if let Some(id) = previous
            && playback.current_id() != previous
            && session == self.session
            && !self.query.continuing
        {
            self.refresh_progress(id)?;
        }
        Ok(())
    }

    fn refresh_progress(&self, id: i64) -> Result<()> {
        if let Some(row) = self.db.video_card(id)? {
            let view = self.view;
            let fraction = super::cards::progress(&row);
            self.send(move |w| Cards::with(&w, |m| m.set_progress(view, id, fraction)));
        }
        Ok(())
    }

    fn stop_hover(&mut self, hover: &mut Option<super::hover::Hover>) -> Result<()> {
        if let Some(player) = hover.take() {
            let changed = player.finish(&self.db);
            if let Some(w) = &self.worker {
                w.set_player_active(false);
            }
            self.send(|w| {
                w.set_hover_id(Default::default());
                w.set_hover_tracks(Default::default());
                w.set_hover_duration(0.);
                w.set_hover_elapsed(0.);
                w.set_hover_image(Image::default());
            });
            if let Some(id) = changed? {
                if self.query.continuing {
                    // Refresh order/membership only after leaving the card.
                    self.load_view(false)?;
                } else {
                    self.refresh_progress(id)?;
                }
            }
        }
        Ok(())
    }

    pub fn run(mut self, rx: Receiver<Request>) {
        use std::{sync::mpsc::RecvTimeoutError, time::Duration};
        let mut playback = super::playback::Playback::default();
        let mut hover: Option<super::hover::Hover> = None;
        self.publish_preview_settings(false);
        if self.start().is_err() {
            self.error();
        }
        loop {
            let wait = if playback.ticking() || hover.is_some() {
                Some(Duration::from_millis(if hover.is_some() { 64 } else { 12 }))
            } else {
                playback.timer_wait()
            };
            let msg = if let Some(wait) = wait {
                match rx.recv_timeout(wait) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else if let Ok(msg) = rx.recv() {
                Some(msg)
            } else {
                break;
            };
            // Stop the small player before changing roots, starting playback,
            // or handing the disk back to the background indexer.
            if let Some(h) = &mut hover {
                match msg {
                    Some(Request::HoverSeek(id, fraction)) => h.seek(id, fraction),
                    Some(Request::HoverToggle(id, control)) => h.toggle(id, control),
                    _ => {}
                }
            }
            let handoff = match (&msg, &hover) {
                (Some(Request::Play(id)), Some(h)) => h.handoff(*id),
                _ => None,
            };
            let cancel = matches!(
                msg,
                Some(
                    Request::Hover(_)
                        | Request::Manage(_)
                        | Request::Display(_)
                        | Request::PreviewSettings(_)
                        | Request::Play(_)
                        | Request::Quit
                        | Request::Check
                        | Request::Rescan
                        | Request::Browse(_)
                        | Request::Filter(_)
                        | Request::Toggle
                        | Request::Index(_, IndexEvent::Scanned(_, true))
                )
            );
            let finished = !cancel
                && hover
                    .as_mut()
                    .is_some_and(|h| match h.tick(&self.db, &self.ui) {
                        Ok(playing) => !playing,
                        Err(e) => {
                            eprintln!("Preview position: {e}");
                            true
                        }
                    });
            if (cancel || finished)
                && let Err(e) = self.stop_hover(&mut hover)
            {
                eprintln!("Preview: {e}");
                self.error();
            }
            if let Some(Request::Hover(key)) = msg {
                if let (Some(id), Some(root)) = (key, self.root.as_ref())
                    && self.previews.autoplay
                    && !playback.visible()
                    && self.preparation == Preparation::Ready
                    && self
                        .worker
                        .as_ref()
                        .is_none_or(|w| w.pause_for_playback(Duration::from_secs(2)))
                {
                    hover =
                        super::hover::Hover::open(&self.db, root, id, self.previews.history).ok();
                    if hover.is_none()
                        && let Some(w) = &self.worker
                    {
                        w.set_player_active(false);
                    }
                }
                continue;
            }
            if matches!(msg, Some(Request::Quit)) {
                break;
            }
            if let Err(err) = self.dispatch(&mut playback, msg, handoff) {
                eprintln!("Library: {err}");
                if playback.visible() {
                    playback.failed(&self.db, self.worker.as_ref(), &self.ui);
                    let _ = self.check();
                } else {
                    self.error();
                }
            }
        }
        if let Err(e) = self.stop_hover(&mut hover) {
            eprintln!("Preview: {e}");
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
    fn hover_settings_survive_reopening_the_registry_with_another_library() {
        let tmp = crate::common::Temp::new();
        let data = tmp.path().join("LocalVideoLibrary");
        let base = AppPaths {
            db: data.join("library.sqlite"),
            thumbs: data.join("thumbs"),
            logs: data.join("logs"),
            data,
        };
        std::fs::create_dir_all(&base.thumbs).unwrap();
        std::fs::create_dir_all(&base.logs).unwrap();
        let (tx, _) = std::sync::mpsc::channel();
        let mut library = Library::open(base.clone(), tx.clone(), Weak::default()).unwrap();
        assert_eq!(library.display, DisplaySettings::default());
        let display = DisplaySettings {
            language: 2,
            theme: 1,
            show_paths: false,
        };
        library.handle(Request::Display(display)).unwrap();
        let settings = PreviewSettings {
            autoplay: true,
            history: false,
        };
        library.handle(Request::PreviewSettings(settings)).unwrap();
        let mut root = volume::save_root(tmp.path()).unwrap();
        library.db.save_library_root(&root).unwrap();
        root.relative_root = "other".into();
        let slot = library.db.library_slot(&root).unwrap();
        assert_ne!(slot, 0);
        library.db.activate_library(slot).unwrap();
        drop(library);
        let reloaded = Library::open(base.clone(), tx, Weak::default()).unwrap();
        assert_ne!(reloaded.paths.db, base.db);
        assert_eq!(reloaded.previews, settings);
        assert_eq!(reloaded.display, display);
        let registry = Db::open(&base.db).unwrap();
        assert!(
            registry
                .save_display_settings(DisplaySettings {
                    theme: 3,
                    ..display
                })
                .is_err()
        );
        assert_eq!(registry.display_settings().unwrap(), display);
    }

    #[test]
    fn cached_library_requires_a_complete_snapshot_even_if_paused() {
        let counts = QueueCounts {
            pending: 11000,
            ..Default::default()
        };
        assert!(!Preparation::show_cache(true, false, counts));
        assert!(!Preparation::show_cache(false, false, counts));
        assert!(Preparation::show_cache(false, true, counts));
        assert!(Preparation::show_cache(true, true, counts));
    }
}
