//! 系统托盘：窗口关闭后继续在托盘常驻，提供显示/暂停监控/退出。
//!
//! GPUI 没有托盘 API，这里用 `tray-icon` 在独立线程建图标 + Win32 消息循环；
//! 菜单/点击事件通过 channel 回到 GPUI 的 AppState（不跨线程碰 UI）。

use std::sync::mpsc::Sender;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    Show,
    ToggleCapture,
    Quit,
}

/// 托盘诊断只在 debug 构建写 stderr；release 是 GUI 子系统，没有稳定的
/// stderr 句柄，直接 `eprintln!` 可能在双击启动（无 console）时 panic。
fn tray_note(_msg: std::fmt::Arguments<'_>) {
    #[cfg(debug_assertions)]
    eprintln!("{_msg}");
}

/// 建托盘并进入消息循环。失败只返回错误，不阻塞 GUI 主流程。
pub fn start(sender: Sender<TrayCommand>) -> Result<(), String> {
    let icon = make_icon()?;
    std::thread::spawn(move || {
        let menu = Menu::new();
        let show = MenuItem::with_id("show", "显示主界面", true, None);
        let toggle = MenuItem::with_id("toggle", "暂停 / 恢复监控", true, None);
        let quit = MenuItem::with_id("quit", "退出", true, None);
        let sep = PredefinedMenuItem::separator();
        if let Err(e) = menu.append_items(&[&show, &sep, &toggle, &quit]) {
            tray_note(format_args!("[tray] menu append failed: {e}"));
            return;
        }

        let tray = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("orphan-audit · ETW 监控")
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .build()
        {
            Ok(t) => t,
            Err(e) => {
                tray_note(format_args!("[tray] build failed: {e}"));
                return;
            }
        };

        let click_tx = sender.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = click_tx.send(TrayCommand::Show);
            }
        }));

        let menu_tx = sender.clone();
        let show_id = show.id().clone();
        let toggle_id = toggle.id().clone();
        let quit_id = quit.id().clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let cmd = if event.id == show_id {
                Some(TrayCommand::Show)
            } else if event.id == toggle_id {
                Some(TrayCommand::ToggleCapture)
            } else if event.id == quit_id {
                Some(TrayCommand::Quit)
            } else {
                None
            };
            if let Some(cmd) = cmd {
                let _ = menu_tx.send(cmd);
            }
        }));

        // tray-icon 在 Windows 上依赖调用线程的消息循环（菜单/点击都靠隐藏窗口消息）。
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, GetMessageW, TranslateMessage, MSG,
            };
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        drop(tray);
    });
    Ok(())
}

fn make_icon() -> Result<Icon, String> {
    // 32x32 蓝底白点：不依赖外部资源，托盘/任务栏缩放后仍可辨认。
    const S: usize = 32;
    let mut rgba = vec![0u8; S * S * 4];
    for y in 0..S {
        for x in 0..S {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let r2 = dx * dx + dy * dy;
            let i = (y * S + x) * 4;
            if r2 <= 13.5 * 13.5 {
                rgba[i] = 0x3b;
                rgba[i + 1] = 0x82;
                rgba[i + 2] = 0xf6;
                rgba[i + 3] = 0xff;
            }
            if r2 <= 4.5 * 4.5 {
                rgba[i] = 0xf5;
                rgba[i + 1] = 0xf7;
                rgba[i + 2] = 0xfa;
                rgba[i + 3] = 0xff;
            }
        }
    }
    Icon::from_rgba(rgba, S as u32, S as u32).map_err(|e| e.to_string())
}
