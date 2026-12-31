//! The library thread owns the writer and VLC. This thread only reads the
//! active WAL database. Catalog searches and the player's queue have distinct
//! generations: changing the filter must not strand a pending queue page.
use local_video_library::db::{Db, DbError, FeedQuery, Folder, QueuePage, VideoCard};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Feed(u64),
    Queue(u64),
}

type ReorderedPage = (usize, Vec<VideoCard>, Weak<()>);

pub enum Data {
    View {
        count: u32,
        folders: Vec<Folder>,
        rewind: bool,
    },
    Page(usize, Vec<VideoCard>, Weak<()>),
    Reordered(Vec<ReorderedPage>),
    Reload,
    Changed(i64),
    Progress(Option<VideoCard>),
    Refresh(Option<VideoCard>),
}

pub type Response = Result<Data, DbError>;

enum Job {
    Reset(PathBuf),
    Load(FeedQuery, bool),
    Page(usize, u32, Weak<()>),
    Queue(QueuePage, Weak<()>),
    Reorder(Vec<(usize, Weak<()>)>),
    Changed(i64),
    Progress(i64),
    Refresh(i64),
}

#[derive(Default)]
struct Source {
    path: PathBuf,
    db: Option<Db>,
    filter: FeedQuery,
    count: u32,
}

impl Source {
    fn read(&mut self, job: Job) -> Response {
        if self.db.is_none() {
            self.db = Some(Db::open_catalog(&self.path)?);
        }
        let db = self.db.as_ref().unwrap();
        Ok(match job {
            Job::Load(filter, rewind) => {
                let (count, folders) = db.catalog_summary(&filter)?;
                self.filter = filter;
                self.count = count;
                Data::View {
                    count,
                    folders,
                    rewind,
                }
            }
            Job::Page(start, limit, token) => {
                let offset =
                    u32::try_from(start).map_err(|_| DbError::Invalid("Invalid page offset"))?;
                let query = FeedQuery {
                    limit,
                    offset,
                    ..self.filter.clone()
                };
                Data::Page(start, db.query_feed_page(&query, self.count)?, token)
            }
            Job::Queue(page, token) => Data::Page(page.start, page.read(db)?, token),
            Job::Reorder(mut pending) => {
                // A duration update can remove a completed item from history.
                if self.filter.continuing && db.count_feed(&self.filter)? != self.count {
                    Data::Reload
                } else {
                    pending.retain(|(_, token)| token.strong_count() > 0);
                    let starts: Vec<_> = pending.iter().map(|(start, _)| *start).collect();
                    let pages = db.reordered_pages(&self.filter, self.count, &starts)?;
                    Data::Reordered(
                        pages
                            .into_iter()
                            .zip(pending)
                            .map(|((start, rows), (_, token))| (start, rows, token))
                            .collect(),
                    )
                }
            }
            // Keep an index notification behind any page that was already
            // being read. Otherwise the UI might refresh a not-yet-loaded row.
            Job::Changed(id) => Data::Changed(id),
            Job::Refresh(id) => Data::Refresh(db.video_card(id)?),
            Job::Progress(id) => Data::Progress(db.video_card(id)?),
            Job::Reset(_) => unreachable!(),
        })
    }
}

#[derive(Clone, Default)]
pub struct Generation {
    feed: Arc<AtomicU64>,
    queue: Arc<AtomicU64>,
}

impl Generation {
    pub fn accepts(&self, scope: Scope) -> bool {
        match scope {
            Scope::Feed(view) => self.feed.load(Ordering::Acquire) == view,
            Scope::Queue(serial) => self.queue.load(Ordering::Acquire) == serial,
        }
    }

    fn invalidate(&self) {
        self.feed.store(0, Ordering::Release);
        self.queue.store(0, Ordering::Release);
    }
}

pub struct Reader {
    tx: Option<Sender<(Scope, Job)>>,
    thread: Option<JoinHandle<()>>,
    pub generation: Generation,
}

