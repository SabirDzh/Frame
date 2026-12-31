//! Persist a single opt-in Disk token in the current user's OS credential store.
//! Neither secrets nor a plaintext fallback are written to Frame's files.
use super::{Result, disk};
use local_video_library::locale::tr;

const SERVICE: &str = "local.localvideolibrary.app.vot.disk";
const EXISTS: i32 = 0;
const READ: i32 = 1;
const WRITE: i32 = 2;
const DELETE: i32 = 3;

fn failed() -> &'static str {
    tr(
        "Недоступно системное хранилище паролей. Проверьте доступ.",
        "Cannot access the system credential store. Check permissions.",
    )
}
#[cfg(target_os = "macos")]
fn access(service: &str, operation: i32, data: &mut [u8]) -> Result<usize> {
    use std::ffi::{CString, c_char};
    unsafe extern "C" {
        fn frame_disk_credential(
            operation: i32,
            service: *const c_char,
            bytes: *mut u8,
            count: usize,
        ) -> i32;
    }
    let name = CString::new(service).map_err(|_| failed())?;
    // SAFETY: the synchronous bridge respects the supplied byte count.
    let len =
        unsafe { frame_disk_credential(operation, name.as_ptr(), data.as_mut_ptr(), data.len()) };
    usize::try_from(len).map_err(|_| failed())
}
#[cfg(windows)]
fn access(service: &str, operation: i32, data: &mut [u8]) -> Result<usize> {
    use windows_sys::Win32::{
        Foundation::{ERROR_NOT_FOUND, GetLastError},
        Security::Credentials::*,
    };
    let mut name = service.encode_utf16().chain([0]).collect::<Vec<_>>();
    // SAFETY: all buffers live until return. CredReadW output is released once.
    unsafe {
        let ok = if operation == WRITE {
            let record = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: name.as_mut_ptr(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                CredentialBlobSize: data.len() as u32,
                CredentialBlob: data.as_mut_ptr(),
                ..Default::default()
            };
            CredWriteW(&record, 0)
        } else if operation == DELETE {
            CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0)
        } else {
            let mut raw = std::ptr::null_mut();
            let ok = CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw);
            if ok != 0 {
                let len = (*raw).CredentialBlobSize as usize;
                let result = if operation == EXISTS {
                    Ok(1)
                } else if len == 0 || len > data.len() || (*raw).CredentialBlob.is_null() {
                    Err(failed())
                } else {
                    std::ptr::copy_nonoverlapping((*raw).CredentialBlob, data.as_mut_ptr(), len);
                    Ok(len)
                };
                CredFree(raw.cast());
                return result;
            }
            ok
        };
        if ok != 0 {
            Ok(1)
        } else if operation != WRITE && GetLastError() == ERROR_NOT_FOUND {
            Ok(0)
        } else {
            Err(failed())
        }
    }
}
pub fn exists() -> Result<bool> {
    access(SERVICE, EXISTS, &mut []).map(|n| n > 0)
}
pub fn forget() -> Result<()> {
    access(SERVICE, DELETE, &mut []).map(|_| ())
}
pub fn load() -> Result<Option<String>> {
    let mut bytes = [0u8; 512];
    let len = access(SERVICE, READ, &mut bytes)?;
    let result = if len == 0 {
        Ok(None)
    } else {
        std::str::from_utf8(&bytes[..len])
            .ok()
            .filter(|s| disk::valid_token(s))
            .map(|s| Some(s.to_owned()))
            .ok_or_else(failed)
    };
    bytes.fill(0);
    result
}
pub fn save(auth: &str) -> Result<()> {
    if !disk::valid_token(auth) {
        return Err(disk::invalid_token());
    }
    let mut bytes = auth.as_bytes().to_owned();
    let result = access(SERVICE, WRITE, &mut bytes);
    bytes.fill(0);
    result.map(|_| ())
}
pub fn reject(auth: &str) -> Result<()> {
    if load()?.as_deref() == Some(auth) {
        forget()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vot_token_store_round_trip_only_for_temporary_service() {
        if std::env::var_os("LVL_TEST_KEYCHAIN").is_none() {
            return;
        }
        let service = format!("{SERVICE}.test.{}", std::process::id());
        assert_eq!(access(&service, EXISTS, &mut []), Ok(0));
        let mut mock = *b"synthetic-token";
        access(&service, WRITE, &mut mock).unwrap();
        let mut read = [0; 512];
        let result = access(&service, READ, &mut read);
        let exists = access(&service, EXISTS, &mut []);
        access(&service, DELETE, &mut []).unwrap();
        assert_eq!(exists, Ok(1));
        assert_eq!(result, Ok(mock.len()));
        assert_eq!(mock, read[..mock.len()]);
        assert_eq!(access(&service, EXISTS, &mut []), Ok(0));
    }
}
