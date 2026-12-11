//! Windows の仮想デスクトップの一覧を、Explorer が保存するレジストリから読む。
//!
//! 仮想デスクトップの COM API は非公開で、Windows の版ごとに変わる。一覧と現在の
//! デスクトップは Explorer が HKCU に書く値で分かるので、それを読む。

use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW,
    RegOpenCurrentUser,
};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::core::{HSTRING, PCWSTR};

use super::process::Handle;
use crate::rfb::VirtualDesktops;

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops";

/// 画面を持つ利用者のレジストリ (HKCU) を開いたまま持つ。
pub struct DesktopList {
    root: Option<UserRoot>,
    session: u32,
}

struct UserRoot(HKEY);

impl Drop for UserRoot {
    fn drop(&mut self) {
        if self.0 != HKEY_CURRENT_USER {
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

// HKEY は読み取りにしか使わず、どのスレッドから閉じてもよい。
unsafe impl Send for UserRoot {}

impl Default for DesktopList {
    fn default() -> Self {
        let mut session = 0;
        let _ = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
        Self {
            root: None,
            session,
        }
    }
}

impl DesktopList {
    pub fn read(&mut self) -> Option<VirtualDesktops> {
        let root = self
            .root
            .get_or_insert_with(|| UserRoot(user_root(self.session)))
            .0;
        read_list(root, self.session)
    }
}

/// サービス (--uac) のワーカーは SYSTEM で動くため、HKCU は SYSTEM のものになる。
/// セッションの利用者になりすまして、その利用者の HKCU を開く。
fn user_root(session: u32) -> HKEY {
    let mut token = HANDLE::default();
    if unsafe { WTSQueryUserToken(session, &mut token) }.is_err() {
        // 利用者として動いている。
        return HKEY_CURRENT_USER;
    }
    let token = Handle(token);
    if unsafe { ImpersonateLoggedOnUser(token.0) }.is_err() {
        return HKEY_CURRENT_USER;
    }
    let mut key = HKEY::default();
    let opened = unsafe { RegOpenCurrentUser(KEY_READ.0, &mut key) };
    let _ = unsafe { RevertToSelf() };
    if opened == ERROR_SUCCESS {
        key
    } else {
        HKEY_CURRENT_USER
    }
}

fn read_list(root: HKEY, session: u32) -> Option<VirtualDesktops> {
    let ids = read_binary(root, KEY, "VirtualDesktopIDs").unwrap_or_default();
    // 一度も複数にしていなければ値がない。デスクトップは 1 つ。
    let ids: Vec<[u8; 16]> = ids
        .as_chunks::<16>()
        .0
        .iter()
        .copied()
        .take(crate::rfb::MAX_DESKTOPS)
        .collect();
    if ids.is_empty() {
        return Some(VirtualDesktops {
            names: vec![default_name(0)],
            current: Some(0),
        });
    }
    // Windows 11 は VirtualDesktops に、Windows 10 はセッションごとの SessionInfo に書く。
    let current = read_binary(root, KEY, "CurrentVirtualDesktop")
        .or_else(|| {
            read_binary(
                root,
                &format!(
                    r"Software\Microsoft\Windows\CurrentVersion\Explorer\SessionInfo\{session}\VirtualDesktops"
                ),
                "CurrentVirtualDesktop",
            )
        })
        .and_then(|current| ids.iter().position(|id| id[..] == current[..]));
    let names = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            read_string(root, &format!(r"{KEY}\Desktops\{}", guid_text(id)), "Name")
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| default_name(index))
        })
        .collect();
    Some(VirtualDesktops { names, current })
}

fn default_name(index: usize) -> String {
    format!("デスクトップ {}", index + 1)
}

/// レジストリのキー名の形 ({XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX})。GUID は先頭 3 つが
/// リトルエンディアンで保存されている。
fn guid_text(id: &[u8; 16]) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        u32::from_le_bytes([id[0], id[1], id[2], id[3]]),
        u16::from_le_bytes([id[4], id[5]]),
        u16::from_le_bytes([id[6], id[7]]),
        id[8],
        id[9],
        id[10],
        id[11],
        id[12],
        id[13],
        id[14],
        id[15]
    )
}

fn read_value(root: HKEY, key: &str, value: &str, kind: u32) -> Option<Vec<u8>> {
    let (key, value) = (HSTRING::from(key), HSTRING::from(value));
    let flags = windows::Win32::System::Registry::REG_ROUTINE_FLAGS(kind);
    let mut size = 0_u32;
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            None,
            None,
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || size > 64 * 1024 {
        return None;
    }
    let mut bytes = vec![0_u8; size as usize];
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            None,
            Some(bytes.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS).then(|| {
        bytes.truncate(size as usize);
        bytes
    })
}

fn read_binary(root: HKEY, key: &str, value: &str) -> Option<Vec<u8>> {
    read_value(root, key, value, RRF_RT_REG_BINARY.0)
}

fn read_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let bytes = read_value(root, key, value, RRF_RT_REG_SZ.0)?;
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&unit| unit != 0)
        .collect();
    Some(String::from_utf16_lossy(&wide))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_registry_guid() {
        let id = [
            0x3B, 0x23, 0x72, 0x75, 0xC8, 0x1B, 0xE6, 0x40, 0x88, 0xBF, 0x5A, 0x4B, 0x14, 0xC9,
            0x68, 0x3A,
        ];
        assert_eq!(guid_text(&id), "{7572233B-1BC8-40E6-88BF-5A4B14C9683A}");
    }

    /// この PC の一覧を読めること (内容は環境による)。
    #[test]
    fn reads_current_user() {
        let list = DesktopList::default().read().unwrap();
        assert!(!list.names.is_empty());
        eprintln!("{list:?}");
    }
}
