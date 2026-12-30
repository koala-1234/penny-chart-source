//! Electron `safeStorage` of the Rust host: one place every module encrypts / decrypts a stored secret.
//! Standard mode: Windows DPAPI (current user), the same raw blobs the sidecar's fake electron wrote.
//! Strong mode: `mods::vault` installs a hook (vault.cjs wrapped `safeStorage.encryptString/decryptString` the same way),
//! so a "PNV1" blob is opened with the vault's data key and new secrets are sealed with it.

/// Returns None when the vault does not take the call (standard mode / not a vault blob): DPAPI then handles it.
pub type EncHook = fn(&str) -> Option<Result<Vec<u8>, String>>;
pub type DecHook = fn(&[u8]) -> Option<Result<String, String>>;
static HOOK: std::sync::OnceLock<(EncHook, DecHook)> = std::sync::OnceLock::new();

pub fn set_hook(enc: EncHook, dec: DecHook) {
    let _ = HOOK.set((enc, dec));
}

/// `safeStorage.isEncryptionAvailable()`.
pub fn available() -> bool {
    cfg!(windows)
}

/// `safeStorage.encryptString(s)`.
pub fn encrypt_string(s: &str) -> Result<Vec<u8>, String> {
    if let Some((enc, _)) = HOOK.get() {
        if let Some(r) = enc(s) {
            return r;
        }
    }
    raw_encrypt(s)
}

/// `safeStorage.decryptString(b)`; Electron os_crypt data ('v10'/'v11') is refused like the sidecar did.
pub fn decrypt_string(b: &[u8]) -> Result<String, String> {
    if let Some((_, dec)) = HOOK.get() {
        if let Some(r) = dec(b) {
            return r;
        }
    }
    raw_decrypt(b)
}

/// The Windows protection without the vault (vault.cjs `origEnc`).
pub fn raw_encrypt(s: &str) -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        crate::win32::protect(s.as_bytes())
    }
    #[cfg(not(windows))]
    {
        let _ = s;
        Err("Encryption is not available".into())
    }
}

/// vault.cjs `origDec`.
pub fn raw_decrypt(b: &[u8]) -> Result<String, String> {
    if b.starts_with(b"v10") || b.starts_with(b"v11") {
        return Err("Electron os_crypt (v10) data cannot be decrypted by the Rust host yet".into());
    }
    #[cfg(windows)]
    {
        crate::win32::unprotect(b).map(|v| String::from_utf8_lossy(&v).into_owned())
    }
    #[cfg(not(windows))]
    {
        Err("DPAPI needs Windows".into())
    }
}

/// A Windows DPAPI blob as `raw_encrypt` writes it (DATA_BLOB header: version 1 + the DPAPI provider GUID).
pub fn is_raw_dpapi(b: &[u8]) -> bool {
    const HEAD: [u8; 20] = [1, 0, 0, 0, 0xd0, 0x8c, 0x9d, 0xdf, 0x01, 0x15, 0xd1, 0x11, 0x8c, 0x7a, 0x00, 0xc0, 0x4f, 0xc2, 0x97, 0xeb];
    b.len() > HEAD.len() + 16 && b[..HEAD.len()] == HEAD
}
