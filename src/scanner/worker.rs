use super::{
    db_error,
    files::import::PreparedDownload,
    media_tools::{self, MediaTools},
    scan, source_file,
};
use crate::{
    config::AppPaths,
    db::{Db, IndexJob},
    volume::{self, SavedLibraryRoot, VolumeStatus},
};
use std::{
    collections::VecDeque,
    fs,
    io::{self, Write},
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Scanning,
    Indexing,
    Paused,
    Idle,
    Disconnected,
    Faulted,
    Stopped,
}

#[derive(Clone, Copy, Debug)]
pub enum IndexEvent {
    State,
    /// Discovered matches in the current walk. The total is still unknown.
    Progress(u64),
    Scanned(crate::db::QueueCounts, bool),
    Card(i64),
}

#[derive(Clone, Debug)]
pub struct IndexerState {
    pub phase: Phase,
    pub user_paused: bool,
    pub player_active: bool,
    pub scanned: u64,
    pub generated: u64,
    pub failed: u64,
    pub tools_unavailable: bool,
    pub last_error: Option<String>,
}
struct Control {
    state: IndexerState,
    stop: bool,
    scan_requested: bool,
    index_requested: bool,
    importing: bool,
    walking: bool,
    persist_pause: bool,
    preferred: VecDeque<i64>,
}
struct Shared {
    control: Mutex<Control>,
    changed: Condvar,
    notify: Box<dyn Fn(IndexEvent) + Send + Sync>,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn next_job(&self, db: &Db) -> io::Result<Option<IndexJob>> {
        // Release the control lock before any SQLite access.
        loop {
            let Some(id) = self.lock().preferred.pop_front() else {
                return db.next_pending_job().map_err(db_error);
            };
            if let Some(job) = db.pending_job(id).map_err(db_error)? {
                return Ok(Some(job));
            }
        }
    }

    fn interrupt(&self) -> bool {
        let c = self.lock();
        c.stop || c.importing || c.state.user_paused || c.state.player_active
    }
    // Never hold the controller lock while talking to SQLite or waiting on a process.
    // None means no work is in flight: only an explicit notification can wake the thread.
    fn ready(&self, db: &Db, phase: Option<Phase>) -> io::Result<()> {
        let mut c = self.lock();
        let previous = c.state.phase;
        loop {
            if c.persist_pause {
                let value = c.state.user_paused;
                c.persist_pause = false;
                drop(c);
                db.set_user_paused(value).map_err(db_error)?;
                c = self.lock();
                continue;
            }
            if c.stop {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "shutdown"));
            }
            if c.importing || c.state.user_paused || c.state.player_active {
                c.state.phase = Phase::Paused;
                self.changed.notify_all();
            } else if let Some(active) = phase {
                let changed = c.state.phase != active;
                c.state.phase = active;
                if changed {
                    (self.notify)(IndexEvent::State);
                }
                return Ok(());
            } else if c.scan_requested {
                c.scan_requested = false;
                c.index_requested = false;
                c.state.phase = Phase::Scanning;
                c.state.scanned = 0;
                c.state.generated = 0;
                c.state.failed = 0;
                c.state.last_error = None;
                (self.notify)(IndexEvent::State);
                return Ok(());
            } else if c.index_requested {
                c.index_requested = false;
                c.state.phase = Phase::Indexing;
                (self.notify)(IndexEvent::State);
                return Ok(());
            } else if c.state.phase == Phase::Paused {
                c.state.phase = previous;
            }
            (self.notify)(IndexEvent::State);
            c = self.changed.wait(c).unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub struct IndexerController {
    shared: Arc<Shared>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

/// Only the local assembly step shares the indexer's single FFmpeg slot.
/// The network transfer never holds it. Playback has priority over both.
pub struct ImportSlot(Arc<Shared>);

struct Reservation<'a>(&'a Shared);
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.lock().importing = false;
        self.0.changed.notify_all();
    }
}

