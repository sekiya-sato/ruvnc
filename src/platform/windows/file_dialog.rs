use super::{process::wide, wake_button::WakePage};
use crate::transfer::{FilePeer, FileSession, Plan, RemoteItem, with_separator};
use std::{
    ffi::OsString,
    io,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
        },
        UI::{
            Controls::{
                Dialogs::*, TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_CLOSE_BUTTON,
                TDF_ALLOW_DIALOG_CANCELLATION, TDF_POSITION_RELATIVE_TO_WINDOW, TaskDialogIndirect,
            },
            Shell::{
                FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
                SIGDN_FILESYSPATH,
            },
        },
    },
    core::{HRESULT, PCWSTR, PWSTR},
};

/// 選んだ転送。計画と、同名のファイルを上書きするか。
pub struct Transfer {
    plan: Plan,
    overwrite: bool,
}

impl Transfer {
    /// 転送して、結果の説明を返す。送受信したバイト数を `progress` に足していく。
    pub fn run(self, peer: &FilePeer, progress: Arc<AtomicU64>) -> io::Result<String> {
        self.plan
            .run_with_progress(peer, self.overwrite, Some(progress))
    }

    /// 転送するファイルの合計 (バイト)。
    pub fn total_bytes(&self) -> u64 {
        self.plan.total_bytes()
    }
}

/// 大きい転送を始める前に確かめるための目安。
#[derive(Clone, Copy)]
pub struct SizeWarning {
    /// これ以上なら確かめる (バイト)。
    pub threshold: u64,
    /// 回線の推定速度 (kbit/s)。かかる時間の見込みに使う。
    pub kbps: Option<f64>,
}

/// バイト数を読みやすく表す。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 合計の大きさと、かかる時間の見込み。
fn size_summary(bytes: u64, kbps: Option<f64>) -> String {
    let mut text = format!("合計  {}", format_bytes(bytes));
    if let Some(kbps) = kbps.filter(|kbps| *kbps > 0.0) {
        let seconds = (bytes as f64 * 8.0 / 1000.0 / kbps).ceil() as u64;
        text += &match seconds {
            0..60 => format!("  (約 {seconds} 秒の見込み)"),
            60..3600 => format!("  (約 {} 分の見込み)", seconds.div_ceil(60)),
            _ => format!(
                "  (約 {} 時間 {} 分の見込み)",
                seconds / 3600,
                (seconds % 3600).div_ceil(60)
            ),
        };
    }
    text
}

fn large_warning(bytes: u64, warning: SizeWarning) -> &'static str {
    if bytes >= warning.threshold {
        "\n\n⚠ 大きい転送です。時間がかかり、転送中は回線が混み合います。"
    } else {
        ""
    }
}

/// ファイル転送モードのコピーと貼り付けで、転送してよいか確かめる。
/// 空き容量が足りなければ止める。小さい転送はそのまま進める。
pub fn confirm_clipboard(
    hwnd: HWND,
    plan: &Plan,
    free: u64,
    warning: SizeWarning,
) -> io::Result<bool> {
    let blocked = plan.blocked.first().map(|first| {
        format!(
            "\n転送できないためスキップ  {} 件 (例: {first})",
            plan.blocked.len()
        )
    });
    if plan.is_empty() {
        let content = format!(
            "コピーできるファイルがありません。{}",
            blocked.unwrap_or_default()
        );
        dialog(hwnd, "ファイル転送モード", &content, &[])?;
        return Ok(false);
    }
    let total = plan.total_bytes();
    if total > free {
        let content = format!(
            "{}\n空き容量  {}\n\n転送先のドライブの空きを増やしてからお試しください。",
            size_summary(total, warning.kbps),
            format_bytes(free)
        );
        dialog(hwnd, "空き容量が足りません", &content, &[])?;
        return Ok(false);
    }
    if total < warning.threshold && blocked.is_none() {
        return Ok(true);
    }
    let content = format!(
        "{}  {} 件のファイル\n{}{}{}",
        if plan.send { "送信" } else { "受信" },
        plan.files.len(),
        size_summary(total, warning.kbps),
        blocked.unwrap_or_default(),
        large_warning(total, warning)
    );
    Ok(dialog(
        hwnd,
        "転送を始めますか？",
        &content,
        &[(START, "転送する".into())],
    )? == START)
}

