//! Repeatable in-window scroll workload. Run with SLINT_DEBUG_PERFORMANCE=refresh_lazy,console.
//! The renderer counts draws. Timer callbacks only generate input, never a frame count.
slint::include_modules!();

use slint::{
    Image, LogicalPosition, LogicalSize, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode,
    platform::{PointerEventButton, WindowEvent},
};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

const COUNT: usize = 5000;

fn cards(images: Rc<Vec<Image>>, last: Rc<Cell<i32>>) -> ModelRc<VideoData> {
    ModelRc::new(COUNT.map(move |i| {
        last.set(last.get().max(i));
        VideoData {
            key: i.to_string().into(),
            title: format!("Видео {i} · Длинное название для двух строк в каталоге").into(),
            folder: "Movies".into(),
            duration: "19:35".into(),
            detail: "Вчера · 45 МБ".into(),
            ready: true,
            fraction: if i % 4 == 0 { 0.52 } else { 0. },
            preview: images[i as usize % images.len()].clone(),
            ..Default::default()
        }
    }))
}

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(target_os = "macos")]
    {
        use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
        slint::BackendSelector::new()
            .with_winit_window_attributes_hook(|a| {
                a.with_fullsize_content_view(true)
                    .with_titlebar_transparent(true)
                    .with_title_hidden(true)
            })
            .select()?;
    }
    let ui = AppWindow::new()?;
    // Keep thumbnails resident to separate drawing from disk and decoder latency.
    let images = Rc::new(
        (0..60)
            .map(|i| {
                let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(384, 216);
                for (n, p) in pixels.make_mut_slice().iter_mut().enumerate() {
                    *p = Rgb8Pixel::new(
                        (n / 384 + 3 * i) as u8,
                        (n % 384 + 2 * i) as u8,
                        (n / 1536 + i) as u8,
                    );
                }
                Image::from_rgb8(pixels)
            })
            .collect::<Vec<_>>(),
    );
    let feed = Rc::new(Cell::new(0));
    let queue = Rc::new(Cell::new(0));
    ui.set_loading(false);
    ui.set_source_name("Тест прокрутки".into());
    ui.set_total(COUNT as i32);
    ui.set_cards(cards(images.clone(), feed.clone()));
    ui.set_queue(cards(images.clone(), queue.clone()));
    ui.set_player_frame(images[1].clone());
    ui.set_player_title("Тест очереди".into());
    ui.set_player_key("1".into());
    ui.set_has_frame(true);
    ui.set_queue_index(1);
    ui.set_playback(PlaybackInfo {
        paused: true,
        duration: "19:35".into(),
        fraction: 0.33,
        seconds: 1175.,
        ..Default::default()
    });
    ui.invoke_show_player();
    ui.invoke_dock();
    ui.show()?;
    ui.window().set_size(LogicalSize::new(1500., 968.));
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(400), move || {
        let Some(ui) = weak.upgrade() else { return };
        let win = ui.window();
        let size = win.size().to_logical(win.scale_factor());
        eprintln!("Surface {:?}, scale {}", win.size(), win.scale_factor());
        let position = LogicalPosition::new(size.width - 123., size.height - 54.);
        let button = PointerEventButton::Left;
        win.dispatch_event(WindowEvent::PointerMoved { position });
        win.dispatch_event(WindowEvent::PointerPressed { position, button });
        win.dispatch_event(WindowEvent::PointerReleased { position, button });
    });

    let weak = ui.as_weak();
    let timer = Timer::default();
    let start = Instant::now();
    let mut previous = 0.;
    timer.start(TimerMode::Repeated, Duration::from_millis(8), move || {
        let Some(ui) = weak.upgrade() else { return };
        let now = start.elapsed().as_secs_f32();
        if now >= 9.5 {
            let _ = slint::quit_event_loop();
            return;
        }
        if now < 1. {
            return;
        }
        let in_queue = now >= 5.;
        if previous == 0. || (in_queue && previous < 5.) {
            eprintln!("Scrolling {}", if in_queue { "queue" } else { "catalog" });
            previous = now;
            return;
        }
        let win = ui.window();
        let size = win.size().to_logical(win.scale_factor());
        let (position, speed) = if in_queue {
            (
                LogicalPosition::new(size.width - 156., size.height - 100.),
                850.,
            )
        } else {
            (
                LogicalPosition::new(size.width * 0.36, size.height * 0.53),
                1500.,
            )
        };
        // Keep scroll distance per second independent of renderer throughput.
        win.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.,
            delta_y: -speed * (now - previous),
        });
        previous = now;
    });
    slint::run_event_loop()?;
    eprintln!(
        "Highest requested indices: catalog {}, queue {}",
        feed.get(),
        queue.get()
    );
    assert!(
        feed.get() > 60 && queue.get() > 24,
        "both lists must actually scroll"
    );
    Ok(())
}