impl Reader {
    pub fn start(deliver: impl Fn(Scope, Response) + Send + 'static) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let generation = Generation::default();
        let active = generation.clone();
        let thread = thread::Builder::new()
            .name("catalog-reader".into())
            .spawn(move || {
                let mut source = Source::default();
                for (scope, job) in rx {
                    if let Job::Reset(path) = job {
                        source = Source {
                            path,
                            ..Source::default()
                        };
                        continue;
                    }
                    // Dropping a placeholder invalidates both the queued read
                    // and a response racing a scroll within this same filter.
                    let ticket = match &job {
                        Job::Page(_, _, token) | Job::Queue(_, token) => Some(token.clone()),
                        _ => None,
                    };
                    let wanted = || {
                        active.accepts(scope)
                            && ticket.as_ref().is_none_or(|t| t.strong_count() != 0)
                    };
                    if wanted() {
                        let result = source.read(job);
                        if wanted() {
                            deliver(scope, result);
                        }
                    }
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            generation,
        })
    }

    fn send(&self, scope: Scope, job: Job) -> io::Result<()> {
        self.tx
            .as_ref()
            .unwrap()
            .send((scope, job))
            .map_err(|_| io::Error::other("Catalog reader stopped"))
    }

    pub fn reset(&self, path: &Path) -> io::Result<()> {
        self.generation.invalidate();
        self.send(Scope::Feed(0), Job::Reset(path.into()))
    }

    pub fn load(&self, view: u64, query: FeedQuery, rewind: bool) -> io::Result<()> {
        self.generation.feed.store(view, Ordering::Release);
        self.send(Scope::Feed(view), Job::Load(query, rewind))
    }

    pub fn page(&self, view: u64, start: usize, limit: u32, token: Weak<()>) -> io::Result<()> {
        self.send(Scope::Feed(view), Job::Page(start, limit, token))
    }

    pub fn queue(&self, serial: u64, page: QueuePage, token: Weak<()>) -> io::Result<()> {
        self.generation.queue.store(serial, Ordering::Release);
        self.send(Scope::Queue(serial), Job::Queue(page, token))
    }

    pub fn reorder(&self, view: u64, starts: Vec<(usize, Weak<()>)>) -> io::Result<()> {
        self.send(Scope::Feed(view), Job::Reorder(starts))
    }

    pub fn changed(&self, view: u64, id: i64) -> io::Result<()> {
        self.send(Scope::Feed(view), Job::Changed(id))
    }

    pub fn refresh(&self, view: u64, id: i64) -> io::Result<()> {
        self.send(Scope::Feed(view), Job::Refresh(id))
    }

    pub fn progress(&self, view: u64, id: i64) -> io::Result<()> {
        self.send(Scope::Feed(view), Job::Progress(id))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.generation.invalidate();
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn catalog_reader_skips_superseded_pages_in_same_view_and_queue() {
        let tmp = crate::common::Temp::new();
        let path = tmp.path().join("catalog.sqlite");
        let db = Db::open(&path).unwrap();
        let id = db.upsert_scanned_file("first.mp4", 1, 1).unwrap();
        let (ready, results) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let reader = Reader::start(move |scope, result| {
            let data = result.unwrap();
            let loading = matches!(data, Data::View { .. });
            ready.send((scope, data)).unwrap();
            if loading {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
            }
        })
        .unwrap();
        let receive = || results.recv_timeout(Duration::from_secs(3)).unwrap();
        reader.reset(&path).unwrap();
        reader.load(1, FeedQuery::default(), true).unwrap();
        assert!(matches!(receive(), (Scope::Feed(1), Data::View { .. })));
        let queue_page = || QueuePage {
            id,
            index: 0,
            has_next: false,
            dir: String::new(),
            start: 0,
            limit: 100,
        };
        let old = Arc::new(());
        reader.page(1, 0, 100, Arc::downgrade(&old)).unwrap();
        reader.queue(4, queue_page(), Arc::downgrade(&old)).unwrap();
        let live = Arc::new(());
        reader.page(1, 0, 100, Arc::downgrade(&live)).unwrap();
        reader
            .queue(4, queue_page(), Arc::downgrade(&live))
            .unwrap();
        reader
            .reorder(
                1,
                vec![(100, Arc::downgrade(&old)), (0, Arc::downgrade(&live))],
            )
            .unwrap();
        drop(old);
        resume.send(()).unwrap();
        for scope in [Scope::Feed(1), Scope::Queue(4)] {
            assert!(matches!(receive(), (actual, Data::Page(0,rows,ticket))
                if scope == actual && rows[0].id == id && ticket.ptr_eq(&Arc::downgrade(&live))));
        }
        assert!(matches!(receive(), (Scope::Feed(1), Data::Reordered(rows))
            if rows.len() == 1 && rows[0].0 == 0));
    }

    #[test]
    fn catalog_reader_invalidates_stale_filters_and_libraries_without_losing_queue() {
        let tmp = crate::common::Temp::new();
        let a = tmp.path().join("first.sqlite");
        let b = tmp.path().join("second.sqlite");
        let first = Db::open(&a).unwrap();
        let first_id = first.upsert_scanned_file("one.mp4", 1, 0).unwrap();
        let second = Db::open(&b).unwrap();
        second.upsert_scanned_file("two.mp4", 1, 0).unwrap();
        let (tx, rx) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        // Hold the worker between its first and second request so the
        // invalidation does not depend on scheduler timing.
        let reader = Reader::start(move |scope, result| {
            tx.send((scope, result.unwrap())).unwrap();
            if scope == Scope::Feed(1) {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
            }
        })
        .unwrap();
        let receive = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
        reader.reset(&a).unwrap();
        reader.load(1, FeedQuery::default(), true).unwrap();
        assert!(matches!(
            receive(),
            (Scope::Feed(1), Data::View { count: 1, .. })
        ));
        let owner = Arc::new(());
        reader.page(1, 0, 100, Arc::downgrade(&owner)).unwrap();
        reader
            .queue(
                4,
                QueuePage {
                    id: first_id,
                    index: 0,
                    has_next: false,
                    dir: String::new(),
                    start: 0,
                    limit: 100,
                },
                Arc::downgrade(&owner),
            )
            .unwrap();
        reader
            .load(
                2,
                FeedQuery {
                    search: "missing".into(),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        go.send(()).unwrap();
        assert!(!reader.generation.accepts(Scope::Feed(1)));
        assert!(
            matches!(receive(), (Scope::Queue(4),Data::Page(0,rows,_)) if rows[0].id==first_id)
        );
        assert!(matches!(
            receive(),
            (Scope::Feed(2), Data::View { count: 0, .. })
        ));
        reader.reset(&b).unwrap();
        assert!(!reader.generation.accepts(Scope::Queue(4)));
        reader.load(3, FeedQuery::default(), true).unwrap();
        reader.page(3, 0, 100, Arc::downgrade(&owner)).unwrap();
        assert!(matches!(
            receive(),
            (Scope::Feed(3), Data::View { count: 1, .. })
        ));
        assert!(
            matches!(receive(), (Scope::Feed(3), Data::Page(0,rows,_)) if rows[0].rel_path=="two.mp4")
        );
    }
}
