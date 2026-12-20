//! Windows 系统托盘图标：让便携版后台服务始终“可见、可控”。
//!
//! 桌面应用的常见做法（Ollama / Docker Desktop / 各类托盘常驻工具）是：
//! 关闭浏览器页面只是关闭界面，后台服务继续执行任务；托盘图标常驻提示运行状态，
//! 双击打开控制台，右键菜单可以显式退出。这里直接用 Win32 实现，不引入额外 crate。
//!
//! 非 Windows 平台编译为空壳（`spawn` 返回 `None`）。

use std::sync::{Arc, Mutex};

/// 托盘菜单 / 图标触发的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// 双击图标或菜单「打开控制台」。
    Open,
    /// 右键菜单「退出 FireGuard」。
    Exit,
}

type Callback = Arc<dyn Fn(TrayEvent) + Send + Sync>;

#[cfg(windows)]
static CALLBACK: std::sync::OnceLock<Mutex<Option<Callback>>> = std::sync::OnceLock::new();

struct TrayState {
    #[cfg(windows)]
    hwnd: usize,
}

/// 托盘图标句柄（克隆共享），所有方法线程安全，可从任意线程调用。
#[derive(Clone)]
pub struct Tray {
    state: Arc<TrayState>,
}

impl Tray {
    /// 更新鼠标悬停提示（超过 127 个 UTF-16 字符会被截断）。
    pub fn set_tooltip(&self, text: &str) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_TIP, NIM_MODIFY};
            let mut data = imp::base_data(self.state.hwnd);
            data.uFlags = NIF_TIP;
            imp::copy_wide(&mut data.szTip, text);
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = text;
        }
    }

    /// 弹出气泡/系统通知（例如“页面已关闭但仍有任务在运行”）。
    pub fn notify(&self, title: &str, body: &str) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::Shell::{
                Shell_NotifyIconW, NIF_INFO, NIIF_INFO, NIM_MODIFY,
            };
            let mut data = imp::base_data(self.state.hwnd);
            data.uFlags = NIF_INFO;
            imp::copy_wide(&mut data.szInfoTitle, title);
            imp::copy_wide(&mut data.szInfo, body);
            data.dwInfoFlags = NIIF_INFO;
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (title, body);
        }
    }

    /// 移除托盘图标并结束消息循环（幂等）。
    pub fn shutdown(&self) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
            unsafe {
                PostMessageW(self.state.hwnd as _, WM_CLOSE, 0, 0);
            }
        }
    }
}

/// 创建并显示托盘图标；线程创建失败或系统不允许时返回 `None`。
///
/// `on_event` 在托盘自己的消息循环线程里被调用，应尽快返回（不要阻塞）。
pub fn spawn<F>(tooltip: &str, on_event: F) -> Option<Tray>
where
    F: Fn(TrayEvent) + Send + Sync + 'static,
{
    #[cfg(windows)]
    {
        use std::sync::mpsc;
        use std::time::Duration;

        {
            let mut slot = CALLBACK.get_or_init(|| Mutex::new(None)).lock().ok()?;
            *slot = Some(Arc::new(on_event));
        }

        let (tx, rx) = mpsc::channel::<usize>();
        let tooltip = tooltip.to_string();
        std::thread::Builder::new()
            .name("fireguard-tray".to_string())
            .spawn(move || imp::tray_thread(tooltip, tx))
            .ok()?;
        // 线程若失败会直接退出并关闭发送端，recv_timeout 立即返回 Err。
        let hwnd = rx.recv_timeout(Duration::from_secs(3)).ok()?;
        Some(Tray {
            state: Arc::new(TrayState { hwnd }),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (tooltip, on_event);
        None
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::mpsc::Sender;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
        RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, IDI_APPLICATION,
        MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_CLOSE, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
    };

    const TRAY_ID: u32 = 1;
    const MENU_OPEN: usize = 1;
    const MENU_EXIT: usize = 2;
    /// 托盘回调消息：Windows 只要求 >= WM_USER；这里用 WM_APP + 17 避免撞车。
    const TRAY_CALLBACK_MSG: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 17;

    pub(super) fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn copy_wide<const N: usize>(buffer: &mut [u16; N], text: &str) {
        for slot in buffer.iter_mut() {
            *slot = 0;
        }
        for (slot, unit) in buffer
            .iter_mut()
            .zip(text.encode_utf16().take(N.saturating_sub(1)))
        {
            *slot = unit;
        }
    }

    pub(super) fn base_data(hwnd: usize) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd as HWND,
            uID: TRAY_ID,
            ..Default::default()
        }
    }

    fn emit(event: TrayEvent) {
        let callback = CALLBACK
            .get()
            .and_then(|slot| slot.lock().ok())
            .and_then(|guard| guard.clone());
        if let Some(callback) = callback {
            callback(event);
        }
    }

    unsafe fn show_menu(hwnd: HWND) {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }
        let open = wide("打开控制台");
        let exit = wide("退出 FireGuard（停止全部任务）");
        unsafe {
            AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_EXIT, exit.as_ptr());
        }
        let mut point = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut point);
            SetForegroundWindow(hwnd);
        }
        // 带 TPM_RETURNCMD 时返回值是菜单项 ID（不是普通 BOOL），约定如此。
        let command = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_BOTTOMALIGN,
                point.x,
                point.y,
                0,
                hwnd,
                std::ptr::null(),
            )
        };
        unsafe {
            DestroyMenu(menu);
            // 右键菜单在点击别处时能正确收起。
            PostMessageW(hwnd, 0, 0, 0);
        }
        match command as usize {
            MENU_OPEN => emit(TrayEvent::Open),
            MENU_EXIT => emit(TrayEvent::Exit),
            _ => {}
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            TRAY_CALLBACK_MSG => {
                let mouse = (lparam as u32) & 0xFFFF;
                match mouse {
                    WM_LBUTTONDBLCLK => emit(TrayEvent::Open),
                    WM_RBUTTONUP => unsafe { show_menu(hwnd) },
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                unsafe {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                let data = base_data(hwnd as usize);
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &data);
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    pub(super) fn tray_thread(tooltip: String, tx: Sender<usize>) {
        let class_name = wide(&format!("FireGuardTrayWnd{}", std::process::id()));
        let window_title = wide("FireGuard");
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        let _ = unsafe { RegisterClassW(&class) };
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_title.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return;
        }

        let icon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
        let mut data = base_data(hwnd as usize);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = TRAY_CALLBACK_MSG;
        data.hIcon = icon;
        copy_wide(&mut data.szTip, &tooltip);
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
            unsafe {
                DestroyWindow(hwnd);
            }
            return;
        }
        if tx.send(hwnd as usize).is_err() {
            unsafe {
                DestroyWindow(hwnd);
            }
            return;
        }

        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
