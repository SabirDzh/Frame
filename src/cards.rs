mod palette;

use super::{AppWindow, Request, VideoData};
use local_video_library::db::VideoCard;
use slint::{
    ComponentHandle, Image, Model, ModelNotify, ModelTracker, Rgb8Pixel, SharedPixelBuffer,
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    sync::{Arc, mpsc::Sender},
    time::{SystemTime, UNIX_EPOCH},
};

pub const PAGE: usize = 100;
const CACHE_PAGES: usize = 3;
// Three metadata pages can contain 300 thumbnails. Limit decoded pixels
// separately, so a page of tall videos cannot monopolize the player heap.
const PREVIEW_BYTES: usize = 12 * 1024 * 1024;
pub type Pixels = SharedPixelBuffer<Rgb8Pixel>;

pub fn duration(ms: i64) -> String {
    let n = ms.max(0) / 1000;
    format!("{:02}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60)
}

fn following_detail(path: &str, added_at: i64, now: i64) -> String {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return String::new();
    };
    if !local_video_library::scanner::ALLOWED_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(ext))
    {
        return String::new();
    }
    let format = ext.to_ascii_uppercase();
    if added_at <= 0 || added_at > now {
        return format;
    }
    if !local_video_library::locale::russian() {
        let age = match now - added_at {
            0..60 => "just now".to_owned(),
            s @ 60..3600 => format!("{} min ago", s / 60),
            s @ 3600..86_400 => format!("{} hr ago", s / 3600),
            s @ 86_400..2_592_000 => format!("{} d ago", s / 86_400),
            s @ 2_592_000..31_536_000 => format!("{} mo ago", s / 2_592_000),
            s => format!("{} yr ago", s / 31_536_000),
        };
        return format!("{format} · {age}");
    }
    let age = match now - added_at {
        0..60 => "только что".to_owned(),
        secs @ 60..3600 => format!("{} мин. назад", secs / 60),
        secs @ 3600..86_400 => format!("{} ч. назад", secs / 3600),
        secs @ 86_400..2_592_000 => format!("{} дн. назад", secs / 86_400),
        secs @ 2_592_000..31_536_000 => format!("{} мес. назад", secs / 2_592_000),
        secs => {
            let years = secs / 31_536_000;
            let unit = match (years % 100, years % 10) {
                (11..=14, _) => "лет",
                (_, 1) => "год",
                (_, 2..=4) => "года",
                _ => "лет",
            };
            format!("{years} {unit} назад")
        }
    };
    format!("{format} · {age}")
}

struct Tile {
    id: i64,
    // Only the tile owns this name. Evicting or replacing it cancels any
    // pending decode, even when the new tile has the same id and filename.
    image_name: Option<Arc<str>>,
    requested: bool,
    last_use: u64,
    bytes: usize,
    pending: bool,
    data: VideoData,
}

pub fn progress(card: &VideoCard) -> f32 {
    card.duration_ms
        .filter(|&length| length > 0)
        .map_or(0., |length| {
            (card.position_ms.unwrap_or(0) as f32 / length as f32).clamp(0., 1.)
        })
}

impl Tile {
    fn new(card: VideoCard, root: &str, following_at: Option<i64>) -> Self {
        let fraction = progress(&card);
        let file_token = card.file_token().into();
        Self {
            id: card.id,
            image_name: card.thumb_path.map(Arc::from),
            requested: false,
            last_use: 0,
            bytes: 0,
            pending: card.status == "pending",
            data: VideoData {
                key: card.id.to_string().into(),
                file_token,
                title: card.title.into(),
                folder: if card.rel_dir.is_empty() {
                    root.into()
                } else {
                    card.rel_dir.into()
                },
                duration: card
                    .duration_ms
                    .map(if following_at.is_some() {
                        crate::timeline::clock
                    } else {
                        duration
                    })
                    .unwrap_or_default()
                    .into(),
                detail: following_at
                    .map(|now| following_detail(&card.rel_path, card.added_at, now).into())
                    .unwrap_or_default(),
                relative: card.rel_path.into(),
                failed: card.status == "failed",
                fraction,
                ..Default::default()
            },
        }
    }
}

struct Page {
    start: usize,
    // Both loading and completed pages share the same LRU. A request
    // holds only a weak token, including when a page number is reused.
    token: Arc<()>,
    requested: Option<[bool; PAGE]>,
    tiles: Vec<Tile>,
}

