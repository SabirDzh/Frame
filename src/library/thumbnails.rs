//! One bounded JPEG reader shared by the library and the player queue.
use local_video_library::config::AppPaths;
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};
use std::{
    io,
    sync::{
        Weak,
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
};

const CAPACITY: usize = 48;
type Pixels = SharedPixelBuffer<Rgb8Pixel>;

pub enum Target {
    Catalog(u64),
    Following(u64),
}

pub struct Preview {
    pub target: Target,
    pub id: i64,
    pub name: Weak<str>,
}

impl Preview {
    pub fn live(&self) -> bool {
        self.name.strong_count() != 0
    }

    fn decode(&self, paths: &AppPaths) -> Option<Pixels> {
        let bytes = paths.preview_bytes(self.id, &self.name.upgrade()?)?;
        let pixels = Image::load_from_data(&bytes, Some("jpg")).ok()?.to_rgb8()?;
        Some(visible_cover(pixels))
    }
}

// Older JPEGs contain the entire portrait frame. Match the scanner's center
// crop in memory, leaving room for both 16:9 cards and the 88x50 queue.
fn visible_cover(pixels: Pixels) -> Pixels {
    let (width, height) = (pixels.width(), pixels.height());
    if height <= width || width == 0 {
        return pixels;
    }
    let rows = (width * 3).div_ceil(5);
    let stride = width as usize * 3;
    let start = ((height - rows) / 2) as usize * stride;
    let end = start + rows as usize * stride;
    Pixels::clone_from_slice(&pixels.as_bytes()[start..end], width, rows)
}

pub struct Reader {
    tx: Option<SyncSender<(AppPaths, Preview)>>,
    thread: Option<JoinHandle<()>>,
}

impl Reader {
    pub fn start(deliver: impl Fn(Preview, Option<Pixels>) + Send + 'static) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<(AppPaths, Preview)>(CAPACITY);
        let thread = thread::Builder::new()
            .name("thumbnails".into())
            .spawn(move || {
                for (paths, request) in rx {
                    if request.live() {
                        let pixels = request.decode(&paths);
                        if request.live() {
                            deliver(request, pixels);
                        }
                    }
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    // Never block playback behind file I/O. Only a still-visible row needs
    // to retry if the user outruns the bounded queue.
    pub fn submit(&self, paths: &AppPaths, request: Preview) -> Result<(), TrySendError<Preview>> {
        if !request.live() {
            return Ok(());
        }
        self.tx
            .as_ref()
            .unwrap()
            .try_send((paths.clone(), request))
            .map_err(|error| match error {
                TrySendError::Full((_, request)) => TrySendError::Full(request),
                TrySendError::Disconnected((_, request)) => TrySendError::Disconnected(request),
            })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};

    #[test]
    fn thumbnail_reader_keeps_the_exact_center_of_old_portrait_covers() {
        let mut portrait = Pixels::new(320, 568);
        for (i, pixel) in portrait.make_mut_slice().iter_mut().enumerate() {
            *pixel = Rgb8Pixel::new((i / 320) as u8, (i % 320) as u8, 0);
        }
        let cropped = visible_cover(portrait.clone());
        assert_eq!((cropped.width(), cropped.height()), (320, 192));
        assert_eq!(
            cropped.as_slice(),
            &portrait.as_slice()[188 * 320..380 * 320]
        );

        for height in [180, 192, 240, 320] {
            let original = Pixels::new(320, height);
            let kept = visible_cover(original.clone());
            assert_eq!(kept.as_slice().as_ptr(), original.as_slice().as_ptr());
        }
    }

    #[test]
    fn thumbnail_reader_skips_evicted_tiles_and_bounds_pending_work() {
        let tmp = crate::common::Temp::new();
        let paths = AppPaths {
            data: tmp.path().into(),
            db: tmp.path().join("unused"),
            logs: tmp.path().join("logs"),
            thumbs: tmp.path().into(),
        };
        let (started, results) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let reader = Reader::start(move |job, pixels| {
            assert!(pixels.is_none());
            started.send(job.id).unwrap();
            if job.id == 1 {
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        })
        .unwrap();
        let enqueue = |id, name: &Arc<str>| {
            reader.submit(
                &paths,
                Preview {
                    target: Target::Catalog(1),
                    id,
                    name: Arc::downgrade(name),
                },
            )
        };
        let first = Arc::from("1.jpg");
        assert!(enqueue(1, &first).is_ok());
        assert_eq!(results.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        let stale = Arc::from("2.jpg");
        for _ in 0..CAPACITY - 1 {
            assert!(enqueue(2, &stale).is_ok());
        }
        let last = Arc::from("3.jpg");
        assert!(enqueue(3, &last).is_ok());
        assert!(matches!(enqueue(4, &last), Err(TrySendError::Full(_))));
        drop(stale);
        resume.send(()).unwrap();
        assert_eq!(results.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
        drop(reader);
        assert!(results.try_recv().is_err());
    }
}
