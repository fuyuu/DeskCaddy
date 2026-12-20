//! 托盘图标与菜单。
//!
//! 菜单提供新建、常驻开关、显示全部、收回与退出；
//! Explorer 重建任务栏后要重新添加图标，否则界面隐藏后就没有入口。

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, MF_CHECKED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TRACK_POPUP_MENU_FLAGS,
    TrackPopupMenu, WM_APP,
};
use windows::core::{PCWSTR, w};

/// 托盘回调消息：鼠标消息放在 `lParam` 低位。
pub const WM_TRAY: u32 = WM_APP + 3;

/// 托盘图标身份。
const TRAY_ID: u32 = 1;

/// 菜单命令号。
const CMD_NEW: usize = 1;
const CMD_RESIDENT: usize = 2;
const CMD_SHOW_ALL: usize = 3;
const CMD_DISMISS: usize = 4;
const CMD_QUIT: usize = 5;
const CMD_APPEARANCE: usize = 6;
const CMD_RESTORE_ALL: usize = 7;
const CMD_RECOVER: usize = 8;
const CMD_PANEL: usize = 9;
const CMD_LAYOUT_LOCK: usize = 10;

/// `TPM_NOACTIVATE`（0x0010）：菜单显示时不激活窗口，避免抢走当前应用焦点。
///
/// windows 0.62.2 没有导出这个常量，这里按官方文档取值。
const TPM_NOACTIVATE_RAW: u32 = 0x0010;

/// 托盘菜单里的命令。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// 从托盘直接打开控制面板。
    Panel,
    /// 新建一个收纳盒。
    NewBox,
    /// 显示全部还原计划，用户确认后逐项执行。
    RestoreAll,
    /// 独立选择备份目录，即使配置只读仍可找回。
    Recover,
    /// 切换桌面常驻。
    ToggleResident,
    /// 只切换全局布局锁，保留每个盒子的独立锁。
    ToggleLayoutLock,
    /// 按稳定序号恢复布局，不执行文件还原。
    LayoutHistory(i64),
    /// 解除手势隐藏；常驻关闭时改为临时前置。
    ShowAll,
    /// 收回临时前置。
    Dismiss,
    /// 打开全局外观设置，已打开时激活原窗口。
    Appearance,
    /// 退出。
    Quit,
}

/// 托盘图标。丢弃时自动移除图标。
pub struct Tray {
    /// 接收回调消息的窗口。
    hwnd: HWND,
    /// 图标当前是否已添加。
    added: bool,
    /// 同一降级原因只提醒一次，避免拖动滑块时重复弹出。
    notice: String,
}

impl Tray {
    /// 在指定窗口上添加托盘图标。
    pub fn add(hwnd: HWND) -> Result<Self> {
        let mut tray = Self {
            hwnd,
            added: false,
            notice: String::new(),
        };
        tray.rebuild()?;
        Ok(tray)
    }