const SEND_FILES: i32 = 100;
const SEND_FOLDER: i32 = 101;
const RECEIVE: i32 = 102;

pub(super) fn choose(
    hwnd: HWND,
    peer: &FilePeer,
    warning: SizeWarning,
) -> io::Result<Option<Transfer>> {
    let mut session = peer.session()?;
    let (plan, confirmed) = match dialog(
        hwnd,
        "ファイル転送",
        "転送方向を選択してください。",
        &[
            (
                SEND_FILES,
                "ファイルをサーバーへ送信\n複数のファイルを選べます".into(),
            ),
            (
                SEND_FOLDER,
                "フォルダーをサーバーへ送信\nフォルダーの中身ごと送ります".into(),
            ),
            (
                RECEIVE,
                "サーバーから受信\n複数のファイルやフォルダーを選べます".into(),
            ),
        ],
    )? {
        choice @ (SEND_FILES | SEND_FOLDER) => {
            if choice == SEND_FOLDER && !session.extended() {
                dialog(
                    hwnd,
                    "フォルダーを送信できません",
                    "フォルダーの送信には、サーバーの ruVNC 0.7.3 以降が必要です。サーバ更新をしてからもう一度お試しください。",
                    &[],
                )?;
                return Ok(None);
            }
            let Some(directory) = remote_folder(hwnd, &mut session)? else {
                return Ok(None);
            };
            let locals = if choice == SEND_FOLDER {
                pick_folder(hwnd, "送信するフォルダー")?
                    .into_iter()
                    .collect()
            } else {
                open_files(hwnd)?
            };
            if locals.is_empty() {
                return Ok(None);
            }
            (Plan::send(&mut session, &directory, &locals)?, false)
        }
        RECEIVE => {
            let selection = remote_selection(hwnd, &mut session)?;
            match selection.as_slice() {
                [] => return Ok(None),
                [item] if !item.folder => {
                    // 1 ファイルなら名前を付けて保存する。上書きは保存ダイアログで確認する。
                    let name = item.path.rsplit('\\').next().unwrap_or_default();
                    let Some(local) = save_file(hwnd, name)? else {
                        return Ok(None);
                    };
                    let plan = Plan::receive_as(item.path.clone(), local, item.size);
                    // 上書きの確認は済んでいるが、大きいときは確かめる。
                    if plan.total_bytes() >= warning.threshold {
                        let content = format!(
                            "受信  1 件のファイル\n{}{}",
                            size_summary(plan.total_bytes(), warning.kbps),
                            large_warning(plan.total_bytes(), warning)
                        );
                        if dialog(
                            hwnd,
                            "転送を始めますか？",
                            &content,
                            &[(START, "転送する".into())],
                        )? != START
                        {
                            return Ok(None);
                        }
                    }
                    (plan, true)
                }
                _ => {
                    let Some(directory) = pick_folder(hwnd, "受信先のフォルダー")? else {
                        return Ok(None);
                    };
                    (Plan::receive(&mut session, &selection, &directory)?, false)
                }
            }
        }
        _ => return Ok(None),
    };
    if plan.is_empty() {
        let mut content = "転送するファイルがありません。".to_owned();
        if let Some(first) = plan.blocked.first() {
            content += &format!(
                "\n転送できないもの  {} 件 (例: {first})",
                plan.blocked.len()
            );
        }
        dialog(hwnd, "ファイル転送", &content, &[])?;
        return Ok(None);
    }
    if plan.makes_remote_folders() && !session.extended() {
        dialog(
            hwnd,
            "フォルダーを送信できません",
            "フォルダーの送信には、サーバーの ruVNC 0.7.3 以降が必要です。",
            &[],
        )?;
        return Ok(None);
    }
    let overwrite = if confirmed {
        true
    } else {
        match confirm_overwrite(hwnd, &plan, session.extended(), warning)? {
            Some(overwrite) => overwrite,
            None => return Ok(None),
        }
    };
    Ok(Some(Transfer { plan, overwrite }))
}