// The ListView indexes this model only for visible tiles. Rows and decoded
// images leave memory together. A stale query can never complete into a new one.
pub struct Cards {
    tx: Sender<Request>,
    notify: ModelNotify,
    view: Cell<u64>,
    following: bool,
    len: Cell<usize>,
    clock: Cell<u64>,
    pages: RefCell<VecDeque<Page>>,
    reorder_scheduled: Cell<bool>,
}

impl Cards {
    pub fn new(tx: Sender<Request>) -> Self {
        Self {
            tx,
            notify: ModelNotify::default(),
            view: Cell::new(0),
            following: false,
            len: Cell::new(0),
            clock: Cell::new(0),
            pages: RefCell::default(),
            reorder_scheduled: Cell::new(false),
        }
    }

    pub fn following(tx: Sender<Request>) -> Self {
        Self {
            following: true,
            ..Self::new(tx)
        }
    }

    pub fn with_following(window: &AppWindow, f: impl FnOnce(&Self)) {
        if let Some(cards) = window.get_queue().as_any().downcast_ref::<Self>() {
            f(cards);
        }
    }

    pub fn choose(&self, id: i64) {
        if self.find(id, |_| {}).is_some() {
            let _ = self.tx.send(Request::PlayFollowing(self.view.get(), id));
        }
    }

    pub fn with(window: &AppWindow, f: impl FnOnce(&Self)) {
        if let Some(cards) = window.get_cards().as_any().downcast_ref::<Self>() {
            f(cards);
        }
    }

    pub fn reset(&self, view: u64, count: u32) {
        self.view.set(view);
        self.len.set(count as usize);
        self.pages.borrow_mut().clear();
        self.reorder_scheduled.set(false);
        self.notify.reset();
    }

