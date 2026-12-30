mod capture;
mod clipboard;
mod desktops;
pub mod drag;
pub use desktops::DesktopList;
pub mod console;
pub mod cursor;
mod file_dialog;
mod gdi;
mod input;
mod menu_bar;
mod modeless;
mod password;
pub(crate) mod process;
mod secure;
mod timing;
pub mod video;
pub mod viewer;
mod wake_button;
pub use capture::Capture;
pub use clipboard::{
    ClipboardHub, clipboard_has_files, clipboard_hub, clipboard_sequence, read_clipboard_files, write_clipboard_files,
};
pub use file_dialog::{SizeWarning, Transfer, TransferFolders, confirm_clipboard, format_bytes};
pub use modeless::DialogTask;
pub(crate) use input::virtual_key;
pub use input::{
    allow_software_sas_for_services, keep_system_awake, send_sas_as_service,
    software_sas_allows_services,
};
pub use password::{confirm, prompt_password, show_error};
pub use secure::SecureCapture;
pub use timing::{FineTimer, Wake};

pub fn enable_per_monitor_dpi() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}