impl ImportSlot {
    pub fn assemble(
        &self,
        tools: &MediaTools,
        dir: &Path,
        cancel: &dyn Fn() -> bool,
        waiting: &dyn Fn(bool),
    ) -> io::Result<PreparedDownload> {
        let shared = &self.0;
        loop {
            let mut c = shared.lock();
            let mut reservation = None;
            let mut told = false;
            loop {
                if c.stop || cancel() {
                    drop(c);
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if !c.state.player_active && !c.importing {
                    c.importing = true;
                    reservation = Some(Reservation(shared));
                    shared.changed.notify_all();
                }
                if reservation.is_some()
                    && !c.state.player_active
                    && matches!(c.state.phase, Phase::Paused | Phase::Faulted)
                {
                    break;
                }
                if c.state.player_active && reservation.is_some() {
                    drop(c);
                    drop(reservation.take());
                    c = shared.lock();
                    continue;
                }
                if !told {
                    waiting(true);
                    told = true;
                }
                c = shared
                    .changed
                    .wait_timeout(c, Duration::from_millis(150))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            drop(c);
            waiting(false);
            let result = media_tools::prepare_download(tools, dir, &|| {
                let c = shared.lock();
                c.stop || c.state.player_active || cancel()
            });
            drop(reservation);
            if !matches!(&result,Err(e) if e.kind()==io::ErrorKind::Interrupted) || cancel() {
                return result.and_then(PreparedDownload::new);
            }
            // Retry in a fresh staging directory when playback stops.
        }
    }
}

impl IndexerController {
    pub fn import_slot(&self) -> ImportSlot {
        ImportSlot(self.shared.clone())
    }

    pub fn start(paths: AppPaths, tools: MediaTools) -> io::Result<Self> {
        Self::start_notifying(paths, tools, |_| {})
    }

    /// The callback only queues events. It must not call back into the controller.
    pub fn start_notifying(
        paths: AppPaths,
        tools: MediaTools,
        notify: impl Fn(IndexEvent) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        paths.validate()?;
        tools.validate()?;
        // A second process must not pick up the same pending row. The OS releases
        // this advisory lock automatically even if the worker crashes.
        let lock_path = paths.data.join("indexer.lock");
        crate::config::check_output(&lock_path)?;
        let queue_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        crate::config::single_link(&queue_lock)?;
        queue_lock.try_lock().map_err(io::Error::from)?;
        let db = Db::open(&paths.db).map_err(db_error)?;
        let paused = db.user_paused().map_err(db_error)?;
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                state: IndexerState {
                    phase: Phase::Scanning,
                    user_paused: paused,
                    player_active: false,
                    scanned: 0,
                    generated: 0,
                    failed: 0,
                    tools_unavailable: false,
                    last_error: None,
                },
                stop: false,
                scan_requested: true,
                index_requested: false,
                importing: false,
                walking: false,
                persist_pause: false,
                preferred: VecDeque::new(),
            }),
            changed: Condvar::new(),
            notify: Box::new(notify),
        });
        let worker = shared.clone();
        let handle = thread::Builder::new()
            .name("library-indexer".into())
            .spawn(move || {
                let result = run(&worker, &db, &paths, &tools);
                // Release explicitly before join returns: a concurrent fork can still hold
                // a duplicate descriptor until the other thread's exec completes.
                let unlocked = queue_lock.unlock();
                let mut c = worker.lock();
                match result.and(unlocked) {
                    Err(e) if e.kind() != io::ErrorKind::Interrupted => {
                        c.state.tools_unavailable = media_tools::launch_failed(&e);
                        c.state.last_error = Some(e.to_string());
                        c.state.phase = Phase::Faulted;
                    }
                    _ => c.state.phase = Phase::Stopped,
                }
                (worker.notify)(IndexEvent::State);
                worker.changed.notify_all();
            })?;
        Ok(Self {
            shared,
            handle: Mutex::new(Some(handle)),
        })
    }
    fn update(&self, f: impl FnOnce(&mut Control)) {
        let mut c = self.shared.lock();
        if !c.stop {
            f(&mut c);
        }
        self.shared.changed.notify_all();
    }
    pub fn state(&self) -> IndexerState {
        self.shared.lock().state.clone()
    }
    /// Keep visible cards in display order, dropping old hints on fast scroll. The database is
    /// authoritative, so hints cannot revive failed jobs or wake an idle scan.
    pub fn prioritize(&self, id: i64) {
        let mut c = self.shared.lock();
        if !c.stop
            && matches!(
                c.state.phase,
                Phase::Indexing | Phase::Scanning | Phase::Paused
            )
        {
            if c.preferred.contains(&id) {
                return;
            }
            if c.preferred.len() >= 32 {
                c.preferred.pop_front();
            }
            c.preferred.push_back(id);
        }
    }

    pub fn pause_user(&self) {
        self.set_pause(true);
    }
    pub fn resume_user(&self) {
        self.set_pause(false);
    }
    fn set_pause(&self, paused: bool) {
        self.update(|c| {
            c.state.user_paused = paused;
            c.persist_pause = true;
        });
    }
    pub fn set_player_active(&self, active: bool) {
        self.update(|c| c.state.player_active = active);
    }

    /// Called off the GUI thread. A pause is acknowledged only after the
    /// active FFmpeg process has exited and any SQLite write has finished.
    pub fn pause_for_playback(&self, timeout: std::time::Duration) -> bool {
        self.set_player_active(true);
        let (control, _) = self
            .shared
            .changed
            .wait_timeout_while(self.shared.lock(), timeout, |c| {
                !c.stop
                    && c.state.player_active
                    && (c.importing
                        || !matches!(
                            c.state.phase,
                            Phase::Paused | Phase::Stopped | Phase::Faulted
                        ))
            })
            .unwrap_or_else(|e| e.into_inner());
        let paused = control.state.player_active
            && !control.stop
            && !control.importing
            && matches!(control.state.phase, Phase::Paused | Phase::Faulted);
        drop(control);
        if !paused {
            self.set_player_active(false);
        }
        paused
    }
    /// Called only after the worker acknowledged its pause. Discard a
    /// partial walk that may contain old paths. An idle catalog needs no walk.
    pub fn files_changed(&self) {
        self.update(|c| {
            c.scan_requested |= c.walking;
            c.state.generated = 0;
            c.state.failed = 0;
        });
    }
    /// A single new row wakes the JPEG queue without walking the disk.
    /// Discard an in-flight snapshot that could hide the newly added file.
    pub fn imported(&self, id: i64) {
        self.update(|c| {
            c.scan_requested |= c.walking;
            c.index_requested = true;
            c.state.generated = 0;
            c.state.failed = 0;
            c.preferred.truncate(31);
            c.preferred.push_front(id);
        });
    }
    pub fn request_scan(&self) {
        self.update(|c| {
            c.scan_requested = true;
            if !c.state.user_paused && !c.state.player_active {
                c.state.phase = Phase::Scanning;
            }
        });
    }
    pub fn shutdown(&self) {
        self.update(|c| c.stop = true);
        let mut handle = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(thread) = handle.take()
            && thread.join().is_err()
        {
            let mut c = self.shared.lock();
            c.state.phase = Phase::Faulted;
            c.state.last_error = Some("Indexer panicked".into());
        }
    }
}
impl Drop for IndexerController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
fn background_priority() -> io::Result<()> {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(target_os = "macos")]
fn background_priority() -> io::Result<()> {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }
    // sys/qos.h: user-visible work below default priority. Avoid the severe
    // disk throttling of maintenance tasks. Children still run at nice +10.
    const QOS_CLASS_UTILITY: u32 = 0x11;
    let err = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err));
    }
    Ok(())
}