    // A thumbnail outside the visible rows can also change the first page.
    // Batch bursts of completions. No timer runs while the indexer is idle.
    pub fn schedule_reorder(window: &AppWindow, view: u64) {
        Self::with(window, |cards| {
            if cards.view.get() != view || cards.reorder_scheduled.replace(true) {
                return;
            }
            let weak = window.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(500), move || {
                let Some(w) = weak.upgrade() else { return };
                Self::with(&w, |cards| {
                    if cards.view.get() == view {
                        cards.reorder_scheduled.set(false);
                        let starts = cards
                            .pages
                            .borrow()
                            .iter()
                            .map(|p| (p.start, Arc::downgrade(&p.token)))
                            .collect();
                        let _ = cards.tx.send(Request::Reorder(view, starts));
                    }
                });
            });
        });
    }

    pub fn reorder(&self, view: u64, rows: Vec<(usize, Vec<VideoCard>)>, root: &str) {
        if self.view.get() != view {
            return;
        }
        let mut pages = self.pages.borrow_mut();
        let mut old = HashMap::new();
        for page in pages.iter_mut() {
            if rows.iter().any(|(start, _)| *start == page.start) {
                for (i, tile) in page.tiles.drain(..).enumerate() {
                    old.insert(tile.id, (page.start + i, tile));
                }
            }
        }
        let mut changed = Vec::new();
        for (start, records) in rows {
            let Some(page) = pages.iter_mut().find(|p| p.start == start) else {
                continue;
            };
            for (i, card) in records.into_iter().enumerate() {
                if let Some((index, tile)) = old.remove(&card.id)
                    && tile.image_name.as_deref() == card.thumb_path.as_deref()
                    && tile.data.failed == (card.status == "failed")
                {
                    if index != start + i {
                        changed.push(start + i);
                    }
                    page.tiles.push(tile);
                } else {
                    page.tiles.push(Tile::new(card, root, None));
                    changed.push(start + i);
                }
            }
        }
        drop(pages);
        for index in changed {
            self.notify.row_changed(index);
        }
    }

    // Sample the clock once per requested page, never from a playback timer.
    fn following_at(&self) -> Option<i64> {
        self.following.then(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
        })
    }

    pub fn insert(&self, view: u64, start: usize, records: Vec<VideoCard>, root: &str) {
        if view != self.view.get() {
            return;
        }
        let mut pages = self.pages.borrow_mut();
        let Some(page) = pages.iter_mut().find(|p| p.start == start) else {
            return;
        };
        let Some(requested) = page.requested.take() else {
            return;
        };
        let following_at = self.following_at();
        page.tiles = records
            .into_iter()
            .take(PAGE.min(self.len.get().saturating_sub(start)))
            .map(|c| Tile::new(c, root, following_at))
            .collect();
        let count = page.tiles.len();
        drop(pages);
        // Slint only needs to refresh rows it actually read as placeholders.
        for (i, pending) in requested.into_iter().take(count).enumerate() {
            if pending {
                self.notify.row_changed(start + i);
            }
        }
    }

    fn find(&self, id: i64, visit: impl FnOnce(&mut Tile)) -> Option<usize> {
        for page in self.pages.borrow_mut().iter_mut() {
            if let Some(index) = page.tiles.iter().position(|t| t.id == id) {
                visit(&mut page.tiles[index]);
                return Some(page.start + index);
            }
        }
        None
    }

    pub fn refresh(&self, id: i64) {
        if self.find(id, |_| {}).is_some() {
            let _ = self.tx.send(Request::Refresh(self.view.get(), id));
        }
    }

    // A changed playback position never invalidates the decoded JPEG.
    pub fn set_progress(&self, view: u64, id: i64, fraction: f32) {
        if view == self.view.get()
            && let Some(i) = self.find(id, |t| t.data.fraction = fraction)
        {
            self.notify.row_changed(i);
        }
    }

    pub fn update(&self, view: u64, card: VideoCard, root: &str) {
        if view != self.view.get() {
            return;
        }
        let id = card.id;
        let mut tile = Tile::new(card, root, self.following_at());
        if let Some(i) = self.find(id, |t| std::mem::swap(t, &mut tile)) {
            self.notify.row_changed(i);
        }
    }

    pub fn retry_preview(&self, view: u64, id: i64) {
        if view == self.view.get()
            && let Some(i) = self.find(id, |tile| tile.requested = false)
        {
            self.notify.row_changed(i);
        }
    }

    pub fn preview(&self, view: u64, id: i64, pixels: Option<Pixels>) {
        if view != self.view.get() {
            return;
        }
        let bytes = pixels.as_ref().map_or(0, |p| p.as_bytes().len());
        if let Some(i) = self.find(id, |tile| {
            if let Some(image) = &pixels {
                tile.data.palette = palette::sample(image, |p| [p.r, p.g, p.b]);
            }
            tile.bytes = bytes;
            tile.data.ready = pixels.is_some();
            tile.data.failed = pixels.is_none();
            tile.data.preview = pixels.map(Image::from_rgb8).unwrap_or_default();
        }) {
            self.trim_previews(id);
            self.notify.row_changed(i);
        }
    }

    // A card can start playing before the indexer has produced a JPEG.
    pub fn first_frame(&self, id: i64, frame: &local_video_library::player::Frame) {
        let mut changed = false;
        if let Some(i) = self.find(id, |tile| {
            if tile.data.palette.surface.alpha() == 0 {
                tile.data.palette = palette::sample(frame, |p| [p.r, p.g, p.b]);
                changed = true;
            }
        }) && changed
        {
            self.notify.row_changed(i);
        }
    }

    fn trim_previews(&self, newest: i64) {
        let mut pages = self.pages.borrow_mut();
        let mut bytes: usize = pages.iter().flat_map(|p| &p.tiles).map(|t| t.bytes).sum();
        // Only run on delivery, never during an idle period or on every
        // row lookup. Slint retains its own references to visible images.
        while bytes > PREVIEW_BYTES {
            let Some(tile) = pages
                .iter_mut()
                .flat_map(|p| &mut p.tiles)
                .filter(|t| t.bytes > 0 && t.id != newest)
                .min_by_key(|t| t.last_use)
            else {
                // A single oversize image must still be displayable.
                break;
            };
            bytes -= std::mem::take(&mut tile.bytes);
            tile.data.preview = Image::default();
            tile.data.ready = false;
            tile.requested = false;
        }
    }
}