const OVERWRITE: i32 = 300;
const SKIP: i32 = 301;
const START: i32 = 302;

/// 転送の内容を示し、同じ名前のファイルを上書きするか確かめる。中止なら None。
fn confirm_overwrite(
    hwnd: HWND,
    plan: &Plan,
    can_replace: bool,
    warning: SizeWarning,
) -> io::Result<Option<bool>> {
    let conflicts: Vec<_> = plan.conflicts().collect();
    let total = plan.total_bytes();
    let mut content = format!(
        "{}  {} 件のファイル\n{}",
        if plan.send { "送信" } else { "受信" },
        plan.files.len(),
        size_summary(total, warning.kbps)
    );
    if let Some(first) = plan.blocked.first() {
        content += &format!(
            "\n転送できないためスキップ  {} 件 (例: {first})",
            plan.blocked.len()
        );
    }
    content += large_warning(total, warning);
    if conflicts.is_empty() {
        return match dialog(
            hwnd,
            "転送を始めますか？",
            &content,
            &[(START, "転送する".into())],
        )? {
            START => Ok(Some(false)),
            _ => Ok(None),
        };
    }
    content += &format!(
        "\n\n転送先に同じ名前のファイルが {} 件あります。",
        conflicts.len()
    );
    for file in conflicts.iter().take(5) {
        content += &format!("\n  {}", plan.target_name(file));
    }
    if conflicts.len() > 5 {
        content += "\n  …";
    }
    // 古いサーバーへは上書きして送れない。
    let replace = !plan.send || can_replace;
    if !replace {
        content += "\n\nサーバーへの上書きには、サーバーの ruVNC 0.7.3 以降が必要です。";
    }
    let mut buttons = Vec::new();
    if replace {
        buttons.push((OVERWRITE, "上書きする".into()));
    }
    buttons.push((SKIP, "同じ名前のファイルはスキップする".into()));
    match dialog(hwnd, "同じ名前のファイルがあります", &content, &buttons)? {
        OVERWRITE => Ok(Some(true)),
        SKIP => Ok(Some(false)),
        _ => Ok(None),
    }
}

const PAGE: usize = 8;
const USE_FOLDER: i32 = 100;
const PARENT: i32 = 101;
const PREVIOUS: i32 = 102;
const NEXT: i32 = 103;
const RECEIVE_SELECTED: i32 = 104;
const TOGGLE_FOLDER: i32 = 105;
const ENTRY: i32 = 200;

/// サーバーの送信先フォルダーを選ぶ。
fn remote_folder(hwnd: HWND, session: &mut FileSession<'_>) -> io::Result<Option<String>> {
    match browse(hwnd, session, true)? {
        Browse::Folder(folder) => Ok(Some(folder)),
        Browse::Selection(_) | Browse::Cancel => Ok(None),
    }
}

/// サーバーから受信するファイルとフォルダーを選ぶ。
fn remote_selection(hwnd: HWND, session: &mut FileSession<'_>) -> io::Result<Vec<RemoteItem>> {
    match browse(hwnd, session, false)? {
        Browse::Selection(selection) => Ok(selection),
        Browse::Folder(_) | Browse::Cancel => Ok(Vec::new()),
    }
}

enum Browse {
    Folder(String),
    Selection(Vec<RemoteItem>),
    Cancel,
}

