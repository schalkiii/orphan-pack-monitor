//! GUI 内置 ETW 采集端的宿主：单文件分发、按 GUI 生命周期启停。
//!
//! 设计取舍：
//! - GUI 本身不以管理员身份运行（拖放/权限边界更干净），采集端用 `runas`
//!   单独提权拉起；
//! - 采集端通过 `--parent-pid` 看门狗绑定 GUI 生命周期，GUI 退出/崩溃后自动退出，
//!   不再注册计划任务；
//! - GUI 没有权限结束高完整性子进程，因此用 `--stop-file` 让采集端优雅停机。
//!
//! 采集端二进制由 `gui/build.rs` 嵌入（`OA_CAPTURE_EXE`），运行时释放到
//! `%APPDATA%\orphan-audit\etw-capture.exe`。用户只下载一个 GUI exe。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// build.rs 复制到 OUT_DIR 的采集端；路径由 cargo:rustc-env 注入。
const CAPTURE_BYTES: &[u8] = include_bytes!(env!("OA_CAPTURE_EXE"));

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSettings {
    /// 启动 GUI 即拉起采集端（默认开）。
    pub capture_enabled: bool,
    /// 让采集端顺手打开 Windows atime（默认开；需要管理员）。
    pub atime_enabled: bool,
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            capture_enabled: true,
            atime_enabled: true,
        }
    }
}

impl GuiSettings {
    fn path() -> Option<PathBuf> {
        data_dir().map(|d| d.join("gui-settings.json"))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            return Self::default();
        };
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(p) = Self::path() else {
            return;
        };
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(p, s);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStatus {
    /// ShellExecute 已发出，等待 capture.pid 落盘。
    Starting,
    Running(u32),
    Stopped,
    /// 启动失败（UAC 取消 / 采集端缺失 / 其他）。
    Failed,
}

impl CaptureStatus {
    pub fn is_on(self) -> bool {
        matches!(self, Self::Starting | Self::Running(_))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "ETW 正在启动",
            Self::Running(_) => "ETW 监控中",
            Self::Stopped => "ETW 未运行",
            Self::Failed => "ETW 启动失败",
        }
    }
}

/// 数据目录：与采集端日志同根（`%APPDATA%\orphan-audit`）。
pub fn data_dir() -> Option<PathBuf> {
    orphan_audit_core::etw::default_log_path()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .and_then(|etw| etw.parent().map(Path::to_path_buf))
}

fn etw_dir() -> Option<PathBuf> {
    data_dir().map(|d| d.join("etw"))
}

fn payload_path() -> Option<PathBuf> {
    etw_dir().map(|d| d.join("etw-capture.exe"))
}

fn pid_path() -> Option<PathBuf> {
    etw_dir().map(|d| d.join("capture.pid"))
}

fn stop_path() -> Option<PathBuf> {
    etw_dir().map(|d| d.join("capture.stop"))
}

/// 把嵌入的采集端释放到数据目录；内容不一致（升级）时覆盖。
fn ensure_payload() -> Result<PathBuf, String> {
    let path = payload_path().ok_or_else(|| "cannot determine data directory".to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let same = std::fs::read(&path)
        .map(|existing| existing == CAPTURE_BYTES)
        .unwrap_or(false);
    if !same {
        let tmp = path.with_extension("exe.tmp");
        std::fs::write(&tmp, CAPTURE_BYTES).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("replace {}: {e}", path.display()))?;
    }
    Ok(path)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 启动采集端（幂等）：已有存活实例则直接返回 Running。
pub fn start(enable_atime: bool) -> CaptureStatus {
    if let Some(pid) = running_pid() {
        return CaptureStatus::Running(pid);
    }
    let exe = match ensure_payload() {
        Ok(p) => p,
        Err(_) => return CaptureStatus::Failed,
    };
    if let Some(stop) = stop_path() {
        let _ = std::fs::remove_file(stop);
    }
    let args = format!(
        "--parent-pid {}{}{}",
        std::process::id(),
        if enable_atime { " --enable-atime" } else { "" },
        stop_path()
            .map(|p| format!(" --stop-file \"{}\"", p.display()))
            .unwrap_or_default()
    );
    let dir = exe.parent().map(|p| p.to_string_lossy().to_string());
    let op = wide("runas");
    let file = wide(&exe.to_string_lossy());
    let params = wide(&args);
    let cwd = dir.as_deref().map(wide);
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            cwd.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null()),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
        )
    };
    // ShellExecute 返回值 > 32 才算成功；<=32 是错误码（5 = UAC 被取消/拒绝）。
    if result as isize <= 32 {
        CaptureStatus::Failed
    } else {
        CaptureStatus::Starting
    }
}

/// 写停机标志（采集端 200ms 内检测到并退出）；不依赖结束高完整性进程的权限。
pub fn stop() {
    if let Some(stop) = stop_path() {
        if let Some(parent) = stop.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(stop, "stop");
    }
    // 给采集端一点时间落盘退出；GUI 退出路径不阻塞太久。
    std::thread::sleep(Duration::from_millis(300));
}

/// 当前采集状态。pid 文件存在但进程已死时清掉残留 pid。
pub fn status() -> CaptureStatus {
    match running_pid() {
        Some(pid) => CaptureStatus::Running(pid),
        None => {
            if pid_path().is_some_and(|p| p.exists()) {
                if let Some(p) = pid_path() {
                    let _ = std::fs::remove_file(p);
                }
                CaptureStatus::Stopped
            } else {
                CaptureStatus::Stopped
            }
        }
    }
}

fn running_pid() -> Option<u32> {
    let path = pid_path()?;
    let pid = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    if is_pid_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        let _ = CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

/// 主窗口显示/隐藏：用固定标题查找（GUI 只有一个窗口）。
fn main_hwnd() -> windows_sys::Win32::Foundation::HWND {
    let title = wide("orphan-audit");
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(std::ptr::null(), title.as_ptr())
    }
}

pub fn show_main_window() {
    let hwnd = main_hwnd();
    if hwnd.is_null() {
        return;
    }
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
    }
}

pub fn hide_main_window() {
    let hwnd = main_hwnd();
    if hwnd.is_null() {
        return;
    }
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
            hwnd,
            windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_default_is_on() {
        let s = GuiSettings::default();
        assert!(s.capture_enabled);
        assert!(s.atime_enabled);
    }
}
