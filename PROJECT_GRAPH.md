# Граф проекта Frame

`git frame next` выводит путь по коду с номерами строк и фильтром тестов.
Без аргументов команда показывает ключи. Для обратного поиска подойдут `git frame cards.rs` и `git frame превью`.

```mermaid
flowchart TD
    UI["Slint · ui/app.slint"] --> Main["main.rs · Request"]
    Main -->|после показа окна · mpsc| L["library.rs · Library"]
    L --> CAT["library/catalog.rs · чтение страниц и папок"]
    CAT --> DB
    C -->|актуальные страницы| CAT
    CAT -->|страницы| C["cards.rs · Cards"]
    L --> TMB["library/thumbnails.rs · чтение JPEG"]
    TMB -->|миниатюры ленты и очереди| C
    C --> UI
    C --> CP["cards/palette.rs · оттенки обложки"]
    CP --> CH["feed.slint · CardHighlight"]
    CH --> UI
    L --> W["scanner/worker.rs"]
    W --> S["scanner/mod.rs · обход"]
    W --> F["media_tools.rs · FFmpeg / ffprobe"]
    F --> E["media_tools/wait.rs · событие завершения процесса"]
    S --> DB[("db/ · SQLite")]
    W --> DB
    L --> DB
    L --> P["playback.rs · Playback"]
    P --> DB
    UI --> PC["player_card.slint · мини-плеер в библиотеке"]
    PC -->|очередь папки| C
    PC -->|управление| Main
    P --> N["playback/notes.rs · заметки с таймкодами"]
    N --> DB
    N --> NM["playback/notes/model.rs · строки заметок"]
    NM --> UI
    L --> FSH["share/ · системное меню"]
    UI -->|Поделиться из карточки| FSH
    P --> OPT["player_menu.slint · звук, подсветка, таймер"]
    P -->|пауза индексации| W
    P --> V["player/ · LibVLC"]
    V --> VT["video_toolbox.rs / .m · аппаратный декодер macOS"]
    VT --> MB
    VT --> AV["av_tracks · часы аудиовыхода и субтитры"]
    V --> MB["player/frames.rs · последний кадр"]
    MB --> YUV["player/frames/planar.rs · I420 и Accelerate на macOS"]
    MB -->|FrameReady| L
    P --> Q["timeline/ · кадры для перемотки"]
    UI --> MW["mini_player.slint · размер PiP в пикселях"]
    MW --> Main
    Q --> V
    Q --> UI
    L --> H["hover.rs"]
    H --> V
    H -->|кадр и подтверждение перемотки| UI
    H -->|позиция превью| DB
    UI --> MOT["motion.slint · переходы меню и диалогов"]
    MW --> MOT
    FA --> MOT
    UI --> HP["preview_settings.slint"]
    HP -->|язык, тема, пути и превью| L
    HP --> U
    UI --> FA["file_actions.slint · меню и подтверждение"]
    FA --> FM["library/manage.rs · команды пользователя"]
    FM --> DL["library/download.rs · одна ссылка"]
    DL --> DT["download/tools.rs · проверка yt-dlp и Deno"]
    DT -->|установка по команде| TR["updates/transport.rs · отмена загрузки"]
    TR --> G
    DL --> DP["download/process.rs · загрузка во временную папку"]
    DP -->|потоки на диске| W
    DL --> DI["scanner/files/import.rs · безопасное сохранение"]
    DI --> DB
    FM --> FS["scanner/files.rs · проверка путей и действия на диске"]
    FS --> DB
    FM -->|пауза и сброс незаконченного обхода| W
    P --> T["translation/ · по запросу"]
    T -->|текст| Y["Яндекс Переводчик"]
    T -->|публичная ссылка по кнопке| VOT["translation/vot.rs · vot-cli"]
    T -->|выбранная дорожка по кнопке| AUDIO["scanner/media_tools/vot.rs · чёрный MP4"]
    AUDIO --> DISK["translation/disk.rs · Яндекс Диск"]
    DISK -->|закрытый канал stdin| BR["scripts/vot-bridge/disk.js · Deno"]
    BR --> VOT
    VOT --> CACHE["translation/cache.rs · кэш и временные файлы"]
    T -->|согласие на сохранение| CRED["credentials.rs · Keychain / Credential Manager"]
    T --> JOBS["maintenance.rs · фоновое обслуживание"]
    JOBS -->|повтор отзыва| DISK
    JOBS -->|LFU| CACHE
    CACHE --> BACKUP["cache/rdb.rs · Valkey RDB"]
    UI -->|удаление перевода выбранного видео| CACHE
    T -->|сохранить звук локально| EX["scanner/files/audio.rs · M4A, MKA и MP3"]
    EX --> AUDIO
    DISK -->|отзыв ссылки и корзина| DH["translation/disk/http.rs · системный curl"]
    DL -->|ссылка без параметров доступа| DB
    VOT -->|MP3 и SRT| MIX["translation/dub.rs · озвучка"]
    MIX --> AV
    MIX --> V
    VOT -->|субтитры| UI
    UI --> U["updates.rs"]
    U --> G["GitHub Releases"]
    U --> SIG["updates/signature.rs · подпись манифеста"]
    SIG -->|проверенная версия и SHA-256| UP["updates/package.rs · ZIP и проверка состава"]
```

