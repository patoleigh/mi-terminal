// Avisos nativos de Windows (TaskDialog) con botones propios, opción por defecto y tiempo límite.
use tauri::Manager;

#[derive(Clone, Copy)]
pub enum Icon {
    None,
    Info,
    Warning,
    Error,
}

pub struct Dialog {
    pub title: String,
    pub message: String,
    pub detail: String,
    pub buttons: Vec<String>,
    pub default_id: usize,
    pub cancel_id: usize,
    pub icon: Icon,
    pub timeout_ms: Option<u64>,
}

/// Ventana principal como dueña del aviso (queda bloqueada mientras se muestra).
pub fn main_hwnd() -> isize {
    #[cfg(windows)]
    if let Some(w) = crate::app().get_webview_window("main") {
        if let Ok(h) = w.hwnd() {
            return h.0 as isize;
        }
    }
    0
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{HRESULT, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, S_OK, WPARAM};
    use windows::Win32::UI::Controls::*;
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, IDCANCEL};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // Cierra el aviso (como "cancelar") cuando se agota el tiempo.
    unsafe extern "system" fn callback(hwnd: HWND, msg: TASKDIALOG_NOTIFICATIONS, wparam: WPARAM, _l: LPARAM, data: isize) -> HRESULT {
        if msg == TDN_TIMER && data > 0 && wparam.0 as isize >= data {
            SendMessageW(hwnd, TDM_CLICK_BUTTON.0 as u32, Some(WPARAM(IDCANCEL.0 as usize)), Some(LPARAM(0)));
        }
        S_OK
    }

    pub fn show(owner: isize, d: &Dialog) -> usize {
        let title = wide(&d.title);
        let main = wide(&d.message);
        let content = wide(&d.detail);
        let labels: Vec<Vec<u16>> = d.buttons.iter().map(|b| wide(b)).collect();
        let buttons: Vec<TASKDIALOG_BUTTON> = labels
            .iter()
            .enumerate()
            .map(|(i, l)| TASKDIALOG_BUTTON { nButtonID: 100 + i as i32, pszButtonText: PCWSTR(l.as_ptr()) })
            .collect();
        let mut cfg = TASKDIALOGCONFIG::default();
        cfg.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        cfg.hwndParent = HWND(owner as _);
        let mut flags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW;
        cfg.pszWindowTitle = PCWSTR(title.as_ptr());
        cfg.pszMainInstruction = PCWSTR(main.as_ptr());
        cfg.pszContent = if d.detail.is_empty() { PCWSTR::null() } else { PCWSTR(content.as_ptr()) };
        cfg.cButtons = buttons.len() as u32;
        cfg.pButtons = buttons.as_ptr();
        cfg.nDefaultButton = 100 + d.default_id as i32;
        cfg.Anonymous1.pszMainIcon = match d.icon {
            Icon::None => PCWSTR::null(),
            Icon::Info => TD_INFORMATION_ICON,
            Icon::Warning => TD_WARNING_ICON,
            Icon::Error => TD_ERROR_ICON,
        };
        if let Some(ms) = d.timeout_ms {
            flags |= TDF_CALLBACK_TIMER;
            cfg.pfCallback = Some(callback);
            cfg.lpCallbackData = ms.min(isize::MAX as u64) as isize;
        }
        cfg.dwFlags = flags;
        let mut pressed = 0i32;
        let r = unsafe { TaskDialogIndirect(&cfg, Some(&mut pressed), None, None) };
        if r.is_err() {
            return d.cancel_id;
        }
        if pressed >= 100 && ((pressed - 100) as usize) < d.buttons.len() {
            (pressed - 100) as usize
        } else {
            d.cancel_id
        }
    }
}

/// Muestra el aviso en un hilo aparte y devuelve el botón elegido (o cancel_id).
pub async fn ask(d: Dialog) -> usize {
    let owner = main_hwnd();
    let cancel = d.cancel_id;
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(move || imp::show(owner, &d)).await.unwrap_or(cancel)
    }
    #[cfg(not(windows))]
    {
        let _ = (owner, d);
        cancel
    }
}

/// Hace parpadear la ventana en la barra de tareas (o deja de hacerlo).
pub fn flash(on: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{FlashWindowEx, FLASHWINFO, FLASHW_ALL, FLASHW_STOP, FLASHW_TIMERNOFG};
        let h = main_hwnd();
        if h == 0 {
            return;
        }
        let info = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd: HWND(h as _),
            dwFlags: if on { FLASHW_ALL | FLASHW_TIMERNOFG } else { FLASHW_STOP },
            uCount: 0,
            dwTimeout: 0,
        };
        unsafe {
            let _ = FlashWindowEx(&info);
        }
    }
}

/// Abre un archivo con el programa predeterminado de Windows. Error si Windows no sabe con qué.
pub fn open_with_system(path: &std::path::Path) -> Result<(), ()> {
    #[cfg(windows)]
    {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let p: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        let r = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(p.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
        if r.0 as isize > 32 {
            Ok(())
        } else {
            Err(())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(())
    }
}
