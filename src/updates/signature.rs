//! A fixed manifest binds the version AND platform to the archive.
//! The trust anchor is compiled into Frame. Never accept keys from the server.
use super::{Asset, asset_name, transport};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
const SIZE: usize = 384;

pub(super) fn signature_id(body: &str) -> Option<u64> {
    let db = Connection::open_in_memory().ok()?;
    let id: i64 = db
        .query_row(
            "SELECT json_extract(value,'$.id') FROM json_each(?1,'$.assets')
         WHERE json_extract(value,'$.name')=?2
         GROUP BY json_extract(value,'$.name') HAVING count(*)=1
           AND json_type(value,'$.id')='integer' AND json_extract(value,'$.id')>0
           AND json_extract(value,'$.state')='uploaded'
           AND json_type(value,'$.size')='integer' AND json_extract(value,'$.size')=?3",
            rusqlite::params![body, format!("{}.sig", asset_name()), SIZE as i64],
            |r| r.get(0),
        )
        .ok()?;
    u64::try_from(id).ok()
}

pub(super) fn authenticate(asset: &Asset, body: &str, cancel: &transport::DownloadCancel) -> bool {
    let Some(id) = signature_id(body) else {
        return false;
    };
    if id == asset.id {
        return false;
    }
    let mut data = Vec::with_capacity(SIZE);
    let path = format!("/repos/SabirDzh/Frame/releases/assets/{id}");
    let result = transport::github_binary(&path, SIZE, cancel, &mut |part| {
        if part.len() > SIZE - data.len() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        data.extend_from_slice(part);
        Ok(())
    });
    result.is_ok() && verified(asset_name(), asset, &data)
}

fn verified(name: &str, asset: &Asset, sig: &[u8]) -> bool {
    use std::fmt::Write;
    let Ok(sig) = <&[u8; SIZE]>::try_from(sig) else {
        return false;
    };
    let mut manifest = format!(
        "FRAME-UPDATE-V1\n{name}\n{}\n{}\n",
        asset.version, asset.size
    );
    for b in asset.sha256 {
        write!(manifest, "{b:02x}").unwrap();
    }
    manifest.push('\n');
    let key = decode::<398>(include_str!("../../assets/update-key.hex"));
    native(&key, &Sha256::digest(manifest).into(), sig)
}

fn decode<const N: usize>(text: &str) -> [u8; N] {
    let hex = text.lines().collect::<String>();
    assert_eq!(hex.len(), N * 2);
    std::array::from_fn(|i| {
        u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("fixed signing key")
    })
}

#[cfg(target_os = "macos")]
fn native(key: &[u8; 398], digest: &[u8; 32], sig: &[u8; SIZE]) -> bool {
    unsafe extern "C" {
        fn frame_verify_update(key: *const u8, digest: *const u8, sig: *const u8) -> bool;
    }
    // SAFETY: the three buffers have the exact sizes used by the synchronous bridge.
    unsafe { frame_verify_update(key.as_ptr(), digest.as_ptr(), sig.as_ptr()) }
}

#[cfg(windows)]
fn native(key: &[u8; 398], digest: &[u8; 32], sig: &[u8; SIZE]) -> bool {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Security::Cryptography::*;
    // Fixed PKCS#1 DER: positive 3072-bit modulus and exponent 65537.
    if key[..9] != [0x30, 0x82, 1, 0x8a, 2, 0x82, 1, 0x81, 0] || key[393..] != [2, 3, 1, 0, 1] {
        return false;
    }
    let mut blob = Vec::new();
    for field in [BCRYPT_RSAPUBLIC_MAGIC, 3072, 3, 384, 0, 0] {
        blob.extend(field.to_le_bytes());
    }
    blob.extend(&key[395..]);
    blob.extend(&key[9..393]);
    let padding = BCRYPT_PKCS1_PADDING_INFO {
        pszAlgId: BCRYPT_SHA256_ALGORITHM,
    };
    let mut alg = null_mut();
    let mut public = null_mut();
    // SAFETY: CNG copies the public blob. All input slices live through
    // verification, and each acquired handle is released exactly once.
    unsafe {
        if BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_RSA_ALGORITHM, null(), 0) != 0 {
            return false;
        }
        let imported = BCryptImportKeyPair(
            alg,
            null_mut(),
            BCRYPT_RSAPUBLIC_BLOB,
            &mut public,
            blob.as_ptr(),
            blob.len() as u32,
            0,
        ) == 0;
        let ok = imported
            && BCryptVerifySignature(
                public,
                (&raw const padding).cast(),
                digest.as_ptr(),
                32,
                sig.as_ptr(),
                SIZE as u32,
                BCRYPT_PAD_PKCS1,
            ) == 0;
        if imported {
            BCryptDestroyKey(public);
        }
        BCryptCloseAlgorithmProvider(alg, 0);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publisher_signature_binds_platform_version_size_and_hash() {
        let name = "Frame-macOS-arm64.zip";
        let mut a = Asset {
            id: 1,
            size: 13,
            version: "0.0.0".into(),
            sha256: Sha256::digest(b"Frame fixture").into(),
        };
        let mut sig = decode::<SIZE>(include_str!("../../tests/fixtures/update-signature.hex"));
        assert!(verified(name, &a, &sig));
        assert!(!verified("Frame-Windows-x64.zip", &a, &sig));
        assert!(!verified(name, &a, &sig[..383]));
        a.version = "9.9.9".into();
        assert!(!verified(name, &a, &sig));
        a.version = "0.0.0".into();
        a.size += 1;
        assert!(!verified(name, &a, &sig));
        a.size -= 1;
        a.sha256[0] ^= 1;
        assert!(!verified(name, &a, &sig));
        a.sha256[0] ^= 1;
        sig[0] ^= 1;
        assert!(!verified(name, &a, &sig));
    }
    #[test]
    fn publisher_signature_requires_unique_uploaded_asset() {
        let item = format!(
            r#"{{"name":"{}.sig","id":13,"size":384,"state":"uploaded"}}"#,
            asset_name()
        );
        let id = |s: &str| signature_id(&format!(r#"{{"assets":[{s}]}}"#));
        assert_eq!(id(&item), Some(13));
        for bad in [
            String::new(),
            format!("{item},{item}"),
            item.replace("384", "383"),
            item.replace("uploaded", "open"),
            item.replace(".sig", ".bin"),
        ] {
            assert_eq!(id(&bad), None);
        }
    }
}