impl Model for Cards {
    type Data = VideoData;
    fn row_count(&self) -> usize {
        self.len.get()
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn row_data(&self, index: usize) -> Option<VideoData> {
        if index >= self.len.get() {
            return None;
        }
        let start = index / PAGE * PAGE;
        let mut pages = self.pages.borrow_mut();
        if let Some(pos) = pages.iter().position(|p| p.start == start) {
            pages.make_contiguous()[..=pos].rotate_right(1);
            if let Some(requested) = &mut pages[0].requested {
                requested[index - start] = true;
                return Some(VideoData::default());
            }
            if let Some(tile) = pages[0].tiles.get_mut(index - start) {
                if !self.following && std::mem::take(&mut tile.pending) {
                    let _ = self.tx.send(Request::Prioritize(self.view.get(), tile.id));
                }
                if let Some(name) = &tile.image_name {
                    self.clock.set(self.clock.get().wrapping_add(1));
                    tile.last_use = self.clock.get();
                    if !tile.requested {
                        tile.requested = true;
                        let _ = self.tx.send(if self.following {
                            Request::FollowingPreview(
                                self.view.get(),
                                tile.id,
                                Arc::downgrade(name),
                            )
                        } else {
                            Request::Preview(self.view.get(), tile.id, Arc::downgrade(name))
                        });
                    }
                }
                return Some(tile.data.clone());
            }
        } else {
            if pages.len() == CACHE_PAGES {
                pages.pop_back();
            }
            let mut requested = [false; PAGE];
            requested[index - start] = true;
            let token = Arc::new(());
            let ticket = Arc::downgrade(&token);
            pages.push_front(Page {
                start,
                token,
                requested: Some(requested),
                tiles: Vec::new(),
            });
            let _ = self.tx.send(if self.following {
                Request::FollowingPage(self.view.get(), start, ticket)
            } else {
                Request::Page(self.view.get(), start, ticket)
            });
        }
        Some(VideoData::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn duration_sort_reorders_cached_pages_without_reloading_images() {
        use local_video_library::db::{Db, FeedQuery, Sort};
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let query = FeedQuery {
            sort: Sort::Shortest,
            ..Default::default()
        };
        for i in 0..=PAGE {
            db.upsert_scanned_file(&format!("clip{i}.mp4"), 7, 9)
                .unwrap();
            if i < PAGE {
                let job = db.next_pending_job().unwrap().unwrap();
                db.finish_job(&job, 5000, &format!("{}.jpg", job.video_id))
                    .unwrap();
            }
        }
        let (tx, rx) = channel();
        let cards = Cards::new(tx);
        cards.reset(3, PAGE as u32 + 1);
        for start in [0, PAGE] {
            cards.row_data(start);
            assert!(matches!(rx.try_recv(),Ok(Request::Page(3, n, _)) if n == start));
            let rows = db
                .query_feed(&FeedQuery {
                    offset: start as u32,
                    ..query.clone()
                })
                .unwrap();
            cards.insert(3, start, rows, "");
        }
        let end = cards.row_data(PAGE - 1).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Request::Preview(3, _, _))));
        cards.preview(3, end.key.parse().unwrap(), Some(Pixels::new(1, 1)));
        let job = db.next_pending_job().unwrap().unwrap();
        db.finish_job(&job, 1000, "101.jpg").unwrap();
        let pages = db
            .reordered_pages(&query, PAGE as u32 + 1, &[0, PAGE])
            .unwrap();
        cards.reorder(3, pages, "");
        assert_eq!(cards.row_data(0).unwrap().title, "clip100");
        assert!(matches!(rx.try_recv(), Ok(Request::Preview(3, 101, _))));
        assert_eq!(cards.row_data(PAGE).unwrap().key, end.key);
        assert!(cards.row_data(PAGE).unwrap().ready);
        assert!(rx.try_recv().is_err());
        cards.reset(4, 1);
        let stale = db.reordered_pages(&query, PAGE as u32 + 1, &[0]).unwrap();
        cards.reorder(3, stale, "");
        assert!(cards.row_data(0).unwrap().key.is_empty());
        assert!(matches!(rx.try_recv(), Ok(Request::Page(4, 0, _))));
    }