## Поиск по задачам

Стрелки в таблице задают порядок чтения. После `#` указан уникальный фрагмент строки. Последняя колонка подходит для `cargo test --frozen -q ФИЛЬТР`.

| Ключ | Задача | Где искать | Тест |
|---|---|---|---|
| `app` | Запуск, события, поток библиотеки | `src/main.rs#fn main(` → `src/ui/app.slint#component AppWindow` → `src/main.rs#enum Request` → `src/library.rs#fn run(` | `library_controls_and_video_layout` |
| `display` | Язык интерфейса, тема, видимость пути на карточках | `src/ui/preview_settings.slint#component Selector` → `src/main.rs#fn apply_display` → `src/locale.rs` → `src/ui/lang/ru/LC_MESSAGES/local-video-library.po` → `src/library.rs#Request::Display(value)` → `src/db/playback.rs#fn display_settings` | `hover_settings_survive` |
| `download` | Скачивание по ссылке, yt-dlp, Deno, отмена и добавление в каталог | `src/ui/app.slint#function download-started` → `src/ui/file_actions.slint#component TransferPanel` → `src/library/download.rs#fn begin_download` → `src/library/download/tools.rs#fn resolve(` → `src/updates/transport.rs#struct DownloadCancel` → `src/updates/transport.rs#fn github_binary` → `src/library/download/process.rs#fn fetch(` → `src/scanner/worker.rs#fn assemble(` → `src/scanner/media_tools.rs#fn prepare_download` → `src/scanner/media_tools.rs#fn download_size(` → `src/scanner/files/import.rs#fn stage(` → `src/scanner/files/import.rs#fn publish_download` → `src/scanner/worker.rs#fn imported(` | `download_` |
| `files` | Копирование пути, переименование, перемещение, корзина, создание папок | `src/ui/file_actions.slint#component FileDialog` → `src/ui/app.slint#function submit-file` → `src/library/manage.rs#fn manage(` → `src/scanner/files.rs#struct LibraryFiles` → `src/volume.rs#fn same_library_volume` → `src/scanner/files/native.rs` → `src/db/videos.rs#fn relocate(` → `src/scanner/worker.rs#fn files_changed` | `file_commands_` |
| `navbar` | Перетаскивание выделения между вкладками, отмена и выбор при отпускании | `src/ui/common.slint#component Sections` → `src/ui/app.slint#nav := Sections` → `src/ui/app.slint#function switch-to(` → `src/main.rs#fn check_section_drag(` | `library_controls_and_video_layout` |
| `motion` | Плавное открытие и закрытие настроек, меню и модальных окон | `src/ui/motion.slint#component Motion` → `src/ui/motion.slint#component DialogSurface` → `src/ui/app.slint#settings := Motion` → `src/ui/player_view.slint#menu := Motion` → `src/ui/notes.slint#viewer := Motion` → `src/ui/mini_player.slint#speed-menu := Motion` → `src/main.rs#fn check_overlay_motion(` | `library_controls_and_video_layout` |
| `theme` | Стиль, цвета, вкладки, скролл | `src/ui/common.slint#global Theme` → `src/ui/common.slint#component Sections` → `src/ui/scrollbar.slint#component Scrollbar` | `library_controls_and_video_layout` |
| `root` | Выбор папки, смена библиотеки | `src/ui/folders.slint#component Picker` → `src/picker.rs#fn browse(` → `src/library.rs#fn choose(` → `src/db/selection.rs#fn library_slot` | `picking_another_root` |
| `volume` | Диск, буква, подключение | `src/volume_events.rs` → `src/library.rs#fn check(` → `src/volume.rs#fn resolve_root_path` | `volume_remount` |
| `db` | Пути данных, SQLite, миграции | `src/config.rs#fn resolve(` → `src/db/mod.rs#fn open(` → `src/db/mod.rs#fn migrate` | `schema_migration` |
| `startup` | Первое окно, фоновая миграция и проверка каталога | `src/main.rs#window.show()?` → `src/library.rs#fn open(` → `src/db/videos.rs#fn prepare_sorting` → `src/updates.rs#fn startup(` → `src/library.rs#fn start(` → `src/library.rs#fn show_cache` → `src/db/queue.rs#fn snapshot_ready` | `restart_shows_catalog` |
| `scan` | Обход, расширения, ссылки, исключения, границы тома | `src/scanner/mod.rs#fn scan(` → `src/scanner/mod.rs#fn canonical_entry_with(` → `src/volume.rs#fn same_library_volume` → `src/scanner/exclusions.rs#fn skip_dir` → `src/db/videos.rs#fn publish(` | `scanner_` |
| `index` | Индексация, загрузка, пауза, очередь | `src/ui/index_status.slint#component ScanCenter` → `src/library.rs#Request::Toggle =>` → `src/scanner/worker.rs#fn set_pause` → `src/db/queue.rs#fn set_user_paused` | `worker_pause_persists` |
| `thumb` | Превью JPEG, FFmpeg, таймаут | `src/scanner/worker.rs#fn process(` → `src/scanner/media_tools.rs#fn extract(` → `src/scanner/media_tools.rs#fn run_capped` → `src/scanner/media_tools/wait.rs#fn wait_for_exit(` → `src/db/queue.rs#fn finish_job` | `real_media_short_long` |
| `catalog-reader` | Фоновое чтение SQLite, смена фильтра и библиотеки | `src/library.rs#fn load_view` → `src/library/catalog.rs#fn load(` → `src/library/catalog.rs#fn read(` → `src/db/mod.rs#fn open_catalog` → `src/db/videos.rs#fn catalog_summary` → `src/library.rs#fn catalog_result` | `catalog_reader_` |
| `feed` | Лента, карточки, отмена невидимых страниц, виртуализация | `src/ui/feed.slint#component Feed` → `src/cards.rs#fn row_data` → `src/library.rs#Request::Page(view` → `src/library/catalog.rs#fn page(` → `src/library/catalog.rs#let wanted =` → `src/db/videos.rs#fn query_feed_page` | `model_is_lazy` |
| `thumbnails` | Фоновая загрузка JPEG ленты и очереди, отмена при смене карточки | `src/cards.rs#fn row_data` → `src/library.rs#fn preview(` → `src/library/thumbnails.rs#fn submit` → `src/config.rs#fn preview_bytes` → `src/library/thumbnails.rs#fn visible_cover` → `src/cards.rs#fn preview(` | `thumbnail_reader` |
| `scroll` | Прокрутка каталога и очереди, рендерер macOS, замер FPS | `Cargo.toml#renderer-skia` → `src/ui/feed.slint#component Feed` → `src/ui/player_card.slint#component QueueList` → `examples/scroll_profile.rs#fn main(` | `library_controls_and_video_layout` |
| `highlight` | Анимация карточки и цвет фона при наведении | `src/cards.rs#fn preview(` → `src/cards.rs#fn first_frame(` → `src/cards/palette.rs#fn sample<` → `src/ui/feed.slint#component CardHighlight` → `src/ui/following.slint#highlight := CardHighlight` → `src/main.rs#fn check_card_highlight` | `card_palette_` |
| `search` | Поиск по названию, задержка ввода, LIKE | `src/ui/app.slint#search-box :=` → `src/ui/app.slint#search-delay :=` → `src/main.rs#window.on_query` → `src/db/videos.rs#fn pattern(` → `src/db/videos.rs#fn query_feed_page` | `sparse_search_hint` |
| `sort` | Сортировка по названию, дате и длительности | `src/ui/app.slint#<SortOrder> sort-order:` → `src/main.rs#window.on_query` → `src/library.rs#fn load_view` → `src/db/videos.rs#fn title_key` → `src/db/videos.rs#fn query_feed_page` | `series_sort` |
| `duration` | Порядок карточек по длительности при индексации | `src/db/videos.rs#fn prepare_sorting` → `src/db/videos.rs#fn query_feed_page` → `src/cards.rs#fn schedule_reorder` → `src/library.rs#Request::Reorder(view, starts)` → `src/db/videos.rs#fn reordered_pages` → `src/cards.rs#fn reorder(` | `duration_sort` |
| `folders` | Папки, хлебные крошки | `src/ui/folders.slint#component Breadcrumbs` → `src/library.rs#fn load_view` → `src/db/videos.rs#fn child_folders` | `feed_pagination_and_folders` |
| `folder-actions` | Меню папки, выбор места создания, перенос дерева и корзина | `src/ui/folders.slint#component FolderTile` → `src/ui/feed.slint#callback folder-more` → `src/ui/app.slint#function open-action` → `src/ui/file_actions.slint#component FileDialog` → `src/library/manage.rs#fn destinations` → `src/scanner/files.rs#fn creation_parent` → `src/scanner/files.rs#fn folder_token` → `src/db/videos.rs#fn relocate_folder` → `src/scanner/files/native.rs` | `folder_commands_` |
| `hover` | Воспроизведение и перемотка в карточке, передача позиции плееру | `src/ui/feed.slint#component VideoTile` → `src/main.rs#window.on_hover_video` → `src/library.rs#let handoff = match` → `src/hover.rs#fn open(` → `src/player/mod.rs#fn new_card_preview` | `hover_` |
| `hover-seek` | Ползунок превью и подтверждение последней перемотки | `src/ui/feed.slint#<float> displayed-time` → `src/ui/app.slint#hover-seek(key, fraction, serial)` → `src/main.rs#window.on_hover_seek` → `src/library.rs#Some(Request::HoverSeek` → `src/hover.rs#fn seek(` → `src/hover.rs#w.set_hover_seek_ack` | `library_controls_and_video_layout` |
| `hover-tracks` | Звук и субтитры в превью | `src/ui/feed.slint#component PreviewButton` → `src/main.rs#window.on_hover_toggle` → `src/library.rs#Some(Request::HoverToggle` → `src/hover.rs#fn toggle(` → `src/player/audio_tests.rs#fn card_preview_only` | `hover_tracks_start_off` |
| `preview-settings` | Настройки превью, автозапуск и история карточек | `src/ui/app.slint#PreviewSettingsPanel {` → `src/ui/preview_settings.slint#component PreviewSettingsPanel` → `src/library.rs#fn publish_preview_settings` → `src/db/playback.rs#fn preview_settings(` | `hover_settings_persist` |
| `play` | Плеер, открытие, остановка | `src/ui/player_view.slint#component PlayerView` → `src/library.rs#fn dispatch` → `src/playback.rs#fn open(` → `src/player/mod.rs#impl PreparedMedia` → `src/player/mod.rs#fn open_prepared` → `src/library.rs#fn leave_player` | `libvlc_stop_and_reopen` |
| `warmup` | Фоновая подготовка VideoToolbox, Metal и модулей LibVLC на macOS | `src/library.rs#player::prepare_playback()` → `src/player/vlc_ffi.rs#fn prepare_playback(` → `src/player/video_toolbox.rs#fn prepare()` → `src/player/video_toolbox.m#void frame_vt_prepare(` → `src/player/mod.rs#fn init_software(` → `src/player/vlc_ffi.rs#fn visit_playback_plugins` → `src/player/vlc_ffi.rs#fn prepare_plugin(` | `playback_warmup` |
| `av-sync` | Звуковые дорожки, часы аудиовыхода, эффекты и субтитры VideoToolbox | `src/player/mod.rs#fn set_audio_track` → `src/player/video_toolbox.rs#impl Clock` → `src/player/av_tracks.rs#impl Streams` → `src/player/av_tracks.m#bool frame_audio_start(` → `src/scanner/subtitles.rs#fn adjacent(` → `src/playback.rs#p.caption(item.position)` → `src/ui/feed.slint#text: root.tracks.caption` → `tests/fixtures/streams.mp4` | `video_toolbox_` |
| `formats` | Контейнеры, сигнатуры, обложки, AV1 | `src/scanner/mod.rs#pub const ALLOWED_EXTENSIONS` → `src/scanner/media_tools.rs#fn demuxer(` → `src/player/mod.rs#fn input(` → `src/player/mod.rs#fn with_catalog_duration(` → `src/player/video_toolbox.rs#fn cover(` → `src/player/video_toolbox.m#bool frame_vt_cover(` | `scanner_matches_supported_` |
| `vt` | Аппаратное декодирование H.264, HEVC, AV1 и ProRes на macOS, синхронизация, перемотка и возврат к LibVLC | `build.rs#fn video_toolbox(` → `src/player/mod.rs#fn open_prepared` → `src/player/video_toolbox.m#void *frame_vt_open(` → `src/player/video_toolbox.rs#fn play(` → `src/player/frames.rs#fn dimensions(` → `tests/fixtures/colors.mp4` | `video_toolbox_` |
| `frame` | Кадр, размер, размытие, LibVLC | `src/player/vlc_ffi.rs#struct Api` → `src/player/frames.rs#struct Surface` → `src/playback.rs#fn tick(` → `src/backdrop.rs#fn blurred` → `src/ui/player_view.slint#canvas :=` | `background_softens_edges` |
| `compact-output` | Вывод I420, размер карточки, повторные кадры на паузе | `src/ui/app.slint#changed compact` → `src/main.rs#window.on_compact_output` → `src/library.rs#Some(Request::CompactOutput` → `src/playback.rs#fn set_compact_output` → `src/player/mod.rs#fn set_compact_output` → `src/scanner/media_tools.rs#fn color_matrix` → `src/player/frames.rs#fn output_size` → `src/player/frames/planar.rs#fn render(` | `compact_output_` |
| `pip-output` | Физический размер кадра отдельного окна PiP | `src/ui/mini_player.slint#changed pixels` → `src/main.rs#Request::PipOutput(pixels)` → `src/library.rs#Some(Request::PipOutput` → `src/playback.rs#fn set_pip_output` → `src/player/mod.rs#fn set_pip_output` → `src/player/frames.rs#fn output_size` | `compact_output_` |
| `frame-ready` | Уведомления о готовности кадров, занятый интерфейс, повторное открытие | `src/player/mod.rs#fn on_frame_ready` → `src/player/frames.rs#fn publish(` → `src/playback.rs#tx.send(Request::FrameReady)` → `src/library.rs#let frame_ready` → `src/player/frames.rs#fn take_for_ui(` → `src/player/frames.rs#impl Drop for Delivery` | `frame_ready_` |
| `pause` | Пауза, возобновление и подтверждение смены состояния | `src/ui/player_view.slint#play := PlayerButton` → `src/playback.rs#fn command(` → `src/player/mod.rs#fn set_paused(` → `src/library.rs#playback.state_wait()` → `src/playback.rs#fn state_wait(` → `src/playback.rs#fn tick(` | `precise_seek_cancel` |
| `window` | Полный экран, выход в карточку и возврат, PiP, заголовок | `src/ui/player_view.slint#Exit full screen` → `src/surfaces.rs#PlayerAction::Dock =>` → `src/ui/app.slint#function dock(` → `src/ui/app.slint#function present-in-library` → `src/ui/app.slint#function attach(` → `src/ui/app.slint#function set-video-fullscreen` → `src/surfaces.rs#struct Fullscreen` → `src/ui/player_card.slint#component PlayerCard` → `src/ui/mini_player.slint#component MiniWindow` → `src/ui/window_controls.slint#component WindowControls` → `src/main.rs#with_titlebar_transparent` → `src/main.rs#fn check_mini` | `library_controls_and_video_layout` |
| `dock` | Плавающая карточка плеера в библиотеке и очередь папки | `src/ui/player_keys.slint#e.modifiers.shift ? PlayerAction.dock` → `src/ui/player_view.slint#fullscreen-action: full ?` → `src/surfaces.rs#PlayerAction::Dock =>` → `src/ui/app.slint#animate dock-progress` → `src/ui/app.slint#card := PlayerCard` → `src/ui/player_card.slint#component PlayerCard` → `src/ui/player_card.slint#component QueueList` → `src/db/videos.rs#fn preceding_count` → `src/playback.rs#fn queue_query` → `src/library/catalog.rs#fn queue(` → `src/db/videos.rs#impl QueuePage` → `src/main.rs#fn check_player_card` | `library_controls_and_video_layout` |
| `keys` | Горячие клавиши, раскладка | `src/ui/player_keys.slint#global PlayerShortcuts` → `src/ui/player_keys.slint#key-pressed` → `src/ui/player_view.slint#fullscreen-action: full ?` → `src/ui/app.slint#PlayerShortcuts.fullscreen(event)` → `src/surfaces.rs#fn bind(` → `src/playback.rs#fn command` → `src/main.rs#fn check_fullscreen_keys` | `library_controls_and_video_layout` |
| `quality` | Качество, резкость и физический размер окна, Lanczos | `src/ui/player_menu.slint#label: @tr("Quality")` → `src/ui/player_controls.slint#struct PlaybackOptions` → `src/ui/app.slint#changed playback-pixels` → `src/main.rs#window.on_viewport` → `src/library.rs#Some(Request::Viewport` → `src/db/playback.rs#fn save_video_settings` → `src/playback.rs#fn set_video_settings` → `src/player/mod.rs#fn set_quality` → `src/player/mod.rs#fn adjust_first_frame` → `src/player/vlc_ffi.rs#video_get_size(*mut` → `src/player/frames.rs#fn set_track_size` → `src/player/frames.rs#fn target(` → `src/player/frames/scale.rs#struct Scaler` → `src/player/frames/planar.rs#fn scale_packed` → `src/player/video_toolbox.m#void frame_vt_render(` | `quality_` |
| `speed` | Скорость, настройки | `src/ui/player_controls.slint#global Speeds` → `src/ui/player_menu.slint#component PlayerMenu` → `src/player/mod.rs#fn set_rate` → `src/player/video_toolbox.rs#fn set_rate` → `src/player/av_tracks.rs#fn set_rate` → `src/player/av_tracks.m#void frame_audio_rate(` | `libvlc_local_video` |
| `export-audio` | Экспорт звука, оригинал и MP3, битрейт, выбор папки | `src/ui/player_menu.slint#root.navigate(Page.export-audio)` → `src/ui/translation.slint#component ExportPanel` → `src/ui/app.slint#callback choose-export-folder` → `src/translation/mod.rs#w.on_choose_export_folder` → `src/picker/native.rs#pub fn folder(_:` → `src/picker/native.rs#pub fn folder(window:` → `src/translation/mod.rs#w.on_export_audio` → `src/translation/disk.rs#fn export(` → `src/scanner/files/audio.rs#fn export_audio(` → `src/scanner/media_tools/vot.rs#fn write_audio` → `src/translation/disk/tests.rs#fn export_audio_mp3_checks` | `export_audio` |
| `audio` | Звук, громкость, дорожки | `src/ui/player_controls.slint#component VolumeButton` → `src/playback.rs#fn command` → `src/player/mod.rs#fn set_audio_track` → `src/player/audio_tests.rs#fn decodes_two` | `decodes_two_distinct` |
| `effects` | Выравнивание громкости и усиление голоса | `src/ui/player_menu.slint#label: @tr("Voice boost")` → `src/playback.rs#fn configure(` → `src/player/mod.rs#fn set_audio_effects` → `src/player/vlc_ffi.rs#fn compress(` | `audio_effects` |
| `sleep` | Таймер сна и блокировка автоперехода | `src/ui/player_menu.slint#label: @tr("Sleep timer")` → `src/playback.rs#fn timer_wait` → `src/library.rs#rx.recv_timeout(wait)` | `sleep_timer` |
| `notes` | Заметки, форматирование, таймкоды и переход | `src/ui/notes.slint#component NotesPanel` → `src/ui/icons/note-time.svg` → `src/playback/notes/text.rs#fn parse_time(` → `src/playback/notes.rs#fn note(` → `src/db/notes.rs#fn save_note(` → `src/playback/notes/model.rs#fn save(` | `timed_notes` |
| `note-image` | Вложение, миниатюра и просмотр изображения заметки | `src/ui/notes.slint#global NoteTools` → `src/ui/icons/note-image.svg` → `src/picker/native.rs#pub fn picture(_:` → `src/picker/native.rs#pub fn picture(window:` → `src/playback/notes/picture.rs#fn read(` → `src/db/notes.rs#fn note_image(` → `src/playback/notes.rs#event.op == NoteAction::View` | `timed_notes_reopen_attachment` |
| `share` | Поделиться локальным файлом из карточки или плеера с проверкой идентичности | `src/ui/feed.slint#dots := TouchArea` → `src/ui/app.slint#callback share-card-selected` → `src/share/mod.rs#fn bind_catalog(` → `src/playback.rs#let sharing =` → `src/share/mod.rs#struct Selection` → `src/player/mod.rs#struct FileIdentity` → `src/share/mod.rs#fn request(` → `src/share/macos.rs#fn show(` → `src/share/windows.rs#fn present(` | `share_revalidates` |
| `seek` | Перемотка, главы, превью на шкале | `src/ui/player_controls.slint#component SeekBar` → `src/timeline.rs#fn remember` → `src/player/mod.rs#fn seek_ms` | `seek_preview_is_bounded` |
| `scrub` | Точная перемотка, жест вверх, лента кадров | `src/ui/player_view.slint#refine(s) =>` → `src/ui/precise_seek.slint#component PreciseSeek` → `src/timeline/sampling.rs#fn wait_for_request` → `src/timeline/sampling.rs#fn sample_batch` → `src/timeline/sampling.rs#fn store_if_wanted` → `src/playback.rs#PlayerAction::BeginScrub =>` → `src/main.rs#fn check_precise_seek` | `precise_seek` |
| `end` | Конец видео, повтор, автопереход | `src/ui/end_actions.slint#component EndActions` → `src/playback.rs#fn command` → `src/playback.rs#fn tick(` → `src/db/playback.rs#fn neighbor` | `replay_reopens` |
| `next` | Следующие видео, каталог поверх плеера | `src/ui/player_view.slint#function set-catalog` → `src/ui/following.slint#component FollowingPanel` → `src/cards.rs#fn following(` → `src/library.rs#Request::FollowingPage` → `src/playback.rs#fn queue_query` → `src/library/catalog.rs#fn queue(` → `src/db/videos.rs#impl QueuePage` → `src/db/videos.rs#fn following_page` → `src/playback.rs#fn choose_following` | `following_` |
| `history` | Недавние, продолжить просмотр, позиция | `src/playback.rs#fn save(` → `src/db/playback.rs#fn save_position` → `src/db/videos.rs#fn query_feed_page` | `continue_feed` |
| `subs` | Субтитры, текстовые дорожки, SRT | `src/player/mod.rs#fn set_subtitle_track` → `src/scanner/subtitles.rs#fn read(` → `src/scanner/media_tools.rs#fn subtitle_packets` → `src/scanner/subtitles.rs#fn text_codec(` | `text_tracks_probe` |
| `translate` | Перевод субтитров, Яндекс | `src/ui/translation.slint#component TranslationPanel` → `src/translation/mod.rs#fn handle(` → `src/translation/yandex.rs#fn translate(` → `src/updates/winhttp.rs#fn translate(` | `only_selected_cue_text` |
| `vot` | Озвучка и субтитры по публичной ссылке, кэш | `src/ui/translation.slint#callback translate-link` → `src/translation/mod.rs#w.on_translate_link` → `src/translation/vot.rs#fn public_url` → `src/library/download.rs#let public_url =` → `src/db/playback.rs#fn remember_video_source` → `src/translation/vot.rs#fn download(` → `src/scanner/subtitles.rs#fn read_timed_file` → `scripts/install-vot.zsh` | `vot_` |
| `vot-cache` | Частота использования дорожек, лимит 1 ГиБ, ежедневная копия Valkey RDB и восстановление | `src/main.rs#translation::maintenance` → `src/translation/maintenance.rs#fn start(` → `src/translation/cache.rs#fn hit(` → `src/translation/cache.rs#fn sweep` → `src/translation/cache/rdb.rs#fn snapshot(` → `src/translation/cache/rdb.rs#fn restore(` | `vot_cache` |
| `vot-remove` | Удаление перевода для одного видео из карточки и плеера | `src/ui/file_actions.slint#callback translations()` → `src/ui/player_view.slint#callback remove-tracks` → `src/ui/app.slint#function show-removal` → `src/ui/translation.slint#component VotRemoval` → `src/library.rs#Some(Request::RemoveVot` → `src/translation/mod.rs#fn remove_cached` → `src/playback.rs#fn remove_vot` | `library_controls_and_video_layout` |
| `vot-token` | Сохранение OAuth по выбору пользователя, Keychain и Credential Manager, повтор отзыва ссылок | `src/ui/translation.slint#remember := VotCheckBox` → `src/translation/credentials.rs#fn save(` → `src/translation/keychain.m#int frame_disk_credential` → `src/translation/maintenance.rs#fn process(` → `src/translation/disk.rs#fn recover(` | `vot_token` |
| `vot-bridge` | Приватная передача ссылки Диска в изолированный клиент VOT | `src/translation/vot.rs#fn bridge(` → `src/library/download/tools.rs#fn vot_runtime` → `scripts/install-vot-disk.mjs` → `scripts/vot-bridge/build.mjs` → `scripts/vot-bridge/disk.js` → `src/translation/vot.rs#fn vot_disk_link_is_only_passed_on_stdin` | `vot_disk` |
| `vot-disk` | Перевод локального звука через Яндекс Диск, отзыв ссылки | `src/ui/translation.slint#callback translate-disk` → `src/translation/mod.rs#w.on_translate_disk` → `src/translation/vot.rs#fn run_for(` → `src/translation/disk.rs#fn cache_id` → `src/scanner/media_tools/vot.rs#fn vot_audio_tracks` → `src/scanner/media_tools/vot.rs#fn vot_copy` → `src/translation/disk.rs#fn with_share` → `src/translation/disk/http.rs#impl Transport for Disk` → `src/updates/transport.rs#use curl::command as system_curl` → `src/translation/disk.rs#fn cleanup(` → `src/translation/mod.rs#fn finish_background_jobs` → `src/main.rs#translation::finish_background_jobs` → `src/translation/disk/tests.rs#fn vot_disk_shares_only_a_verified_link_and_always_revokes` | `vot_disk` |
| `vot-audio` | Синхронизация перевода и приглушение оригинала | `src/playback.rs#let mut audio = p.audio_tracks` → `src/translation/dub.rs#fn follow(` → `src/player/voice.rs#pub fn attach_voice` → `src/player/video_toolbox.rs#fn attach_voice` → `src/player/av_tracks.rs#fn attach_voice` → `src/player/av_tracks.m#bool frame_voice_attach` → `src/player/audio_tests.rs#fn vot_mp3_decodes` | `vot_` |
| `publisher` | Подпись обновлений и контроль распакованного пакета | `scripts/sign-update.zsh` → `assets/update-key.hex` → `src/updates.rs#signature::authenticate` → `src/updates/signature.rs#fn authenticate` → `src/updates/signature.m#bool frame_verify_update` → `src/updates/install.rs#fn fingerprint` → `tests/fixtures/update-signature.hex` | `publisher_signature` |
| `update` | Обновление, версия GitHub, скачивание | `src/ui/preview_settings.slint#callback updates()` → `src/ui/updates.slint#component UpdatePanel` → `src/updates.rs#fn compare(` → `src/updates/package.rs#fn receive(` → `src/updates/transport.rs#fn download(` → `src/updates/transport.rs#fn github_binary` | `only_a_complete_matching_asset` |
| `install` | Проверка ZIP, установка, откат | `src/updates/package.rs#fn verify(` → `src/updates/install.rs#fn activate(` → `src/updates/install/windows.rs#fn install(` | `checks_frame_package` |
| `build` | Сборка, обновление /Applications/Frame.app, версии, CI, релиз | `Cargo.toml#[package]` → `.cargo/config.toml#MACOSX_DEPLOYMENT_TARGET` → `assets/Info.plist#CFBundleVersion` → `assets/Frame.rc#FILEVERSION` → `build.rs#slint_build::compile` → `.github/workflows/build.yml` → `scripts/package.zsh#installed=/Applications/Frame.app` → `scripts/build-media.sh` → `scripts/skia-cargo.zsh` → `scripts/skia_env.rs` → `scripts/test-skia-pins.zsh` → `scripts/vlc_cache.rs` | `packaged_versions_match_cargo` |
| `tests` | Тесты интерфейса и интеграции | `src/main.rs#fn check_player_layout` → `src/lib.rs` → `tests/common/mod.rs` → `tests/db_and_scanner_tests.rs` → `tests/worker_and_volume_tests.rs` | `library_controls_and_video_layout` |

