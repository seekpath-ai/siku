//! At-rest storage for local E2EE secrets.
//!
//! Windows keeps the existing DPAPI protection. macOS and Linux use the
//! platform credential store through the `keyring` crate, so a device private
//! key or an unconfirmed recovery code is never written to the settings table
//! in clear text. Existing `dpapi:`/`plain:` values remain readable and are
//! migrated on first use; a failed migration leaves the old value in place.

use base64::Engine as _;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const KEYCHAIN_SERVICE: &str = "com.siku.reader.e2ee";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    DeviceSecret,
    PendingRecoveryCode,
    RotationDeviceSecret,
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
impl SecretKind {
    fn label(self) -> &'static str {
        match self {
            Self::DeviceSecret => "device_secret",
            Self::PendingRecoveryCode => "pending_recovery_code",
            Self::RotationDeviceSecret => "rotation_device_secret",
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keychain_account(kind: SecretKind, owner: &str) -> String {
    format!("{}:{}", kind.label(), owner)
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn keychain_marker(kind: SecretKind, owner: &str) -> String {
    format!("keychain:v1:{}:{}", kind.label(), owner)
}

fn parse_marker(raw: &str) -> Option<(SecretKind, &str)> {
    let mut parts = raw.splitn(4, ':');
    if parts.next()? != "keychain" || parts.next()? != "v1" {
        return None;
    }
    let kind = match parts.next()? {
        "device_secret" => SecretKind::DeviceSecret,
        "pending_recovery_code" => SecretKind::PendingRecoveryCode,
        "rotation_device_secret" => SecretKind::RotationDeviceSecret,
        _ => return None,
    };
    let owner = parts.next()?;
    if owner.is_empty() {
        return None;
    }
    Some((kind, owner))
}

fn legacy_payload(raw: &str) -> &str {
    raw.split_once(':')
        .filter(|(prefix, _)| *prefix == "plain" || *prefix == "dpapi")
        .map(|(_, rest)| rest)
        .unwrap_or(raw)
}

fn legacy_decode(raw: &str) -> Result<Vec<u8>, String> {
    if raw.starts_with("dpapi:") {
        #[cfg(target_os = "windows")]
        {
            return dpapi_decode(raw);
        }
        #[cfg(not(target_os = "windows"))]
        {
            return Err("当前平台无法读取 Windows DPAPI 数据".to_string());
        }
    }
    base64::engine::general_purpose::STANDARD
        .decode(legacy_payload(raw).as_bytes())
        .map_err(|_| "本机密钥格式错误".to_string())
}

#[cfg(target_os = "windows")]
fn encode_platform(_owner: &str, _kind: SecretKind, plaintext: &[u8]) -> Result<String, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: plaintext.len() as u32,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            windows::core::PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|e| format!("DPAPI protect failed: {e}"))?;
    }
    let out = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
    }
    Ok(format!(
        "dpapi:{}",
        base64::engine::general_purpose::STANDARD.encode(out)
    ))
}

