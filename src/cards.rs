use super::{AppWindow, Request, VideoData};
use local_video_library::db::VideoCard;
use slint::{Image, Model, ModelNotify, ModelTracker, Rgb8Pixel, SharedPixelBuffer};
use std::{
    cell::{Cell, RefCell},
    collections::{HashSet, VecDeque},
    sync::mpsc::Sender,
};

pub const PAGE: usize = 100;
const CACHE_PAGES: usize = 3;
pub type Pixels = SharedPixelBuffer<Rgb8Pixel>;

pub fn duration(ms: i64) -> String {
    let n = ms.max(0) / 1000;
    format!("{:02}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60)
}

struct Tile {
    id: i64,
    image_name: Option<String>,
    pending: bool,
    data: VideoData,
}

impl Tile {
    fn new(card: VideoCard, root: &str) -> Self {
        let duration_ms = card.duration_ms.unwrap_or_default();
        let fraction = if duration_ms > 0 {
            (card.position_ms.unwrap_or(0) as f32 / duration_ms as f32).clamp(0., 1.)
        } else {
            0.
        };
        Self {
            id: card.id,
            image_name: card.thumb_path,
            pending: card.status == "pending",
            data: VideoData {
                key: card.id.to_string().into(),
                title: card.title.into(),
                folder: if card.rel_dir.is_empty() {
                    root.into()
                } else {
                    card.rel_dir.into()
                },
                duration: card.duration_ms.map(duration).unwrap_or_default().into(),
                failed: card.status == "failed",
                fraction,
                ..Default::default()
            },
        }
    }
}

struct Page {
    start: usize,
    tiles: Vec<Tile>,
}

// The ListView indexes this model only for visible tiles. Rows and decoded
// images leave memory together. A stale query can never complete into a new one.
pub struct Cards {
    tx: Sender<Request>,
    notify: ModelNotify,
    view: Cell<u64>,
    len: Cell<usize>,
    pages: RefCell<VecDeque<Page>>,
    pending: RefCell<HashSet<usize>>,
}

impl Cards {
    pub fn new(tx: Sender<Request>) -> Self {
        Self {
            tx,
            notify: ModelNotify::default(),
            view: Cell::new(0),
            len: Cell::new(0),
            pages: RefCell::default(),
            pending: RefCell::default(),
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
        self.pending.borrow_mut().clear();
        self.notify.reset();
    }

    pub fn insert(&self, view: u64, start: usize, records: Vec<VideoCard>, root: &str) {
        if view != self.view.get() || !self.pending.borrow_mut().remove(&start) {
            return;
        }
        let tiles: Vec<_> = records.into_iter().map(|c| Tile::new(c, root)).collect();
        let end = (start + tiles.len()).min(self.len.get());
        {
            let mut pages = self.pages.borrow_mut();
            if pages.len() == CACHE_PAGES {
                pages.pop_back();
            }
            pages.push_front(Page { start, tiles });
        }
        for i in start..end {
            self.notify.row_changed(i);
        }
    }

    fn find(&self, id: i64, mut visit: impl FnMut(&mut Tile)) -> Option<usize> {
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

    pub fn update(&self, view: u64, card: VideoCard, root: &str) {
        if view != self.view.get() {
            return;
        }
        let id = card.id;
        let mut tile = Tile::new(card, root);
        if let Some(i) = self.find(id, |t| std::mem::swap(t, &mut tile)) {
            self.notify.row_changed(i);
        }
    }

    pub fn preview(&self, view: u64, id: i64, pixels: Option<Pixels>) {
        if view != self.view.get() {
            return;
        }
        let image = pixels.map(Image::from_rgb8);
        if let Some(i) = self.find(id, |tile| {
            tile.data.ready = image.is_some();
            tile.data.failed = image.is_none();
            tile.data.preview = image.clone().unwrap_or_default();
        }) {
            self.notify.row_changed(i);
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
            if let Some(tile) = pages[0].tiles.get_mut(index - start) {
                if std::mem::take(&mut tile.pending) {
                    let _ = self.tx.send(Request::Prioritize(self.view.get(), tile.id));
                }
                if let Some(name) = tile.image_name.take() {
                    let _ = self
                        .tx
                        .send(Request::Preview(self.view.get(), tile.id, name));
                }
                return Some(tile.data.clone());
            }
        } else if self.pending.borrow_mut().insert(start) {
            let _ = self.tx.send(Request::Page(self.view.get(), start));
        }
        Some(VideoData::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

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
        assert!(matches!(rx.try_recv(), Ok(Request::Page(3, 0))));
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
        assert!(matches!(rx.try_recv(),Ok(Request::Preview(3,1,name)) if name=="1.jpg"));
        cards.preview(2, first, Some(Pixels::new(1, 1)));
        assert!(!cards.row_data(1).unwrap().ready);
        cards.preview(3, first, Some(Pixels::new(1, 1)));
        assert!(cards.row_data(1).unwrap().ready);
        assert!(!cards.row_data(0).unwrap().ready);
        assert!(rx.try_recv().is_err());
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
            assert!(matches!(rx.try_recv(),Ok(Request::Page(5,s)) if s==start));
            assert!(rx.try_recv().is_err());
            cards.insert(5, start, vec![], "root");
        }
        assert_eq!(cards.pages.borrow().len(), 3);
        cards.row_data(0);
        assert!(matches!(rx.try_recv(), Ok(Request::Page(5, 0))));
        cards.reset(6, 1);
        cards.insert(5, 0, vec![], "root");
        assert!(cards.pages.borrow().is_empty());
        assert!(cards.row_data(1).is_none());
        assert_eq!(duration(3_661_999), "01:01:01");
    }
}