    /// 重新添加图标。Explorer 重建任务栏后调用。
    pub fn rebuild(&mut self) -> Result<()> {
        // 同一窗口同一 ID 重复添加会失败，所以先移除旧图标。
        self.remove();
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            szTip: tray_text("DeskCaddy"),
            // 托盘优先使用小尺寸资源，避免高分屏重复缩放。
            hIcon: app_icon(true),
            ..Default::default()
        };
        // SAFETY: data 在栈上完整有效，结构体大小与 cbSize 一致。
        unsafe { Shell_NotifyIconW(NIM_ADD, &data) }
            .ok()
            .context("添加托盘图标失败")?;
        self.added = true;
        Ok(())
    }

    /// 设置窗关闭时也能从托盘获知设备降级，恢复后清除去重记录。
    pub fn notice(&mut self, text: &str) {
        if text == self.notice {
            return;
        }
        self.notice = text.to_owned();
        self.event(text);
    }

    /// 每次计时结束都是独立事件，不与持续状态一起去重。
    pub fn event(&self, text: &str) {
        if text.is_empty() || !self.added {
            return;
        }
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_INFO,
            szInfo: tray_text(text),
            ..Default::default()
        };
        // 安全：通知结构体在调用期间有效，文本缓冲区保留末尾空字符。
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// 移除图标。
    pub fn remove(&mut self) {
        if !self.added {
            return;
        }
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            ..Default::default()
        };
        // SAFETY: data 在栈上完整有效；删除失败不影响进程退出。
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        self.added = false;
    }

    /// 在鼠标位置弹出菜单并返回所选命令，取消时返回 `None`。
    ///
    /// `resident` 决定常驻项是否打勾，`summoning` 决定是否显示收回入口。
    pub fn popup(&self, resident: bool, summoning: bool) -> Option<Command> {
        self.popup_with_lock(resident, summoning, false, &[])
    }

    pub(super) fn popup_with_lock(
        &self,
        resident: bool,
        summoning: bool,
        locked: bool,
        history: &[(i64, String)],
    ) -> Option<Command> {
        // SAFETY: 菜单句柄在本函数内创建并销毁；窗口句柄由宿主提供且有效。
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            let _ = AppendMenuW(menu, MF_STRING, CMD_PANEL, w!("控制面板…"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_NEW, w!("新建收纳盒"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_RESTORE_ALL, w!("全部还原…"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_RECOVER, w!("从备份找回…"));
            let state = if resident {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            let _ = AppendMenuW(menu, state, CMD_RESIDENT, w!("桌面常驻"));
            let check = if locked { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(
                menu,
                MF_STRING | check,
                CMD_LAYOUT_LOCK,
                w!("锁定全部桌面组件"),
            );
            // 子菜单由父菜单统一销毁，序号只在本次弹出期间映射到稳定记录。
            use windows::Win32::UI::WindowsAndMessaging::{MF_GRAYED, MF_POPUP};
            if history.is_empty() {
                let _ = AppendMenuW(menu, MF_GRAYED, 100, w!("撤销布局（暂无可用记录）"));
            } else {
                let _ = AppendMenuW(menu, MF_STRING, 100, w!("撤销上次布局更改"));
                if let Ok(sub) = CreatePopupMenu() {
                    for (n, (_, stamp)) in history.iter().enumerate() {
                        let title =
                            windows::core::HSTRING::from(format!("{} 步前  {}", n + 1, stamp));
                        let _ = AppendMenuW(sub, MF_STRING, 100 + n, PCWSTR(title.as_ptr()));
                    }
                    if AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("布局历史（仅恢复布局）"))
                        .is_err()
                    {
                        let _ = DestroyMenu(sub);
                    }
                }
            }
            let _ = AppendMenuW(menu, MF_STRING, CMD_APPEARANCE, w!("外观、快捷键与备份…"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW_ALL, w!("显示全部"));
            if summoning {
                let _ = AppendMenuW(menu, MF_STRING, CMD_DISMISS, w!("收回"));
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("退出"));

            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let picked = TrackPopupMenu(
                menu,
                TPM_RETURNCMD
                    | TPM_RIGHTBUTTON
                    | TPM_NONOTIFY
                    | TRACK_POPUP_MENU_FLAGS(TPM_NOACTIVATE_RAW),
                point.x,
                point.y,
                Some(0),
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            match picked.0 as usize {
                n if n >= 100 => history
                    .get(n - 100)
                    .map(|entry| Command::LayoutHistory(entry.0)),
                CMD_PANEL => Some(Command::Panel),
                CMD_NEW => Some(Command::NewBox),
                CMD_RESTORE_ALL => Some(Command::RestoreAll),
                CMD_RECOVER => Some(Command::Recover),
                CMD_RESIDENT => Some(Command::ToggleResident),
                CMD_LAYOUT_LOCK => Some(Command::ToggleLayoutLock),
                CMD_SHOW_ALL => Some(Command::ShowAll),
                CMD_DISMISS => Some(Command::Dismiss),
                CMD_APPEARANCE => Some(Command::Appearance),
                CMD_QUIT => Some(Command::Quit),
                _ => None,
            }
        }
    }
}

impl Drop for Tray {
    /// 进程退出前移除图标，避免任务栏留下失效图标。
    fn drop(&mut self) {
        self.remove();
    }
}

/// 从当前程序加载共享图标，资源缺失时保留系统图标作为后备。
pub(super) fn app_icon(small: bool) -> windows::Win32::UI::WindowsAndMessaging::HICON {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;
    // 安全：资源编号与 rc 文件一致，共享句柄由系统管理。
    unsafe {
        let size = GetSystemMetrics(if small { SM_CXSMICON } else { SM_CXICON });
        GetModuleHandleW(None)
            .and_then(|module| {
                LoadImageW(
                    Some(module.into()),
                    windows::core::PCWSTR(101usize as *const u16),
                    IMAGE_ICON,
                    size,
                    size,
                    LR_SHARED,
                )
            })
            .map(|handle| HICON(handle.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
    }
}

/// x86 的托盘结构体按单字节对齐。在独立数组中编码后整体赋值，避免借用未对齐的字段。
fn tray_text<const N: usize>(text: &str) -> [u16; N] {
    let mut buffer = [0; N];
    let mut used = 0;
    for ch in text.chars() {
        // 保留终止符，截断长通知时不拆开代理对。
        if used + ch.len_utf16() >= N {
            break;
        }
        used += ch.encode_utf16(&mut buffer[used..]).len();
    }
    buffer
}

#[test]
fn tray_text_keeps_terminator_and_whole_characters() {
    assert_eq!(tray_text::<3>("A😀"), [65, 0, 0]);
    assert_eq!(tray_text::<4>("A😀B"), [65, 0xd83d, 0xde00, 0]);
}
