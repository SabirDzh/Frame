//! One sleeping worker, independent of the player and UI timers. Credentials
//! supplied without consent to persist are retained only for an outstanding
//! cleanup in this process and are never reused for another submission.
use super::{
    AppWindow, Result, Token,
    cache::{Cache, now},
    credentials, disk, vot,
};
use local_video_library::{config::AppPaths, locale::tr};
use slint::{ComponentHandle, Weak};
use std::{
    sync::{
        OnceLock,
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

pub(super) enum Work {
    Wake(Option<String>),
    Retry(String, bool),
    Forget,
    Stop,
}
static JOBS: OnceLock<Sender<Work>> = OnceLock::new();
static WORKER: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

pub(super) fn stop() {
    post(Work::Stop);
    if let Some(task) = WORKER.lock().unwrap().take() {
        let _ = task.join();
    }
}

pub(super) fn post(work: Work) -> bool {
    JOBS.get().is_some_and(|tx| tx.send(work).is_ok())
}
pub(super) fn bind(w: &AppWindow) {
    let weak = w.as_weak();
    w.on_forget_disk(move || {
        if let Some(w) = weak.upgrade() {
            w.set_disk_busy(post(Work::Forget));
        }
    });
    let weak = w.as_weak();
    w.on_clean_disk(move |value, remember| {
        if let Some(w) = weak.upgrade() {
            w.set_disk_busy(post(Work::Retry(value.trim().to_owned(), remember)));
        }
    });
}

pub fn start(window: &AppWindow) {
    let (tx, rx) = mpsc::channel();
    if JOBS.set(tx).is_err() {
        return;
    }
    let ui = window.as_weak();
    let task = std::thread::Builder::new()
        .name("vot-maintenance".into())
        .spawn(move || {
            let mut state = State::default();
            let mut work = Work::Wake(None);
            loop {
                if matches!(work, Work::Stop) {
                    break;
                }
                let wait = state.process(work, &ui);
                match rx.recv_timeout(wait) {
                    Ok(next) => work = next,
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => work = Work::Wake(None),
                }
            }
        });
    match task {
        Ok(task) => *WORKER.lock().unwrap() = Some(task),
        Err(_) => window.invoke_notice(vot::storage().into()),
    }
}
const DAY: Duration = Duration::from_secs(86400);
#[derive(Default)]
struct State {
    ephemeral: Option<String>,
    next_backup: Option<Instant>,
    backoff: u64,
    startup: bool,
}
impl State {
    fn retry(&mut self, cache: &Cache) -> Result<()> {
        let saved;
        let auth = if let Some(value) = self.ephemeral.as_ref() {
            value
        } else {
            saved = credentials::load()?.ok_or_else(|| {
                tr(
                    "Для очистки Диска введите токен в VOT → С устройства.",
                    "Enter the Disk token in VOT → Local file to finish cleanup.",
                )
            })?;
            &saved
        };
        let result = disk::retry(auth, &cache.dir, &Token::default());
        if result == Err(disk::invalid_token()) {
            let removed = credentials::reject(auth);
            self.ephemeral = None;
            removed?;
        }
        result
    }

    fn process(&mut self, work: Work, ui: &Weak<AppWindow>) -> Duration {
        let manual = matches!(work, Work::Retry(..) | Work::Forget);
        let mut pending = None;
        let mut wait = DAY;
        let mut message = "";
        let mut announce = false;
        let run = || -> Result<()> {
            match work {
                Work::Forget => {
                    self.ephemeral = None;
                    credentials::forget()?;
                    message = tr(
                        "Токен удалён с устройства.",
                        "Token removed from this device.",
                    );
                    return Ok(());
                }
                Work::Wake(Some(value)) => {
                    self.ephemeral = Some(value);
                    self.backoff = 0;
                }
                Work::Retry(value, remember) => {
                    self.ephemeral = None;
                    if !value.is_empty() {
                        let token = Token::default();
                        disk::authorize(&value, &token)?;
                        if remember {
                            credentials::save(&value)?;
                        }
                        self.ephemeral = Some(value);
                    }
                }
                _ => {}
            }
            let paths = AppPaths::resolve().map_err(|_| vot::storage())?;
            let cache = Cache::open(&paths.data)?;
            pending = Some(disk::pending(&cache.dir));
            // An inaccessible keychain must not prevent local recovery.
            let cleanup = if pending == Some(true) {
                let result = self.retry(&cache);
                pending = Some(disk::pending(&cache.dir));
                result
            } else {
                Ok(())
            };
            if pending == Some(false) {
                self.ephemeral = None;
                self.backoff = 0;
                if manual {
                    message = tr("Очистка Диска подтверждена.", "Disk cleanup confirmed.");
                }
            }
            if !self.startup {
                if cache.restore().is_err() {
                    message = tr(
                        "Не удалось проверить резервную копию VOT.",
                        "Could not verify VOT backup.",
                    );
                    announce = true;
                }
                cache.sweep("")?;
                self.startup = true;
            }
            if self.next_backup.is_none_or(|at| Instant::now() >= at) {
                let seconds = cache.seconds_until_backup(now());
                if seconds == 0 {
                    cache.snapshot(now()).map_err(|_| vot::storage())?;
                }
                // An initially empty cache has no snapshot. Wake on the
                // first completed translation to back it up without a restart.
                self.next_backup = cache.has_snapshot().then(|| {
                    Instant::now()
                        + if seconds == 0 {
                            DAY
                        } else {
                            Duration::from_secs(seconds)
                        }
                });
            }
            cleanup
        };
        let result = run();
        if let Err(reason) = result {
            message = reason;
            self.backoff = (self.backoff * 2).clamp(15, 900);
            wait = Duration::from_secs(self.backoff);
        }
        let saved = credentials::exists();
        if let Err(err) = saved {
            message = err;
        }
        let _ = ui.upgrade_in_event_loop(move |w| {
            if manual {
                w.set_disk_busy(false);
            }
            if let Ok(saved) = saved {
                w.set_disk_saved(saved);
            }
            if let Some(pending) = pending {
                if pending && !w.get_disk_pending() {
                    announce = true;
                }
                w.set_disk_pending(pending);
            }
            w.set_disk_status(message.into());
            if announce && !message.is_empty() {
                w.invoke_notice(message.into());
            }
        });
        wait.min(
            self.next_backup
                .and_then(|at| at.checked_duration_since(Instant::now()))
                .unwrap_or(DAY),
        )
        .max(Duration::from_secs(2))
    }
}
