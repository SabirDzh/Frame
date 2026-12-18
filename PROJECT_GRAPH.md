# Граф проекта Frame

`git frame next` выводит путь по коду с номерами строк и фильтром тестов.
Без аргументов команда показывает ключи. Для обратного поиска подойдут `git frame cards.rs` и `git frame превью`.

```mermaid
flowchart TD
    UI["Slint · ui/app.slint"] --> Main["main.rs · Request"]
    Main -->|mpsc| L["library.rs · Library"]
    L -->|страницы и превью| C["cards.rs · Cards"]
    C --> UI
    C --> CP["cards/palette.rs · оттенки обложки"]
    CP --> CH["feed.slint · CardHighlight"]
    CH --> UI
    L --> W["scanner/worker.rs"]
    W --> S["scanner/mod.rs · обход"]
    W --> F["media_tools.rs · FFmpeg / ffprobe"]
    S --> DB[("db/ · SQLite")]
    W --> DB
    L --> DB
    L --> P["playback.rs · Playback"]
    P --> DB
    P --> N["playback/notes.rs · заметки с таймкодами"]
    N --> DB
    L --> FSH["share/ · системное меню"]
    UI -->|Поделиться из карточки| FSH
    P --> OPT["player_menu.slint · звук, подсветка, таймер"]
    P -->|пауза индексации| W
    P --> V["player/ · LibVLC"]
    P --> Q["timeline/ · кадры для перемотки"]
    Q --> V
    Q --> UI
    L --> H["hover.rs"]
    H --> V
    H -->|позиция превью| DB
    UI --> HP["preview_settings.slint"]
    HP -->|язык, тема, пути и превью| L
    HP --> U
    UI --> FA["file_actions.slint · меню и подтверждение"]
    FA --> FM["library/manage.rs · команды пользователя"]
    FM --> FS["scanner/files.rs · проверка путей и действия на диске"]
    FS --> DB
    FM -->|пауза и сброс незаконченного обхода| W
    P --> T["translation/ · по запросу"]
    T -->|текст| Y["Яндекс Переводчик"]
    UI --> U["updates.rs"]
    U --> G["GitHub Releases"]
```

## Поиск по задачам

Стрелки в таблице задают порядок чтения. После `#` указан уникальный фрагмент строки. Последняя колонка подходит для `cargo test --frozen -q ФИЛЬТР`.

