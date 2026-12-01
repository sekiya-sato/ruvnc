use crate::transfer::{FilePeer, with_separator};
use std::{ffi::OsString, io, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::Controls::{
            Dialogs::*, TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_CLOSE_BUTTON,
            TDF_ALLOW_DIALOG_CANCELLATION, TDF_POSITION_RELATIVE_TO_WINDOW, TaskDialogIndirect,
        },
    },
    core::{PCWSTR, PWSTR},
};

pub enum Transfer {
    Send { directory: String, local: PathBuf },
    Receive { remote: String, local: PathBuf },
}

impl Transfer {
    pub fn run(self, peer: &FilePeer) -> io::Result<()> {
        match self {
            Self::Send { directory, local } => peer.upload(&directory, &local),
            Self::Receive { remote, local } => peer.download(&remote, &local),
        }
    }
}

pub(super) fn choose(hwnd: HWND, peer: &FilePeer) -> io::Result<Option<Transfer>> {
    match dialog(
        hwnd,
        "ファイル転送",
        "転送方向を選択してください。",
        &[
            (100, "サーバーへ送信".into()),
            (101, "サーバーから受信".into()),
        ],
    )? {
        100 => {
            let Some(directory) = remote_path(hwnd, peer, true)? else {
                return Ok(None);
            };
            Ok(local_path(hwnd, None)?.map(|local| Transfer::Send { directory, local }))
        }
        101 => {
            let Some(remote) = remote_path(hwnd, peer, false)? else {
                return Ok(None);
            };
            let name = remote.rsplit('\\').next().unwrap_or_default();
            Ok(local_path(hwnd, Some(name))?.map(|local| Transfer::Receive { remote, local }))
        }
        _ => Ok(None),
    }
}

fn remote_path(hwnd: HWND, peer: &FilePeer, folder: bool) -> io::Result<Option<String>> {
    let mut trail = vec![String::new()];
    loop {
        let current = trail.last().unwrap();
        let entries = match peer.list(current) {
            Ok(entries) => entries,
            Err(error) if trail.len() > 1 => {
                dialog(hwnd, "フォルダーを開けません", &error.to_string(), &[])?;
                trail.pop();
                continue;
            }
            Err(error) => return Err(error),
        };
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|entry| !folder || entry.directory)
            .collect();
        let mut page = 0;
        const PAGE: usize = 8;
        let last = entries.len().saturating_sub(1) / PAGE;
        loop {
            let mut buttons = Vec::new();
            if folder && !current.is_empty() {
                buttons.push((100, "このフォルダーを使う".into()));
            }
            if !current.is_empty() {
                buttons.push((101, "上のフォルダー".into()));
            }
            if page > 0 {
                buttons.push((102, "前のページ".into()));
            }
            if page < last {
                buttons.push((103, "次のページ".into()));
            }
            for (index, entry) in entries.iter().skip(page * PAGE).take(PAGE).enumerate() {
                let label = if entry.directory {
                    format!("📁 {}", entry.name)
                } else {
                    format!("{}  ({} B)", entry.name, entry.size)
                };
                buttons.push((200 + index as i32, label));
            }
            let content = format!(
                "サーバー側   {}\nページ {} / {}",
                if current.is_empty() {
                    "ドライブ一覧"
                } else {
                    current.as_str()
                },
                page + 1,
                last + 1
            );
            match dialog(
                hwnd,
                if folder {
                    "送信先を選択"
                } else {
                    "受信するファイルを選択"
                },
                &content,
                &buttons,
            )? {
                100 => return Ok(Some(current.clone())),
                101 => {
                    trail.pop();
                    break;
                }
                102 => page -= 1,
                103 => page += 1,
                id if id >= 200 => {
                    let Some(entry) = entries.get(page * PAGE + (id - 200) as usize) else {
                        return Err(io::Error::other("invalid selection"));
                    };
                    let path = if current.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{}{}", with_separator(current), entry.name)
                    };
                    if !entry.directory {
                        return Ok(Some(path));
                    }
                    trail.push(path);
                    break;
                }
                _ => return Ok(None),
            }
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn dialog(hwnd: HWND, heading: &str, content: &str, choices: &[(i32, String)]) -> io::Result<i32> {
    command_dialog(hwnd, "ruVNC File", heading, content, choices)
}

pub(super) fn command_dialog(
    hwnd: HWND,
    title: &str,
    heading: &str,
    content: &str,
    choices: &[(i32, String)],
) -> io::Result<i32> {
    let title = wide(title);
    let heading = wide(heading);
    let content = wide(content);
    let labels: Vec<_> = choices.iter().map(|(_, label)| wide(label)).collect();
    let buttons: Vec<_> = choices
        .iter()
        .zip(&labels)
        .map(|((id, _), label)| TASKDIALOG_BUTTON {
            nButtonID: *id,
            pszButtonText: PCWSTR(label.as_ptr()),
        })
        .collect();
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: hwnd,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION
            | if hwnd.0.is_null() {
                Default::default()
            } else {
                TDF_POSITION_RELATIVE_TO_WINDOW
            }
            | windows::Win32::UI::Controls::TDF_USE_COMMAND_LINKS,
        dwCommonButtons: TDCBF_CLOSE_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszMainInstruction: PCWSTR(heading.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        pButtons: buttons.as_ptr(),
        cButtons: buttons.len() as u32,
        ..Default::default()
    };
    let mut selected = 0;
    unsafe { TaskDialogIndirect(&config, Some(&mut selected), None, None) }
        .map_err(io::Error::other)?;
    Ok(selected)
}

fn local_path(hwnd: HWND, save_name: Option<&str>) -> io::Result<Option<PathBuf>> {
    let mut filename = vec![0u16; 32_768];
    if let Some(name) = save_name {
        for (slot, unit) in filename.iter_mut().zip(name.encode_utf16()) {
            *slot = unit;
        }
    }
    let title = wide(if save_name.is_some() {
        "受信先ファイル"
    } else {
        "送信ファイル"
    });
    let flags = OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST;
    let mut options = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: PWSTR(filename.as_mut_ptr()),
        nMaxFile: filename.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: flags
            | if save_name.is_none() {
                OFN_FILEMUSTEXIST
            } else {
                OPEN_FILENAME_FLAGS(0)
            },
        ..Default::default()
    };
    let result = unsafe {
        if save_name.is_some() {
            GetSaveFileNameW(&mut options)
        } else {
            GetOpenFileNameW(&mut options)
        }
    };
    if result.as_bool() {
        let length = filename
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(filename.len());
        return Ok(Some(PathBuf::from(OsString::from_wide(
            &filename[..length],
        ))));
    }
    let error = unsafe { CommDlgExtendedError() };
    if error.0 == 0 {
        Ok(None)
    } else {
        Err(io::Error::other(format!("file dialog error {}", error.0)))
    }
}