/// サーバーのフォルダーをたどる。`pick_folder` なら送信先のフォルダーを、
/// そうでなければ受信するファイルとフォルダー (複数可) を選ぶ。
fn browse(hwnd: HWND, session: &mut FileSession<'_>, pick_folder: bool) -> io::Result<Browse> {
    let mut trail = vec![String::new()];
    // 選んだもの (パス, フォルダーか)。フォルダーを移っても残る。
    let mut selected: Vec<RemoteItem> = Vec::new();
    loop {
        let current = trail.last().unwrap().clone();
        let entries = match session.list(&current) {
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
            .filter(|entry| !pick_folder || entry.directory)
            .collect();
        let path_of = |name: &str| {
            if current.is_empty() {
                name.to_owned()
            } else {
                format!("{}{name}", with_separator(&current))
            }
        };
        // ドライブそのものはフォルダーごと受信しない。
        let folder_selectable = !pick_folder && current.trim_end_matches('\\').contains('\\');
        let mut page = 0;
        let last = entries.len().saturating_sub(1) / PAGE;
        loop {
            let is_selected = |path: &str| selected.iter().any(|item| item.path == path);
            let mut buttons = Vec::new();
            if pick_folder && !current.is_empty() {
                buttons.push((USE_FOLDER, "このフォルダーを使う".into()));
            }
            if !pick_folder && !selected.is_empty() {
                buttons.push((
                    RECEIVE_SELECTED,
                    format!("選択した {} 件を受信", selected.len()),
                ));
            }
            if folder_selectable {
                buttons.push((
                    TOGGLE_FOLDER,
                    if is_selected(&current) {
                        "このフォルダーの選択を解除".into()
                    } else {
                        "このフォルダーごと選択".into()
                    },
                ));
            }
            if !current.is_empty() {
                buttons.push((PARENT, "上のフォルダー".into()));
            }
            if page > 0 {
                buttons.push((PREVIOUS, "前のページ".into()));
            }
            if page < last {
                buttons.push((NEXT, "次のページ".into()));
            }
            for (index, entry) in entries.iter().skip(page * PAGE).take(PAGE).enumerate() {
                let label = if entry.directory {
                    let mark = if is_selected(&path_of(&entry.name)) {
                        "✔ "
                    } else {
                        ""
                    };
                    format!("{mark}📁 {}", entry.name)
                } else {
                    let mark = if is_selected(&path_of(&entry.name)) {
                        "✔"
                    } else {
                        "　"
                    };
                    format!("{mark} {}  ({} B)", entry.name, entry.size)
                };
                buttons.push((ENTRY + index as i32, label));
            }
            let mut content = format!(
                "サーバー側   {}\nページ {} / {}",
                if current.is_empty() {
                    "ドライブ一覧"
                } else {
                    current.as_str()
                },
                page + 1,
                last + 1
            );
            if !pick_folder {
                content += &format!(
                    "\nファイルを押すと選択・解除します。選択中  {} 件",
                    selected.len()
                );
            }
            match dialog(
                hwnd,
                if pick_folder {
                    "送信先を選択"
                } else {
                    "受信するファイルを選択"
                },
                &content,
                &buttons,
            )? {
                USE_FOLDER => return Ok(Browse::Folder(current)),
                RECEIVE_SELECTED => return Ok(Browse::Selection(without_nested(selected))),
                TOGGLE_FOLDER => toggle(&mut selected, current.clone(), true, 0),
                PARENT => {
                    trail.pop();
                    break;
                }
                PREVIOUS => page -= 1,
                NEXT => page += 1,
                id if id >= ENTRY => {
                    let Some(entry) = entries.get(page * PAGE + (id - ENTRY) as usize) else {
                        return Err(io::Error::other("invalid selection"));
                    };
                    let path = path_of(&entry.name);
                    if entry.directory {
                        trail.push(path);
                        break;
                    }
                    toggle(&mut selected, path, false, entry.size);
                }
                _ => return Ok(Browse::Cancel),
            }
        }
    }
}

fn toggle(selected: &mut Vec<RemoteItem>, path: String, folder: bool, size: u64) {
    if let Some(index) = selected.iter().position(|item| item.path == path) {
        selected.remove(index);
    } else {
        selected.push(RemoteItem { path, folder, size });
    }
}

/// 選んだフォルダーの中にあるものは、フォルダーごと受け取るので除く。
fn without_nested(selected: Vec<RemoteItem>) -> Vec<RemoteItem> {
    let folders: Vec<String> = selected
        .iter()
        .filter(|item| item.folder)
        .map(|item| with_separator(&item.path))
        .collect();
    selected
        .into_iter()
        .filter(|item| {
            !folders
                .iter()
                .any(|folder| item.path.starts_with(folder.as_str()))
        })
        .collect()
}

fn dialog(hwnd: HWND, heading: &str, content: &str, choices: &[(i32, String)]) -> io::Result<i32> {
    command_dialog(hwnd, "ruVNC File", heading, content, choices, None)
}

pub(super) fn command_dialog(
    hwnd: HWND,
    title: &str,
    heading: &str,
    content: &str,
    choices: &[(i32, String)],
    wake: Option<&WakePage>,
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
        pfCallback: wake.map(|_| super::wake_button::notify as _),
        lpCallbackData: wake.map_or(0, |page| std::ptr::from_ref(page) as isize),
        ..Default::default()
    };
    let mut selected = 0;
    unsafe { TaskDialogIndirect(&config, Some(&mut selected), None, None) }
        .map_err(io::Error::other)?;
    Ok(selected)
}

