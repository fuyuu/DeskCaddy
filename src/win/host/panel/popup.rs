//! 详情标题的改名和更多菜单。按盒 ID 操作，切页或失焦后关闭。
use super::*;
#[cfg(test)]
pub(in crate::win::host) fn handle() -> Option<HWND> {
    OPEN.get()
}
use crate::win::host;
use anyhow::{Context, ensure};
use windows::Win32::{Foundation::RECT, Graphics::Gdi::*, UI::Input::KeyboardAndMouse::SetFocus};
thread_local! {
    static OPEN:Cell<Option<HWND>>=const{Cell::new(None)};
    static ID:RefCell<String>=const{RefCell::new(String::new())};
}
pub(in crate::win::host) fn box_option(id: &str, cmd: usize, name: Option<&str>) -> Result<()> {
    ensure!(!crate::win::drop_target::busy(), "文件移入中，请稍后操作");
    if cmd == 225 {
        host::run_box_action(Some(id), true, None);
        if let Some(h) = window() {
            navigate(h, 171);
        }
        return Ok(());
    }
    host::finish_all_folds();
    APP.with_borrow_mut(|s| -> Result<()> {
        let a = s.as_mut().context("应用不可用")?;
        ensure!(!a.read_only, "当前配置只读");
        let mut next = a.base.clone();
        let default = next.appearance.icon_dip;
        let b = next.box_mut(id).context("收纳盒已不存在")?;
        match cmd {
            220 => b.hidden = !b.hidden && a.base.resident && !a.session.gesture_hidden(),
            221 => b.layout.locked = !b.layout.locked,
            222 => {
                // 以控制面板所在屏的工作区为准，找不到面板时回退到主屏。
                let screens = host::monitor::enumerate();
                let mut rect = RECT::default();
                // 安全：只读取当前线程持有的面板边界。
                if let Some(h) = window() {
                    unsafe {
                        GetWindowRect(h, &mut rect)?;
                    }
                }
                let monitor = screens
                    .iter()
                    .max_by_key(|m| {
                        (
                            m.work.overlap(&host::Rect {
                                left: rect.left,
                                right: rect.right,
                                top: rect.top,
                                bottom: rect.bottom,
                            }),
                            m.primary,
                        )
                    })
                    .context("没有可用显示器")?;
                let scale = host::monitor::scale(monitor.dpi);
                let l = &mut b.layout;
                let (w, h) = if l.circular {
                    (l.diameter, l.diameter)
                } else {
                    (l.width, l.height)
                };
                l.screen = monitor.id.clone();
                l.x = (((monitor.work.width() as f64 / scale).round() as i32 - w) / 2).max(0);
                l.y = (((monitor.work.height() as f64 / scale).round() as i32
                    - if l.collapsed { 36 } else { h })
                    / 2)
                .max(0);
                b.hidden = false;
            }
            223 | 224 => {
                let size = b.icon_dip.unwrap_or(default);
                let (cols, rows) = detail::grid(b, size);
                if cmd == 223 {
                    // 无标题时没有展开按钮，先展开再保留原有行列。
                    b.hide_title = !b.hide_title;
                    if b.hide_title {
                        b.layout.collapsed = false;
                    }
                } else {
                    b.filenames = Some(!b.filenames.unwrap_or(size > 32));
                }
                if b.fixed_grid && !b.layout.circular {
                    detail::resize_grid(b, size, cols, rows);
                }
            }
            227 => next.rename(id, name.context("名称为空")?)?,
            _ => return Ok(()),
        }
        if (cmd == 220 || cmd == 222) && next.box_by_id(id).is_some_and(|b| !b.hidden) {
            next.resident = true;
        }
        crate::store::save(&a.paths, &next)?;
        a.base = next;
        if matches!(cmd, 220 | 222) {
            a.session.clear_gesture();
        }
        Ok(())
    })?;
    host::refresh_layers();
    refresh();
    Ok(())
}
pub(super) fn translate(msg: &MSG) -> bool {
    let Some(h) = OPEN.get() else { return false };
    // 安全：仅分发属于当前浮层的键盘消息。
    unsafe {
        if !IsChild(h, msg.hwnd).as_bool() && h != msg.hwnd {
            return false;
        }
        if msg.message == WM_KEYDOWN && msg.wParam.0 == 13 && GetDlgCtrlID(msg.hwnd) == 226 {
            SendMessageW(h, WM_COMMAND, Some(WPARAM(227)), None);
            return true;
        }
        IsDialogMessageW(h, msg).as_bool()
    }
}
pub(super) fn show(owner: HWND, id: &str, rename: bool) -> Result<()> {
    let b = APP
        .with_borrow(|s| s.as_ref()?.base.box_by_id(id).cloned())
        .context("没有选中的收纳盒")?;
    // 安全：资源和回调属于当前进程；所有文本在调用期间有效。
    unsafe {
        if let Some(h) = OPEN.take() {
            DestroyWindow(h)?;
        }
        let mut anchor = RECT::default();
        GetWindowRect(
            GetDlgItem(Some(owner), if rename { 200 } else { 201 })?,
            &mut anchor,
        )?;
        ID.replace(id.to_owned());
        let resource = if rename { 105usize } else { 104 };
        let h = CreateDialogParamW(
            Some(instance()),
            PCWSTR(resource as *const u16),
            Some(owner),
            Some(proc),
            LPARAM(0),
        )?;
        OPEN.set(Some(h));
        let mut r = RECT::default();
        GetClientRect(h, &mut r)?;
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(
            MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST),
            &mut info,
        )
        .ok()?;
        let work = info.rcWork;
        let x = if rename {
            anchor.right + 6
        } else {
            anchor.left - r.right / 2
        };
        let y = if rename {
            (anchor.top + anchor.bottom - r.bottom) / 2
        } else {
            anchor.bottom + 4
        };
        let d = paint::area(h, 0, 0, 11, 10).right;
        let region = CreateRoundRectRgn(0, 0, r.right + 1, r.bottom + 1, d, d);
        if SetWindowRgn(h, Some(region), true) == 0 {
            let _ = DeleteObject(region.into());
        }
        if rename {
            SetDlgItemTextW(h, 226, &HSTRING::from(b.name))?;
            SendDlgItemMessageW(h, 226, ctl::EM_SETLIMITTEXT, WPARAM(100), LPARAM(0));
        } else {
            let size = detail::CURRENT.with_borrow(|s| s.as_ref().map_or(20, |d| d.icon));
            for (i, t) in [
                (
                    220,
                    if b.hidden
                        || APP.with_borrow(|s| {
                            s.as_ref()
                                .is_some_and(|a| !a.base.resident || a.session.gesture_hidden())
                        })
                    {
                        "显示桌面收纳盒"
                    } else {
                        "隐藏桌面收纳盒"
                    },
                ),
                (
                    221,
                    if b.layout.locked {
                        "解锁桌面位置"
                    } else {
                        "锁定桌面位置"
                    },
                ),
                (
                    223,
                    if b.hide_title {
                        "显示名称"
                    } else {
                        "隐藏名称"
                    },
                ),
                (
                    224,
                    if b.filenames.unwrap_or(size > 32) {
                        "隐藏文件名"
                    } else {
                        "显示文件名"
                    },
                ),
            ] {
                SetDlgItemTextW(h, i, &HSTRING::from(t))?;
            }
        }
        SetWindowPos(
            h,
            None,
            x.clamp(work.left, (work.right - r.right).max(work.left)),
            y.clamp(work.top, (work.bottom - r.bottom).max(work.top)),
            0,
            0,
            SWP_NOSIZE | SWP_SHOWWINDOW,
        )?;
        if rename {
            let _ = SetFocus(Some(GetDlgItem(Some(h), 226)?));
            SendDlgItemMessageW(h, 226, ctl::EM_SETSEL, WPARAM(0), LPARAM(-1));
        }
    }
    Ok(())
}
/// 安全：参数仅在 Windows 调用对话框过程时使用，不让异常越过回调边界。
unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    std::panic::catch_unwind(|| unsafe {
        match msg {
            WM_DRAWITEM if l.0 != 0 => {
                paint::draw(&*(l.0 as *const ctl::DRAWITEMSTRUCT));
                1
            }
            WM_ERASEBKGND => {
                paint::floating(h, w);
                1
            }
            WM_CTLCOLOREDIT => paint::field(w, false),
            WM_ACTIVATE if w.0 & 0xffff == 0 => {
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                0
            }
            WM_CLOSE => {
                let _ = DestroyWindow(h);
                1
            }
            WM_NCDESTROY => {
                if OPEN.get() == Some(h) {
                    OPEN.set(None);
                }
                0
            }
            WM_COMMAND if w.0 >> 16 == 0 => {
                let cmd = w.0 & 0xffff;
                if cmd == 2 {
                    let _ = DestroyWindow(h);
                    return 1;
                }
                if !matches!(cmd, 220..=225 | 227) {
                    return 0;
                }
                let mut buf = [0u16; 256];
                let len = if cmd == 227 {
                    GetDlgItemTextW(h, 226, &mut buf)
                } else {
                    0
                };
                let name = String::from_utf16_lossy(&buf[..len as usize]);
                let id = ID.with_borrow(Clone::clone);
                if cmd == 227 && name.trim().is_empty() {
                    return 1;
                }

                // 不在按钮同步通知栈内销毁它的父窗，等消息返回后再释放。
                let _ = ShowWindow(h, SW_HIDE);
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                if let Err(e) = box_option(&id, cmd, Some(&name))
                    && let Some(owner) = window()
                {
                    message(owner, &e.to_string());
                }
                1
            }
            _ => 0,
        }
    })
    .unwrap_or(0)
}
