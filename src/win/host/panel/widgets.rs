//! 内置小组件仅在启用时创建非激活窗口。计时器与绘制均留在窗口线程。
use super::*;
use anyhow::Context;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub at: Instant,
    pub cpu: Option<u32>,
    pub memory: Option<(u32, f64, f64)>,
}
use windows::Win32::{
    Foundation::FILETIME,
    Graphics::Gdi::*,
    System::{
        SystemInformation::{GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};

const KEYS: [&str; 2] = ["plugin_clock", "plugin_meter"];
thread_local! {
    // 筛选只在当前面板生效，不写入常驻配置。
    pub(super) static MINE:Cell<bool>=const{Cell::new(false)};
    static HISTORY:RefCell<VecDeque<Sample>>=const{RefCell::new(VecDeque::new())};
    static WINDOWS:Cell<[Option<HWND>;2]>=const{Cell::new([None,None])};
    static LAST:Cell<Option<(u64,u64)>>=const{Cell::new(None)};
    static CPU:Cell<Option<u64>>=const{Cell::new(None)};
}

pub(super) fn enabled(i: usize) -> bool {
    WINDOWS.get()[i].is_some()
}

pub(super) fn count() -> usize {
    handles().count()
}

/// 同一行号决定卡片和对应按钮的位置，筛选后自动补齐空行。
pub(super) fn row(i: usize) -> Option<i32> {
    if MINE.get() && !enabled(i) {
        return None;
    }
    let before = (0..i).filter(|&j| !MINE.get() || enabled(j)).count();
    Some(84 + 66 * before as i32)
}

pub(super) fn labels(h: HWND) {
    // 安全：面板同步复制标题，计数也可由辅助功能读取。
    unsafe {
        let _ = SetDlgItemTextW(h, 235, &HSTRING::from(format!("我的插件   {}", count())));
    }
    for i in 0..2 {
        let label = if enabled(i) { "停用" } else { "启用" };
        // 安全：子控件归本面板所有，文本同步复制。
        unsafe {
            let _ = SetDlgItemTextW(h, 231 + i as i32, &HSTRING::from(label));
        }
    }
}

pub(in crate::win::host) fn load(p: &crate::session::Paths) -> Result<()> {
    // 未打开控制面板时也沿用用户保存的主题。
    APP.with_borrow(|slot| {
        if let Some(app) = slot {
            MODE.set(app.base.appearance.theme)
        }
    });
    let conn = crate::db::Database::reader(p)?;
    for (i, key) in KEYS.iter().enumerate() {
        if conn
            .prepare("SELECT 1 FROM settings WHERE key=? AND value_type=1 AND value=1")?
            .exists([key])?
        {
            show(i)?;
        }
    }
    Ok(())
}

pub(super) fn toggle(i: usize) -> Result<()> {
    let p = APP
        .with_borrow(|s| s.as_ref().filter(|a| !a.read_only).map(|a| a.paths.clone()))
        .context("数据只读")?;
    let on = !enabled(i);
    if on {
        show(i)?;
    }
    let result = crate::db::delta::write(&p, |tx| {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES(?,?,1,CAST(unixepoch('subsec')*1000 AS INTEGER))
            ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",rusqlite::params![KEYS[i],on])?;
        Ok(())
    });
    // 启用写入失败时撤回新窗口；停用需要在提交成功后再关闭。
    if (on && result.is_err()) || (!on && result.is_ok()) {
        close(i);
    }
    result
}

fn close(i: usize) {
    let mut windows = WINDOWS.get();
    if let Some(hwnd) = windows[i].take() {
        WINDOWS.set(windows);
        // 安全：窗口仅由当前 STA 创建与销毁，销毁同时释放窗口计时器。
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    if i == 1 {
        HISTORY.with_borrow_mut(|v| v.clear());
        LAST.set(None);
        CPU.set(None);
    }
}
pub(in crate::win::host) fn shutdown() {
    close(0);
    close(1);
}

/// 新盒与桌面组件共享避让区域，实际窗口位置随用户拖动更新。
pub(in crate::win::host) fn handles() -> impl Iterator<Item = HWND> {
    WINDOWS.get().into_iter().flatten()
}

pub(in crate::win::host) fn occupied() -> Vec<crate::win::monitor::Rect> {
    WINDOWS
        .get()
        .into_iter()
        .flatten()
        .filter_map(|h| {
            let mut r = windows::Win32::Foundation::RECT::default();
            // 安全：仅查询本线程的小组件窗口。
            unsafe {
                GetWindowRect(h, &mut r).ok()?;
            }
            Some(crate::win::monitor::Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            })
        })
        .collect()
}

fn show(i: usize) -> Result<()> {
    if enabled(i) {
        return Ok(());
    }
    let mut base = APP
        .with_borrow(|s| s.as_ref().map(|a| a.base.clone()))
        .context("未启动")?;
    let id = base.create_box("小组件")?;
    let l = &mut base.box_mut(&id).unwrap().layout;
    l.width = 320;
    l.height = if i == 0 { 164 } else { 228 };
    super::super::place_new_box(&mut base, &id)?;
    let l = &base.box_by_id(&id).unwrap().layout;
    let r = crate::win::monitor::resolve(&crate::win::monitor::enumerate(), l)
        .context("没有可用屏幕")?
        .rect;
    // 安全：资源 106 创建在当前 STA，传入小组件编号而非借用指针。始终置底且不激活。
    unsafe {
        let h = CreateDialogParamW(
            Some(instance()),
            PCWSTR(106usize as _),
            None,
            Some(proc),
            LPARAM(i as isize),
        )?;
        let mut windows = WINDOWS.get();
        windows[i] = Some(h);
        WINDOWS.set(windows);
        if let Err(e) = SetWindowPos(
            h,
            Some(HWND_BOTTOM),
            r.left,
            r.top,
            r.width(),
            r.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOSENDCHANGING,
        ) {
            close(i);
            return Err(e.into());
        }
        if let Err(e) = paint::widget(h, None, values(i)) {
            close(i);
            return Err(e);
        }
        if SetTimer(Some(h), 1, if i == 0 { 1000 } else { 2000 }, None) == 0 {
            close(i);
            anyhow::bail!("不能启动刷新计时器");
        }
        Ok(())
    }
}

/// CPU 利用率按两次采样间的忙碌时间计算。系统计数回退时从下一次采样重新开始。
fn sample() {
    let mut times = [FILETIME::default(); 3];
    let [idle, kernel, user] = &mut times;
    // 安全：三个输出参数独立可写，调用结束前始终有效。
    if unsafe { GetSystemTimes(Some(idle), Some(kernel), Some(user)) }.is_err() {
        LAST.set(None);
        CPU.set(None);
        return;
    }
    let [idle, kernel, user] =
        times.map(|t| ((t.dwHighDateTime as u64) << 32) | u64::from(t.dwLowDateTime));
    let total = kernel + user;
    CPU.set(LAST.replace(Some((idle, total))).and_then(|(old, last)| {
        let interval = total.checked_sub(last)?;
        let busy = interval.checked_sub(idle.checked_sub(old)?)?;
        (interval > 0).then(|| (busy as f64 * 100. / interval as f64).round() as u64)
    }));
}

#[cfg(test)]
#[test]
fn polish_counter_reset() {
    // 模拟空闲计数器回退，不应显示虚假的满载。
    LAST.set(Some((u64::MAX, 0)));
    sample();
    assert_eq!(CPU.get(), None);
}

/// 每次定时采样只记录一次，按真实时间淘汰过期数据，重绘不补造历史。
fn record() {
    sample();
    let mut m = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // 安全：长度与结构类型匹配，输出仅在调用成功后读取。
    let memory = unsafe { GlobalMemoryStatusEx(&mut m) }.ok().map(|_| {
        let gib = 1073741824.;
        (
            m.dwMemoryLoad,
            m.ullTotalPhys.saturating_sub(m.ullAvailPhys) as f64 / gib,
            m.ullTotalPhys as f64 / gib,
        )
    });
    let at = Instant::now();
    HISTORY.with_borrow_mut(|v| {
        while v
            .front()
            .is_some_and(|old| at.duration_since(old.at).as_secs_f32() > 60.)
        {
            v.pop_front();
        }
        v.push_back(Sample {
            at,
            cpu: CPU.get().map(|v| v as u32),
            memory,
        });
    });
}

/// 时钟取本地时间，监控界面的数值、曲线与圆环共用相同快照。
pub(super) enum Reading {
    Clock(windows::Win32::Foundation::SYSTEMTIME),
    Meter(VecDeque<Sample>),
}
fn values(i: usize) -> Reading {
    if i == 0 {
        // 安全：系统直接返回本地时间，不涉及外借指针。
        Reading::Clock(unsafe { GetLocalTime() })
    } else {
        Reading::Meter(HISTORY.with_borrow(Clone::clone))
    }
}

unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    // 安全：仅使用系统回调期间有效的窗口和绘制 DC，窗口私有数据只存 0 或 1。
    unsafe {
        match msg {
            WM_INITDIALOG => {
                SetWindowLongPtrW(h, GWLP_USERDATA, l.0 as _);
                let _ = SetWindowTextW(
                    h,
                    if l.0 == 0 {
                        w!("DeskCaddy · 桌面时钟")
                    } else {
                        record();
                        w!("DeskCaddy · 性能监控")
                    },
                );
                1
            }
            WM_MOVING if l.0 != 0 => {
                // 安全：仅在移动回调中读写系统建议的位置，不保存指针。
                super::super::alignment::moving(
                    h,
                    &mut *(l.0 as *mut windows::Win32::Foundation::RECT),
                );
                1
            }
            WM_EXITSIZEMOVE | WM_CANCELMODE | WM_CAPTURECHANGED | WM_DESTROY => {
                super::super::alignment::clear();
                0
            }
            WM_WINDOWPOSCHANGING => {
                super::super::keep_on_desktop(l);
                0
            }
            WM_MOUSEACTIVATE => {
                SetWindowLongPtrW(
                    h,
                    WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32),
                    MA_NOACTIVATE as _,
                );
                1
            }
            WM_DPICHANGED if l.0 != 0 => {
                // 安全：只在系统 DPI 回调期间读取建议矩形，不保存其地址。
                let rect = *(l.0 as *const windows::Win32::Foundation::RECT);
                let _ = SetWindowPos(
                    h,
                    Some(HWND_BOTTOM),
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOACTIVATE | SWP_NOSENDCHANGING,
                );
                let _ = paint::widget(
                    h,
                    None,
                    values(GetWindowLongPtrW(h, GWLP_USERDATA) as usize),
                );
                1
            }
            WM_NCHITTEST => {
                SetWindowLongPtrW(
                    h,
                    WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32),
                    HTCAPTION as _,
                );
                1
            }
            WM_TIMER => {
                if GetWindowLongPtrW(h, GWLP_USERDATA) == 1 {
                    record();
                }
                let _ = paint::widget(
                    h,
                    None,
                    values(GetWindowLongPtrW(h, GWLP_USERDATA) as usize),
                );
                1
            }
            // 分层窗口由系统保留上次提交的完整位图，打印使用同一绘制路径。
            WM_ERASEBKGND => 1,
            WM_PRINT | WM_PRINTCLIENT => {
                let _ = paint::widget(
                    h,
                    Some(HDC(w.0 as _)),
                    values(GetWindowLongPtrW(h, GWLP_USERDATA) as usize),
                );
                1
            }
            WM_CLOSE => 1,
            _ => 0,
        }
    }
}
