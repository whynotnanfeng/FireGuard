//! 进程级平台能力：隐藏控制台窗口、Job Object、控制台附着、错误对话框与浏览器打开。
//!
//! 所有 Windows 专有调用都在本模块内 `cfg` 门控；其他平台提供语义等价的空实现，
//! 保证 Linux 可编译运行（见 P-C04）。

use std::process::Command;

/// `CREATE_NO_WINDOW`（`winbase.h`）。发布版是 GUI 子系统，控制台子进程仍可能
/// 短暂闪出黑窗，创建子进程时必须显式带上这个标志。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 让子进程不创建控制台窗口。非 Windows 平台是空操作。
pub fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Windows Job Object 守卫：把当前进程放进 `KILL_ON_JOB_CLOSE` 的 Job，
/// 主进程退出/被强杀时由内核连带结束 FFmpeg/MediaMTX 子进程。
///
/// 设置环境变量 `FIREGUARD_NO_JOB=1` 可关闭（自动化/调试场景）。
/// 非 Windows 平台恒为 no-op，`install()` 返回 `None`。
#[derive(Debug)]
pub struct JobGuard {
    /// Job 句柄。必须随进程存活到退出，**故意不关闭**：关闭 Job 会立刻杀死
    /// 进程内所有子进程，只有内核在进程退出时回收句柄才符合预期语义。
    #[cfg(windows)]
    raw: usize,
}

impl JobGuard {
    /// 安装 Job Object。返回的守卫需要绑定到进程级的变量（例如 `main` 的局部变量），
    /// 以保证句柄存活到进程退出。
    pub fn install() -> Option<Self> {
        #[cfg(windows)]
        {
            if std::env::var("FIREGUARD_NO_JOB").ok().as_deref() == Some("1") {
                return None;
            }
            install_kill_on_close_job().map(|raw| Self { raw })
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            // 只读一次句柄，避免 dead_code 告警；不调用 CloseHandle。
            let _ = self.raw;
        }
    }
}

#[cfg(windows)]
fn install_kill_on_close_job() -> Option<usize> {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if configured == 0 {
            return None;
        }
        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            return None;
        }
        Some(job as usize)
    }
}

/// `--console`：附着到启动它的控制台，失败则新开一个，让日志能输出到 stdout。
/// 非 Windows 平台是空操作（进程本来就带控制台）。
pub fn attach_console() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS,
        };
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                let _ = AllocConsole();
            }
        }
    }
}

/// 启动失败/停止结果的用户提示。
///
/// 发布版是图形子系统，没有控制台，必须弹消息框，否则用户只会看到"双击了但什么都没发生"。
/// 调试构建与非 Windows 平台写到 stderr，避免自动化测试被模态框卡住。
pub fn show_error_dialog(title: &str, message: &str) {
    #[cfg(all(windows, not(debug_assertions)))]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let (t, m) = (wide(title), wide(message));
        unsafe {
            // HWND 是 `*mut c_void`，这里没有父窗口，必须传空指针而不是字面量 0。
            MessageBoxW(
                std::ptr::null_mut(),
                m.as_ptr(),
                t.as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }
    #[cfg(not(all(windows, not(debug_assertions))))]
    {
        eprintln!("{title}: {message}");
    }
}

/// 用系统默认浏览器打开 URL。Windows 走 `rundll32 url.dll,FileProtocolHandler`，
/// 其他平台走 `xdg-open`；启动失败只记录，不影响主流程。
pub fn open_browser(url: &str) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("rundll32");
        cmd.args(["url.dll,FileProtocolHandler", url]);
        hide_console(&mut cmd);
        if let Err(err) = cmd.spawn() {
            eprintln!("打开浏览器失败（{url}）：{err}");
        }
    }
    #[cfg(not(windows))]
    {
        match Command::new("xdg-open").arg(url).spawn() {
            Ok(_) => {}
            Err(err) => eprintln!("打开浏览器失败（{url}）：{err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hide_console_never_panics_and_does_not_spawn() {
        // 只设置创建标志，不 spawn：验证跨平台空实现与 Windows 实现都可用。
        let mut cmd = Command::new("definitely-not-a-real-binary");
        hide_console(&mut cmd);
    }
}