/// 送信するファイルを選ぶ (複数可)。
fn open_files(hwnd: HWND) -> io::Result<Vec<PathBuf>> {
    let mut buffer = vec![0u16; 1 << 20];
    let title = wide("送信するファイル (複数選択可)");
    let mut options = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_FILEMUSTEXIST
            | OFN_ALLOWMULTISELECT,
        ..Default::default()
    };
    if !unsafe { GetOpenFileNameW(&mut options) }.as_bool() {
        return dialog_result(Vec::new());
    }
    Ok(multi_select_paths(&buffer))
}

/// 複数選択の結果を読む。1 件なら完全なパス、複数ならフォルダーと名前の並び (いずれも NUL 区切り)。
fn multi_select_paths(buffer: &[u16]) -> Vec<PathBuf> {
    let mut parts = buffer
        .split(|&unit| unit == 0)
        .take_while(|part| !part.is_empty())
        .map(|part| PathBuf::from(OsString::from_wide(part)));
    let Some(first) = parts.next() else {
        return Vec::new();
    };
    let names: Vec<_> = parts.collect();
    if names.is_empty() {
        vec![first]
    } else {
        names.into_iter().map(|name| first.join(name)).collect()
    }
}

/// 受信するファイルの保存先を選ぶ。同じ名前のファイルがあれば上書きを確かめる。
fn save_file(hwnd: HWND, name: &str) -> io::Result<Option<PathBuf>> {
    let mut filename = vec![0u16; 32_768];
    for (slot, unit) in filename.iter_mut().zip(name.encode_utf16()) {
        *slot = unit;
    }
    let title = wide("受信先ファイル");
    let mut options = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: PWSTR(filename.as_mut_ptr()),
        nMaxFile: filename.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT,
        ..Default::default()
    };
    if !unsafe { GetSaveFileNameW(&mut options) }.as_bool() {
        return dialog_result(None);
    }
    let length = filename
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(filename.len());
    Ok(Some(PathBuf::from(OsString::from_wide(
        &filename[..length],
    ))))
}

/// コモンダイアログが閉じられた。取り消しなら `cancelled` を、失敗ならエラーを返す。
fn dialog_result<T>(cancelled: T) -> io::Result<T> {
    let error = unsafe { CommDlgExtendedError() };
    if error.0 == 0 {
        Ok(cancelled)
    } else {
        Err(io::Error::other(format!("file dialog error {}", error.0)))
    }
}

/// COM を使う間だけ初期化する。
struct Com(bool);
impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// ローカルのフォルダーを選ぶ。
fn pick_folder(hwnd: HWND, title: &str) -> io::Result<Option<PathBuf>> {
    let _com =
        Com(
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
                .is_ok(),
        );
    let title = wide(title);
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(io::Error::other)?;
        let options = dialog.GetOptions().map_err(io::Error::other)?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .map_err(io::Error::other)?;
        dialog
            .SetTitle(PCWSTR(title.as_ptr()))
            .map_err(io::Error::other)?;
        match dialog.Show(Some(hwnd)) {
            Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => {
                return Ok(None);
            }
            result => result.map_err(io::Error::other)?,
        }
        let item = dialog.GetResult().map_err(io::Error::other)?;
        let name = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(io::Error::other)?;
        let path = name.to_string();
        CoTaskMemFree(Some(name.0 as *const _));
        Ok(Some(PathBuf::from(path.map_err(io::Error::other)?)))
    }
}