#[cfg(target_os = "windows")]
fn dpapi_decode(raw: &str) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(legacy_payload(raw).as_bytes())
        .map_err(|_| "本机密钥格式错误".to_string())?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: ciphertext.len() as u32,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|e| format!("DPAPI unprotect failed: {e}"))?;
    }
    let out =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut core::ffi::c_void)));
    }
    Ok(out)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keychain_entry(kind: SecretKind, owner: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYCHAIN_SERVICE, &keychain_account(kind, owner))
        .map_err(|e| format!("系统密钥链不可用: {e}"))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keychain_get(kind: SecretKind, owner: &str) -> Result<Vec<u8>, String> {
    let entry = keychain_entry(kind, owner)?;
    let encoded = entry
        .get_password()
        .map_err(|e| format!("读取系统密钥链失败: {e}"))?;
    base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .map_err(|_| "系统密钥链中的密钥格式错误".to_string())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keychain_delete(kind: SecretKind, owner: &str) {
    let Ok(entry) = keychain_entry(kind, owner) else {
        return;
    };
    match entry.delete_credential() {
        Ok(()) => {}
        Err(keyring::Error::NoEntry) => {}
        Err(error) => tracing::warn!(%error, "删除系统密钥链条目失败"),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn insecure_fallback_allowed() -> bool {
    std::env::var("SIKU_ALLOW_INSECURE_LOCAL_KEYS")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn encode_platform(owner: &str, kind: SecretKind, plaintext: &[u8]) -> Result<String, String> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(plaintext);
    let result = keychain_entry(kind, owner).and_then(|entry| {
        entry
            .set_password(&encoded)
            .map_err(|e| format!("写入系统密钥链失败: {e}"))
    });
    match result {
        Ok(()) => Ok(keychain_marker(kind, owner)),
        Err(error) if insecure_fallback_allowed() => {
            tracing::warn!(%error, "系统密钥链不可用，按 SIKU_ALLOW_INSECURE_LOCAL_KEYS 使用明文本地密钥");
            Ok(format!("plain:{encoded}"))
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn encode_platform(_owner: &str, _kind: SecretKind, plaintext: &[u8]) -> Result<String, String> {
    Ok(format!(
        "plain:{}",
        base64::engine::general_purpose::STANDARD.encode(plaintext)
    ))
}

pub fn encode(owner: &str, kind: SecretKind, plaintext: &[u8]) -> Result<String, String> {
    encode_platform(owner, kind, plaintext)
}

pub fn decode(raw: &str) -> Result<Vec<u8>, String> {
    if let Some((kind, owner)) = parse_marker(raw) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        return keychain_get(kind, owner);
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (kind, owner);
            return Err("当前平台不支持系统密钥链引用".to_string());
        }
    }
    legacy_decode(raw)
}

/// True when a stored value is in a legacy format for the current platform.
/// Callers may replace it after a successful re-encode; a failure must leave
/// the old value intact so existing E2EE accounts do not lose access.
pub fn needs_migration(raw: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        !raw.starts_with("dpapi:")
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        !raw.starts_with("keychain:")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = raw;
        false
    }
}

pub fn delete_owner(owner: &str) {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    for kind in [
        SecretKind::DeviceSecret,
        SecretKind::PendingRecoveryCode,
        SecretKind::RotationDeviceSecret,
    ] {
        keychain_delete(kind, owner);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = owner;
    }
}

/// Delete the keychain item referenced by a stored marker. Legacy
/// `dpapi:`/`plain:` values have no keychain entry and are left to the settings
/// table cleanup.
pub fn delete_reference(raw: &str) {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some((kind, owner)) = parse_marker(raw) {
        keychain_delete(kind, owner);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = raw;
    }
}

/// Human-readable backend for status/diagnostic UI.
pub fn backend_name() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "dpapi"
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        "keychain"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        "plain"
    }
}

/// Whether the current platform credential store is usable. Windows DPAPI is
/// always available to a logged-in Windows user; macOS/Linux may lack an
/// unlocked Secret Service.
pub fn backend_available() -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        match keyring::Entry::store_status() {
            Ok(()) => Ok(()),
            Err(error) if insecure_fallback_allowed() => {
                tracing::warn!(%error, "系统密钥链不可用，按 SIKU_ALLOW_INSECURE_LOCAL_KEYS 继续");
                Ok(())
            }
            Err(error) => Err(format!("系统密钥链不可用: {error}")),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_roundtrip() {
        let owner = "user-123";
        let marker = keychain_marker(SecretKind::DeviceSecret, owner);
        assert_eq!(
            parse_marker(&marker),
            Some((SecretKind::DeviceSecret, owner))
        );
        let marker = keychain_marker(SecretKind::PendingRecoveryCode, owner);
        assert_eq!(
            parse_marker(&marker),
            Some((SecretKind::PendingRecoveryCode, owner))
        );
        let marker = keychain_marker(SecretKind::RotationDeviceSecret, owner);
        assert_eq!(
            parse_marker(&marker),
            Some((SecretKind::RotationDeviceSecret, owner))
        );
    }

    #[test]
    fn legacy_plain_decodes() {
        let raw = format!(
            "plain:{}",
            base64::engine::general_purpose::STANDARD.encode(b"legacy")
        );
        assert_eq!(legacy_decode(&raw).unwrap(), b"legacy");
    }
    #[cfg(target_os = "windows")]
    #[test]
    fn dpapi_roundtrip_returns_original_plaintext() {
        let raw = encode(
            "owner",
            SecretKind::PendingRecoveryCode,
            b"recovery-code-plaintext",
        )
        .unwrap();
        assert!(raw.starts_with("dpapi:"));
        assert_eq!(decode(&raw).unwrap(), b"recovery-code-plaintext");
    }

}