    #[test]
    fn following_cards_use_local_metadata_and_select_only_loaded_videos() {
        use local_video_library::db::Db;
        assert_eq!(following_detail("1.MkV", 1, 172801), "MKV · 2 дн. назад");
        assert_eq!(following_detail("2.mp4", 100, 99), "MP4");
        assert_eq!(
            following_detail("3.avi", 1, 31_536_001),
            "AVI · 1 год назад"
        );
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let first = db.upsert_scanned_file("1.mp4", 1, 1).unwrap();
        let next = db.upsert_scanned_file("2.MKV", 2, 1).unwrap();
        while let Some(job) = db.next_pending_job().unwrap() {
            db.finish_job(&job, 90_000, &format!("{}.jpg", job.video_id))
                .unwrap();
        }
        db.save_position(next, 45_000).unwrap();
        let (tx, rx) = channel();
        let cards = Cards::following(tx);
        cards.reset(8, 1);
        cards.choose(next);
        assert!(rx.try_recv().is_err());
        assert_eq!(cards.row_data(0).unwrap().key, "");
        assert!(matches!(rx.try_recv(), Ok(Request::FollowingPage(8, 0, _))));
        cards.insert(8, 0, db.following_page(first, 0, PAGE).unwrap(), "Кино");
        let tile = cards.row_data(0).unwrap();
        assert_eq!(tile.folder, "Кино");
        assert!(tile.detail.starts_with("MKV · "));
        assert_eq!(tile.duration, "1:30");
        assert_eq!(tile.fraction, 0.5);
        assert!(matches!(rx.try_recv(), Ok(Request::FollowingPreview(8, id, _)) if id == next));
        cards.choose(first);
        cards.choose(next);
        assert!(matches!(rx.try_recv(), Ok(Request::PlayFollowing(8, id)) if id == next));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn scrolling_releases_old_pixels_and_reloads_only_the_evicted_preview() {
        use local_video_library::db::{Db, FeedQuery};
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        for i in 0..8 {
            let id = db.upsert_scanned_file(&format!("{i}.mp4"), 1, 1).unwrap();
            let job = db.next_pending_job().unwrap().unwrap();
            db.finish_job(&job, 5000, &format!("{id}.jpg")).unwrap();
        }
        let (tx, rx) = channel();
        let cards = Cards::new(tx);
        cards.reset(1, 8);
        cards.row_data(0);
        assert!(matches!(rx.try_recv(), Ok(Request::Page(1, 0, _))));
        cards.insert(1, 0, db.query_feed(&FeedQuery::default()).unwrap(), "");
        for i in 0..8 {
            cards.row_data(i);
            let Request::Preview(1, id, _) = rx.try_recv().unwrap() else {
                panic!()
            };
            cards.preview(1, id, Some(Pixels::new(320, 2048)));
            assert!(cards.row_data(i).unwrap().ready);
        }
        assert!(
            cards.pages.borrow()[0]
                .tiles
                .iter()
                .map(|t| t.bytes)
                .sum::<usize>()
                <= PREVIEW_BYTES
        );
        assert!(rx.try_recv().is_err());
        let row = cards.row_data(0).unwrap();
        assert!(!row.ready);
        assert!(!row.title.is_empty());
        assert!(matches!(rx.try_recv(), Ok(Request::Preview(1, _, _))));
        cards.row_data(0);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn ready_preview_updates_only_its_card_without_loading_another_page() {
        use local_video_library::db::{Db, FeedQuery};
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let first = db.upsert_scanned_file("a.mp4", 1, 2).unwrap();
        db.upsert_scanned_file("sub/b.mkv", 2, 3).unwrap();
        let (tx, rx) = channel();
        let cards = Cards::new(tx);
        cards.reset(3, 2);
        cards.row_data(0);
        assert!(matches!(rx.try_recv(), Ok(Request::Page(3, 0, _))));
        cards.insert(3, 0, db.query_feed(&FeedQuery::default()).unwrap(), "disk");
        let job = db.next_pending_job().unwrap().unwrap();
        db.finish_job(&job, 90_000, "1.jpg").unwrap();
        db.save_position(first, 30_000).unwrap();
        cards.refresh(first);
        assert!(matches!(rx.try_recv(), Ok(Request::Refresh(3, 1))));
        cards.update(3, db.video_card(first).unwrap().unwrap(), "disk");
        assert_eq!(cards.row_data(0).unwrap().title, "b");
        assert!(matches!(rx.try_recv(), Ok(Request::Prioritize(3, 2))));
        cards.row_data(0);
        assert!(rx.try_recv().is_err());
        let row = cards.row_data(1).unwrap();
        assert_eq!(row.folder, "disk");
        assert_eq!(row.duration, "00:01:30");
        assert!((row.fraction - 1. / 3.).abs() < 1e-5);
        let Ok(Request::Preview(3, 1, old)) = rx.try_recv() else {
            panic!()
        };
        assert_eq!(old.upgrade().as_deref(), Some("1.jpg"));
        cards.update(3, db.video_card(first).unwrap().unwrap(), "disk");
        assert!(old.upgrade().is_none());
        cards.row_data(1);
        assert!(matches!(rx.try_recv(), Ok(Request::Preview(3, 1, _))));
        cards.retry_preview(3, first);
        cards.row_data(1);
        assert!(matches!(rx.try_recv(), Ok(Request::Preview(3, 1, _))));
        cards.preview(2, first, Some(Pixels::new(1, 1)));
        assert!(!cards.row_data(1).unwrap().ready);
        assert_eq!(cards.row_data(1).unwrap().palette.surface.alpha(), 0);
        let mut frame = local_video_library::player::Frame::new(1, 1);
        frame.make_mut_slice()[0] = slint::Rgba8Pixel::new(255, 0, 0, 255);
        cards.first_frame(first, &frame);
        let live = cards.row_data(1).unwrap().palette;
        assert!(live.surface.red() > live.surface.blue());
        frame.make_mut_slice()[0] = slint::Rgba8Pixel::new(0, 255, 0, 255);
        cards.first_frame(first, &frame);
        assert_eq!(cards.row_data(1).unwrap().palette, live);
        let mut cover = Pixels::new(1, 1);
        cover.make_mut_slice()[0] = Rgb8Pixel::new(0, 0, 255);
        cards.preview(3, first, Some(cover));
        cards.first_frame(first, &frame);
        cards.set_progress(3, first, 0.75);
        cards.set_progress(2, first, 0.25);
        let color = cards.row_data(1).unwrap().palette.surface;
        assert!(color.blue() > color.green() && color.blue() > color.red());
        assert_eq!(cards.row_data(0).unwrap().palette.surface.alpha(), 0);
        assert_eq!(cards.row_data(1).unwrap().fraction, 0.75);
        assert_eq!(cards.row_data(0).unwrap().fraction, 0.);
        assert!(cards.row_data(1).unwrap().ready);
        assert!(!cards.row_data(0).unwrap().ready);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn model_is_lazy_cancels_pending_pages_and_reissues_evicted_offsets() {
        use local_video_library::db::{Db, FeedQuery};
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_scanned_file("clip.mp4", 1, 1).unwrap();
        for following in [false, true] {
            let (tx, rx) = channel();
            let cards = if following {
                Cards::following(tx)
            } else {
                Cards::new(tx)
            };
            cards.reset(5, 5000);
            let request = |index: usize| {
                assert!(cards.row_data(index).unwrap().key.is_empty());
                match rx.try_recv().unwrap() {
                    Request::Page(5, start, token) if !following && start == index => token,
                    Request::FollowingPage(5, start, token) if following && start == index => token,
                    _ => panic!("missing catalog page"),
                }
            };
            let tickets: Vec<_> = (0..5000).step_by(PAGE).map(request).collect();
            assert_eq!(cards.pages.borrow().len(), CACHE_PAGES);
            assert_eq!(
                tickets.iter().filter(|t| t.strong_count() != 0).count(),
                CACHE_PAGES
            );
            assert_eq!(tickets[0].strong_count(), 0);
            // Going back to offset 0 must not bring its old request back to life.
            let retry = request(0);
            assert!(!retry.ptr_eq(&tickets[0]));
            assert_eq!(tickets[0].strong_count(), 0);
            cards.row_data(0);
            assert!(rx.try_recv().is_err());
            cards.insert(5, 0, db.query_feed(&FeedQuery::default()).unwrap(), "");
            assert_eq!(cards.row_data(0).unwrap().title, "clip");
            cards.reset(6, 0);
            assert_eq!(retry.strong_count(), 0);
        }
    }

    #[test]
    fn model_is_lazy_bounded_and_ignores_stale_pages() {
        let (tx, rx) = channel();
        let cards = Cards::new(tx);
        cards.reset(5, 2500);
        assert!(rx.try_recv().is_err());
        for start in [0, 100, 200, 300] {
            cards.row_data(start + 5);
            cards.row_data(start + 90);
            assert!(matches!(rx.try_recv(),Ok(Request::Page(5, s, _)) if s==start));
            assert!(rx.try_recv().is_err());
            cards.insert(5, start, vec![], "root");
        }
        assert_eq!(cards.pages.borrow().len(), 3);
        cards.row_data(0);
        assert!(matches!(rx.try_recv(), Ok(Request::Page(5, 0, _))));
        cards.reset(6, 1);
        cards.insert(5, 0, vec![], "root");
        assert!(cards.pages.borrow().is_empty());
        assert!(cards.row_data(1).is_none());
        assert_eq!(duration(3_661_999), "01:01:01");
    }
}
