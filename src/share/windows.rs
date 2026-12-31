//! WinRT share UI associated with Frame's own HWND. No shell command, file
//! association or app chosen on the user's behalf.
use local_video_library::locale::tr;
use slint::winit_030::winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use std::{cell::RefCell, path::PathBuf, sync::Mutex};
use windows::{
    ApplicationModel::DataTransfer::{DataRequestedEventArgs, DataTransferManager},
    Foundation::TypedEventHandler,
    Storage::{IStorageItem, StorageFile},
    Win32::{
        Foundation::HWND,
        System::WinRT::{
            RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED, RO_INIT_TYPE, RoInitialize,
            RoUninitialize,
        },
        UI::Shell::IDataTransferManagerInterop,
    },
    core::{AgileReference, HSTRING, Interface, Result, factory},
};
use windows_collections::IIterable;

pub type File = AgileReference<StorageFile>;

struct Apartment;
impl Apartment {
    fn new(mode: RO_INIT_TYPE) -> Result<Self> {
        unsafe { RoInitialize(mode)? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // Each successful initialization is balanced on its owning thread.
        unsafe { RoUninitialize() };
    }
}

struct Registration {
    manager: DataTransferManager,
    token: i64,
    _apartment: Apartment,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.manager.RemoveDataRequested(self.token);
    }
}

thread_local! {
    static REGISTRATION: RefCell<Option<Registration>> = const { RefCell::new(None) };
}

pub fn prepare(path: PathBuf) -> Option<AgileReference<StorageFile>> {
    let _worker = Apartment::new(RO_INIT_MULTITHREADED).ok()?;
    // StorageFile expects a DOS path. Preserve the full UTF-16 file name.
    let name = path.to_str()?;
    let dos = name.strip_prefix(r"\\?\").unwrap_or(name);
    let load = |name: &str| StorageFile::GetFileFromPathAsync(&HSTRING::from(name))?.join();
    let file = load(dos).or_else(|_| load(name)).ok()?;
    if std::fs::canonicalize(PathBuf::from(file.Path().ok()?.to_os_string())).ok()? != path {
        return None;
    }
    AgileReference::new(&file).ok()
}

// WinRT anchors the picker to an HWND, not to an individual button.
pub fn show(
    window: &Window,
    file: AgileReference<StorageFile>,
    selection: super::Selection,
    _card: Option<(f32, f32)>,
) -> bool {
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return false;
    };
    present(HWND(raw.hwnd.get() as *mut _), file, selection).is_ok()
}

fn present(
    hwnd: HWND,
    file: AgileReference<StorageFile>,
    selection: super::Selection,
) -> Result<()> {
    let apartment = Apartment::new(RO_INIT_SINGLETHREADED)?;
    REGISTRATION.with(|current| {
        current.take();
    });
    let interop = factory::<DataTransferManager, IDataTransferManagerInterop>()?;
    // SAFETY: hwnd belongs to this thread and remains alive throughout the
    // synchronous presentation. The registration owns the asynchronous handler.
    let manager: DataTransferManager = unsafe { interop.GetForWindow(hwnd)? };
    let once = Mutex::new(Some((file, selection)));
    let handler =
        TypedEventHandler::<DataTransferManager, DataRequestedEventArgs>::new(move |_, args| {
            let request = args.ok()?.Request()?;
            let Some((reference, selection)) =
                once.lock().unwrap_or_else(|e| e.into_inner()).take()
            else {
                return Ok(());
            };
            // DataRequested can arrive well after the worker prepared the StorageFile.
            // Fail closed rather than hand Windows a replacement at the same name.
            if selection.check().is_err() {
                request.FailWithDisplayText(&HSTRING::from(tr(
                    "Файл изменился или недоступен. Выберите видео заново.",
                    "The file changed or is unavailable. Select the video again.",
                )))?;
                return Ok(());
            }
            let populate = || -> Result<()> {
                let video = reference.resolve()?;
                let files = IIterable::<IStorageItem>::from(vec![Some(video.cast()?)]);
                let data = request.Data()?;
                data.Properties()?.SetTitle(&video.Name()?)?;
                if selection.check().is_err() {
                    return request.FailWithDisplayText(&HSTRING::from(tr(
                        "Файл изменился или недоступен. Выберите видео заново.",
                        "The file changed or is unavailable. Select the video again.",
                    )));
                }
                data.SetStorageItems(&files, true)
            };
            if populate().is_err() {
                request.FailWithDisplayText(&HSTRING::from(tr(
                    "Не удалось открыть файл видео",
                    "Couldn’t open the video file",
                )))?;
            }
            Ok(())
        });
    let token = manager.DataRequested(&handler)?;
    let guard = Registration {
        manager,
        token,
        _apartment: apartment,
    };
    unsafe { interop.ShowShareUIForWindow(hwnd)? };
    REGISTRATION.with(|current| {
        current.replace(Some(guard));
    });
    Ok(())
}