| Ключ | Задача | Где искать | Тест |
|---|---|---|---|
| `app` | Запуск, события, поток библиотеки | `src/main.rs#fn main(` → `src/ui/app.slint#component AppWindow` → `src/main.rs#enum Request` → `src/library.rs#fn run(` | `library_controls_and_video_layout` |
| `display` | Язык интерфейса, тема, видимость пути на карточках | `src/ui/preview_settings.slint#component Selector` → `src/main.rs#fn apply_display` → `src/locale.rs` → `src/ui/lang/ru/LC_MESSAGES/local-video-library.po` → `src/library.rs#Request::Display(value)` → `src/db/playback.rs#fn display_settings` | `hover_settings_survive` |
| `files` | Копирование пути, переименование, перемещение, корзина, создание папок | `src/ui/file_actions.slint#component FileDialog` → `src/ui/app.slint#function submit-file` → `src/library/manage.rs#fn manage(` → `src/scanner/files.rs#struct LibraryFiles` → `src/volume.rs#fn same_library_volume` → `src/scanner/files/native.rs` → `src/db/videos.rs#fn relocate(` → `src/scanner/worker.rs#fn files_changed` | `file_commands_` |
| `theme` | Стиль, цвета, вкладки, скролл | `src/ui/common.slint#global Theme` → `src/ui/common.slint#component Sections` → `src/ui/scrollbar.slint#component Scrollbar` | `library_controls_and_video_layout` |
| `root` | Выбор папки, смена библиотеки | `src/ui/folders.slint#component Picker` → `src/picker.rs#fn browse(` → `src/library.rs#fn choose(` → `src/db/selection.rs#fn library_slot` | `picking_another_root` |
| `volume` | Диск, буква, подключение | `src/volume_events.rs` → `src/library.rs#fn check(` → `src/volume.rs#fn resolve_root_path` | `volume_remount` |
| `db` | Пути данных, SQLite, миграции | `src/config.rs#fn resolve(` → `src/db/mod.rs#fn open(` → `src/db/mod.rs#fn migrate` | `schema_migration` |
| `startup` | Сохранённый каталог, фоновая проверка | `src/library.rs#fn start(` → `src/library.rs#fn show_cache` → `src/db/queue.rs#fn snapshot_ready` | `restart_shows_catalog` |
| `scan` | Обход, расширения, ссылки, исключения | `src/scanner/mod.rs#fn scan(` → `src/scanner/exclusions.rs#fn skip_dir` → `src/db/videos.rs#fn publish(` | `scanner_` |
| `index` | Индексация, загрузка, пауза, очередь | `src/ui/index_status.slint#component ScanCenter` → `src/library.rs#Request::Toggle =>` → `src/scanner/worker.rs#fn set_pause` → `src/db/queue.rs#fn set_user_paused` | `worker_pause_persists` |
| `thumb` | Превью JPEG, FFmpeg, таймаут | `src/scanner/worker.rs#fn process(` → `src/scanner/media_tools.rs#fn extract(` → `src/scanner/media_tools.rs#fn run_capped` → `src/db/queue.rs#fn finish_job` | `real_media_short_long` |
| `feed` | Лента, карточки, кэш превью, виртуализация | `src/ui/feed.slint#component Feed` → `src/cards.rs#fn row_data` → `src/library.rs#Request::Page(view` → `src/db/videos.rs#fn query_feed_page` | `model_is_lazy` |
| `highlight` | Анимация карточки и цвет фона при наведении | `src/cards.rs#fn preview(` → `src/cards.rs#fn first_frame(` → `src/cards/palette.rs#fn sample<` → `src/ui/feed.slint#component CardHighlight` → `src/ui/following.slint#highlight := CardHighlight` → `src/main.rs#fn check_card_highlight` | `card_palette_` |
| `search` | Поиск по названию, задержка ввода, LIKE | `src/ui/app.slint#search-box :=` → `src/ui/app.slint#search-delay :=` → `src/main.rs#window.on_query` → `src/db/videos.rs#fn pattern(` → `src/db/videos.rs#fn query_feed_page` | `sparse_search_hint` |
| `sort` | Сортировка по названию, дате и длительности | `src/ui/app.slint#<SortOrder> sort-order:` → `src/main.rs#window.on_query` → `src/library.rs#fn load_view` → `src/db/videos.rs#fn title_key` → `src/db/videos.rs#fn query_feed_page` | `series_sort` |
| `duration` | Порядок карточек по длительности при индексации | `src/db/videos.rs#fn prepare_sorting` → `src/db/videos.rs#fn query_feed_page` → `src/cards.rs#fn schedule_reorder` → `src/library.rs#Request::Reorder(view, starts)` → `src/db/videos.rs#fn reordered_pages` → `src/cards.rs#fn reorder(` | `duration_sort` |
| `folders` | Папки, хлебные крошки | `src/ui/folders.slint#component Breadcrumbs` → `src/library.rs#fn load_view` → `src/db/videos.rs#fn child_folders` | `feed_pagination_and_folders` |
| `folder-actions` | Меню папки, выбор места создания, перенос дерева и корзина | `src/ui/folders.slint#component FolderTile` → `src/ui/feed.slint#callback folder-more` → `src/ui/app.slint#function open-action` → `src/ui/file_actions.slint#component FileDialog` → `src/library/manage.rs#fn destinations` → `src/scanner/files.rs#fn creation_parent` → `src/scanner/files.rs#fn folder_token` → `src/db/videos.rs#fn relocate_folder` → `src/scanner/files/native.rs` | `folder_commands_` |
| `hover` | Воспроизведение и перемотка в карточке, передача позиции плееру | `src/ui/feed.slint#component VideoTile` → `src/main.rs#window.on_hover_video` → `src/library.rs#let handoff = match` → `src/hover.rs#fn open(` → `src/player/mod.rs#fn new_card_preview` | `hover_` |
| `hover-tracks` | Звук и субтитры в превью | `src/ui/feed.slint#component PreviewButton` → `src/main.rs#window.on_hover_toggle` → `src/library.rs#Some(Request::HoverToggle` → `src/hover.rs#fn toggle(` → `src/player/audio_tests.rs#fn card_preview_only` | `hover_tracks_start_off` |
| `preview-settings` | Настройки превью, автозапуск и история карточек | `src/ui/app.slint#PreviewSettingsPanel {` → `src/ui/preview_settings.slint#component PreviewSettingsPanel` → `src/library.rs#fn publish_preview_settings` → `src/db/playback.rs#fn preview_settings(` | `hover_settings_persist` |
| `play` | Плеер, открытие, остановка | `src/ui/player_view.slint#component PlayerView` → `src/library.rs#fn dispatch` → `src/playback.rs#fn open(` → `src/player/mod.rs#fn open_file` | `libvlc_stop_and_reopen` |
| `warmup` | Подготовка модулей LibVLC к первому воспроизведению на macOS | `src/library.rs#player::prepare_playback()` → `src/player/vlc_ffi.rs#fn prepare_playback(` → `src/player/vlc_ffi.rs#fn visit_playback_plugins` → `src/player/vlc_ffi.rs#fn prepare_plugin(` | `playback_warmup` |
| `frame` | Кадр, размер, размытие, LibVLC | `src/player/vlc_ffi.rs#struct Api` → `src/player/frames.rs#struct Surface` → `src/playback.rs#fn tick(` → `src/backdrop.rs#fn blurred` → `src/ui/player_view.slint#canvas :=` | `background_softens_edges` |
| `window` | Полный экран, мини-плеер, PiP, заголовок | `src/ui/player_view.slint#Exit full screen and close video` → `src/library.rs#fn leave_player` → `src/ui/app.slint#function set-video-fullscreen` → `src/surfaces.rs#struct Fullscreen` → `src/ui/mini_player.slint#component MiniWindow` → `src/ui/window_controls.slint#component WindowControls` → `src/main.rs#with_titlebar_transparent` | `library_controls_and_video_layout` |
| `keys` | Горячие клавиши, раскладка | `src/ui/player_keys.slint#key-pressed` → `src/surfaces.rs#fn bind(` → `src/playback.rs#fn command` | `library_controls_and_video_layout` |
| `speed` | Скорость, настройки | `src/ui/player_controls.slint#global Speeds` → `src/ui/player_menu.slint#component PlayerMenu` → `src/player/mod.rs#fn set_rate` | `libvlc_local_video` |
| `audio` | Звук, громкость, дорожки | `src/ui/player_controls.slint#component VolumeButton` → `src/playback.rs#fn command` → `src/player/mod.rs#fn set_audio_track` → `src/player/audio_tests.rs#fn decodes_two` | `decodes_two_distinct` |
| `effects` | Выравнивание громкости и усиление голоса | `src/ui/player_menu.slint#label: @tr("Voice boost")` → `src/playback.rs#fn configure(` → `src/player/mod.rs#fn set_audio_effects` → `src/player/vlc_ffi.rs#fn compress(` | `audio_effects` |
| `sleep` | Таймер сна и блокировка автоперехода | `src/ui/player_menu.slint#label: @tr("Sleep timer")` → `src/playback.rs#fn timer_wait` → `src/library.rs#rx.recv_timeout(wait)` | `sleep_timer` |
| `notes` | Заметки с таймкодами, редактирование и переход | `src/ui/notes.slint#component NotesPanel` → `src/playback/notes.rs#fn note(` → `src/db/notes.rs#fn notes(` | `timed_notes` |
| `share` | Поделиться локальным файлом из карточки или плеера | `src/ui/feed.slint#dots := TouchArea` → `src/ui/file_actions.slint#component CardMenu` → `src/share/mod.rs#fn bind_catalog(` → `src/ui/player_view.slint#tools := TouchArea` → `src/share/mod.rs#fn request(` → `src/share/macos.rs#fn show(` → `src/share/windows.rs#fn present(` | `share_revalidates` |
| `seek` | Перемотка, главы, превью на шкале | `src/ui/player_controls.slint#component SeekBar` → `src/timeline.rs#fn remember` → `src/player/mod.rs#fn seek_ms` | `seek_preview_is_bounded` |
| `scrub` | Точная перемотка, жест вверх, лента кадров | `src/ui/player_view.slint#refine(s) =>` → `src/ui/precise_seek.slint#component PreciseSeek` → `src/timeline/sampling.rs#fn sample_batch` → `src/playback.rs#PlayerAction::BeginScrub =>` → `src/main.rs#fn check_precise_seek` | `precise_seek` |
| `end` | Конец видео, повтор, автопереход | `src/ui/end_actions.slint#component EndActions` → `src/playback.rs#fn command` → `src/playback.rs#fn tick(` → `src/db/playback.rs#fn neighbor` | `replay_reopens` |
| `next` | Следующие видео, каталог поверх плеера | `src/ui/player_view.slint#function set-catalog` → `src/ui/following.slint#component FollowingPanel` → `src/cards.rs#fn following(` → `src/library.rs#Request::FollowingPage` → `src/db/videos.rs#fn following_page` → `src/playback.rs#fn choose_following` | `following_` |
| `history` | Недавние, продолжить просмотр, позиция | `src/playback.rs#fn save(` → `src/db/playback.rs#fn save_position` → `src/db/videos.rs#fn query_feed_page` | `continue_feed` |
| `subs` | Субтитры, текстовые дорожки, SRT | `src/player/mod.rs#fn set_subtitle_track` → `src/scanner/subtitles.rs#fn read(` → `src/scanner/media_tools.rs#fn subtitle_packets` | `text_tracks_probe` |
| `translate` | Перевод субтитров, Яндекс | `src/ui/translation.slint#component TranslationPanel` → `src/translation/mod.rs#fn handle(` → `src/translation/yandex.rs#fn translate(` → `src/updates/winhttp.rs#fn translate(` | `only_selected_cue_text` |
| `update` | Обновление, версия GitHub, скачивание | `src/ui/preview_settings.slint#callback updates()` → `src/ui/updates.slint#component UpdatePanel` → `src/updates.rs#fn compare(` → `src/updates/transport.rs#fn download` → `src/updates/package.rs#fn receive(` | `only_a_complete_matching_asset` |
| `install` | Проверка ZIP, установка, откат | `src/updates/package.rs#fn verify(` → `src/updates/install.rs#fn activate(` → `src/updates/install/windows.rs#fn install(` | `checks_frame_package` |
| `build` | Сборка, версии, CI, релиз | `Cargo.toml#[package]` → `assets/Info.plist#CFBundleVersion` → `assets/Frame.rc#FILEVERSION` → `build.rs#slint_build::compile` → `.github/workflows/build.yml` → `scripts/package.zsh` → `scripts/vlc_cache.rs` | `packaged_versions_match_cargo` |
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
