//! 桌面层级与临时前置。
//!
//! 盒子平时常驻在桌面层（HWND_BOTTOM），普通窗口可以盖住它；
//! 需要临时查看时切到置顶（HWND_TOPMOST）并显示；
//! 退出前置时先显式移除置顶，再恢复层级或隐藏。
//! 所有切换都带 SWP_NOACTIVATE：不抢焦点，也不移动、不缩放。

use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IsWindowVisible, SW_HIDE, SWP_HIDEWINDOW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow,
};

/// 盒子的三种层级状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// 常驻桌面层：贴在所有普通窗口之下，可被任意窗口盖住。
    Resident,
    /// 临时前置：置顶显示，供用户临时查看，不抢焦点。
    Temporary,
    /// 隐藏：不出现在桌面上。
    Hidden,
}

impl Layer {
    /// 按序号取层级，供消息参数使用：0 常驻、1 临时前置、2 隐藏。
    pub fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Resident),
            1 => Some(Self::Temporary),
            2 => Some(Self::Hidden),
            _ => None,
        }
    }
}

/// 把一扇窗口切到指定层级。
///
/// 位置与尺寸始终保持不变；三种切换都不激活窗口，
/// 因此不会把焦点从用户当前应用上夺走。
pub fn apply_layer(hwnd: HWND, layer: Layer) -> Result<()> {
    // 只调层级与可见性，位置尺寸一律不动；SWP_NOACTIVATE 保证不抢焦点。
    // 层级管理器已明确指定目标层级，跳过系统拖动的置前拦截，确保撤销置顶也能生效。
    let keep = SWP_NOMOVE
        | SWP_NOSIZE
        | SWP_NOACTIVATE
        | windows::Win32::UI::WindowsAndMessaging::SWP_NOSENDCHANGING;
    match layer {
        Layer::Temporary => {
            // 已可见的窗口直接置顶会偶发不生效：系统可能还没处理完它的首次呈现，
            // 反复提交也一样。实测先撤掉置顶并隐藏，再连同显示一起置顶，总是生效；
            // 窗口不抢焦点，隐藏与显示落在同一轮消息里。
            // SAFETY: 只查询可见性，句柄由调用方保证有效。
            if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                // SAFETY: 句柄有效，只调层级与可见性，位置尺寸保持。
                unsafe {
                    SetWindowPos(
                        hwnd,
                        Some(HWND_NOTOPMOST),
                        0,
                        0,
                        0,
                        0,
                        keep | SWP_HIDEWINDOW,
                    )
                }
                .context("前置前撤下窗口失败")?;
            }
            // 临时前置：置顶并显示，窗口内容原位呈现。
            // SAFETY: 调用方保证句柄有效；flags 不含移动与缩放，位置尺寸保持。
            unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, keep | SWP_SHOWWINDOW) }
                .context("临时前置失败")?;
        }
        Layer::Resident => {
            // 退出前置：先显式移除置顶，再回到桌面层（普通窗口可以盖住盒子）。
            // SAFETY: 同上，句柄有效且只调层级。
            unsafe { SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, keep) }
                .context("移除置顶失败")?;
            // 安全：常驻可能刚从隐藏恢复，落到底层时同时显示且不抢焦点。
            unsafe { SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, keep | SWP_SHOWWINDOW) }
                .context("回到桌面层失败")?;
        }
        Layer::Hidden => {
            // 隐藏前同样先移除置顶，避免隐藏的窗口仍留在置顶层。
            // SAFETY: 同上，句柄有效且只调层级。
            unsafe { SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, keep) }
                .context("移除置顶失败")?;
            // SAFETY: 句柄有效，隐藏不改变位置尺寸。
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::host::{Host, WindowId};
    use tempfile::tempdir;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GWL_EXSTYLE, GetWindowLongW, GetWindowRect, MSG, PM_REMOVE, PeekMessageW,
        TranslateMessage, WS_EX_TOPMOST,
    };

    /// 是否带 WS_EX_TOPMOST。
    fn topmost(hwnd: HWND) -> bool {
        // SAFETY: 只读取窗口扩展样式，句柄由本用例创建且有效。
        let style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
        style as u32 & WS_EX_TOPMOST.0 != 0
    }

    /// 是否可见。
    fn visible(hwnd: HWND) -> bool {
        // SAFETY: 只查询可见性。
        unsafe { IsWindowVisible(hwnd) }.as_bool()
    }

    /// 窗口外框（left, top, right, bottom），用来验证切换不改位置尺寸。
    fn frame(hwnd: HWND) -> (i32, i32, i32, i32) {
        let mut rect = RECT::default();
        // SAFETY: rect 在栈上有效，句柄由本用例创建且有效。
        unsafe { GetWindowRect(hwnd, &mut rect) }.unwrap();
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    /// 泵一会儿消息，让系统把窗口与合成资源处理完。
    fn settle(millis: u64) {
        let start = std::time::Instant::now();
        let mut msg = MSG::default();
        while start.elapsed() < std::time::Duration::from_millis(millis) {
            // SAFETY: 标准消息泵，msg 在栈上有效。
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// 等待置顶样式变成期望值，未生效时重新提交一次。
    fn wait_topmost(hwnd: HWND, want: bool, layer: Layer) -> bool {
        for _ in 0..20 {
            if topmost(hwnd) == want {
                return true;
            }
            apply_layer(hwnd, layer).unwrap();
            settle(50);
        }
        false
    }

    #[test]
    fn p04_layer() {
        let root = tempdir().unwrap();
        let mut host = Host::start(root.path()).unwrap();

        // 一扇可见、一扇隐藏的盒窗。
        let shown = host
            .create_box(WindowId(1), 100, 120, 320, 200, Box::new(|_, _, _, _| None))
            .unwrap();
        let hidden = host
            .create_box(WindowId(2), 460, 120, 320, 200, Box::new(|_, _, _, _| None))
            .unwrap();
        apply_layer(hidden, Layer::Hidden).unwrap();
        assert!(visible(shown));
        assert!(!visible(hidden));
        let before = [frame(shown), frame(hidden)];

        // 前置：两扇窗都原位可见且置顶。
        settle(400);
        for hwnd in [shown, hidden] {
            apply_layer(hwnd, Layer::Temporary).unwrap();
        }
        assert!(visible(shown));
        assert!(visible(hidden));
        assert!(
            wait_topmost(shown, true, Layer::Temporary),
            "前置后可见窗应置顶"
        );
        assert!(
            wait_topmost(hidden, true, Layer::Temporary),
            "前置后隐藏窗应置顶"
        );
        assert_eq!([frame(shown), frame(hidden)], before);

        // 退出前置：两扇窗都撤销置顶，只剩第一扇可见，位置尺寸不变。
        apply_layer(shown, Layer::Resident).unwrap();
        apply_layer(hidden, Layer::Hidden).unwrap();
        assert!(
            wait_topmost(shown, false, Layer::Resident),
            "收回后可见窗不应置顶"
        );
        assert!(
            wait_topmost(hidden, false, Layer::Hidden),
            "收回后隐藏窗不应置顶"
        );
        assert!(visible(shown));
        assert!(!visible(hidden));
        assert_eq!([frame(shown), frame(hidden)], before);
    }
}