fn connected(root: &Path, saved: &SavedLibraryRoot) -> bool {
    volume::inspect_volume(root).is_ok_and(|v| {
        v.volume_guid.eq_ignore_ascii_case(&saved.volume_guid)
            && v.serial_number == saved.volume_serial
    })
}
fn run(shared: &Shared, db: &Db, paths: &AppPaths, tools: &MediaTools) -> io::Result<()> {
    background_priority()?;
    loop {
        shared.ready(db, None)?;
        let Some(saved) = db.library_root().map_err(db_error)? else {
            shared.lock().state.phase = Phase::Idle;
            continue;
        };
        let VolumeStatus::Available(root) = volume::resolve_root_path(&saved) else {
            shared.lock().state.phase = Phase::Disconnected;
            continue;
        };
        if shared.lock().state.phase == Phase::Scanning {
            let mut reported = 0;
            let mut last_update = Instant::now();
            shared.lock().walking = true;
            let scan_result = scan(&root, db, Some(paths.storage_root()), |matched| {
                // Reuse the walk's checkpoints. Don't query SQLite per frame or
                // flood Slint with events on a fast cached volume.
                if matched > reported
                    && (reported == 0
                        || last_update.elapsed() >= Duration::from_millis(150)
                        || shared.interrupt())
                {
                    shared.lock().state.scanned = matched;
                    (shared.notify)(IndexEvent::Progress(matched));
                    reported = matched;
                    last_update = Instant::now();
                }
                shared.ready(db, Some(Phase::Scanning))?;
                if shared.lock().scan_requested {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            });
            shared.lock().walking = false;
            if shared.lock().scan_requested {
                continue;
            }
            if !connected(&root, &saved) {
                shared.lock().state.phase = Phase::Disconnected;
                continue;
            }
            let stats = scan_result?;
            shared.lock().state.scanned = stats.matched;
            (shared.notify)(IndexEvent::Scanned(
                db.queue_counts().map_err(db_error)?,
                stats.changed,
            ));
        }
        loop {
            shared.ready(db, Some(Phase::Indexing))?;
            // A requested refresh takes priority over the remaining JPEG queue.
            if shared.lock().scan_requested {
                break;
            }
            let Some(job) = shared.next_job(db)? else {
                shared.lock().state.phase = Phase::Idle;
                break;
            };
            if !connected(&root, &saved) {
                shared.lock().state.phase = Phase::Disconnected;
                break;
            }
            paths.validate()?;
            let name = format!("{}.jpg", job.video_id);
            let outcome = process(&root, &job, tools, &paths.thumbs.join(&name), shared);
            if outcome
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::Interrupted)
            {
                continue;
            }
            if !connected(&root, &saved) {
                shared.lock().state.phase = Phase::Disconnected;
                break;
            }
            // A replacement while decoding must not inherit the previous result, even a failure.
            if let Ok((_, (size, mtime))) = source_file(&root, &job.rel_path)
                && (size, mtime) != (job.size_bytes, job.mtime_unix)
            {
                db.upsert_scanned_file(&job.rel_path, size, mtime)
                    .map_err(db_error)?;
                continue;
            }
            match outcome {
                Ok(info) => {
                    if db
                        .finish_job(&job, info.duration_ms, &name)
                        .map_err(db_error)?
                    {
                        shared.lock().state.generated += 1;
                        (shared.notify)(IndexEvent::Card(job.video_id));
                    }
                }
                // Leave this and all subsequent jobs pending until the bundle is repaired.
                Err(e) if media_tools::launch_failed(&e) => return Err(e),
                Err(e) => {
                    let msg = e.to_string();
                    if db.fail_job(&job, &msg).map_err(db_error)? {
                        let log_error = log_failure(&paths.logs, job.video_id, &msg).err();
                        let mut state = shared.lock();
                        state.state.failed += 1;
                        if let Some(err) = log_error {
                            state.state.last_error = Some(err.to_string());
                        }
                        (shared.notify)(IndexEvent::Card(job.video_id));
                    }
                }
            }
        }
    }
}

fn process(
    root: &Path,
    job: &IndexJob,
    tools: &MediaTools,
    output: &Path,
    shared: &Shared,
) -> io::Result<media_tools::MediaInfo> {
    let (source, fingerprint) = source_file(root, &job.rel_path)?;
    if fingerprint != (job.size_bytes, job.mtime_unix) {
        return Err(io::Error::other("File changed before extraction"));
    }
    media_tools::extract(tools, &source, output, &|| {
        shared.interrupt() || shared.lock().scan_requested
    })
}

fn log_failure(dir: &Path, id: i64, msg: &str) -> io::Result<()> {
    let path = dir.join("indexer.log");
    crate::config::check_output(&path)?;
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    crate::config::single_link(&log)?;
    writeln!(
        log,
        "video_id={id} error={}",
        msg.replace(['\r', '\n'], " ")
    )
}