## Сопровождение

Изменяйте таблицу вместе с маршрутами и тестами. Команда `git frame --check` проверяет пути, уникальность фрагментов, фильтры тестов и покрытие Rust и Slint в `src/` и `tests/`. Диаграмма показывает основные связи вручную.

При работе с интерфейсом дополнительно проверяйте `cargo test --frozen -q library_controls_and_video_layout`. Для проверки реального ZIP задайте `FRAME_TEST_ARCHIVE`. Пути к локальным медиабиблиотекам описаны в разделе «Сборка и тестирование» в README.md.

Без локальной команды ищите строку через `rg -i 'following|каталог' PROJECT_GRAPH.md`. Утилита собирается отдельно от приложения, без зависимостей.

## Подключение в новом клоне

Если имя `frame` свободно, выполните один раз в корне проекта в zsh, bash или Git Bash. Команда соберёт утилиту при первом запросе и после изменения её исходника. Таблица читается заново при каждом запросе.

```sh
git config --local alias.frame '!f() {
  p=target/frame-graph
  if test "$OS" = Windows_NT; then p=$p.exe; fi
  if test ! -x "$p" || ! cmp -s scripts/frame_graph.rs "$p.src"; then
    mkdir -p target && rustc --edition=2024 scripts/frame_graph.rs -o "$p" &&
      cp scripts/frame_graph.rs "$p.src" || return 1
  fi
  "$p" "$@"
}; f'
```
