//! 详情页只保存当前可见的界面快照，所有写入先提交到常驻配置。
use super::*;
use crate::model::{BoxState, Kind, Target};
use crate::win::drop_target;
use anyhow::{Context, ensure};
const VISIBLE: i32 = 4;
pub(super) const SIZES: [u8; 4] = [56, 40, 28, 20];
pub(super) struct Detail {
    pub state: BoxState,
    pub paths: crate::session::Paths,
    pub icon: u8,
    pub pixels: u32,
}
thread_local! {
    pub(super) static CURRENT:RefCell<Option<Detail>>=const{RefCell::new(None)};
    static REGISTERED:RefCell<Option<(HWND,HWND,String)>>=const{RefCell::new(None)};
}
pub(super) fn detach() {
    if let Some((child, list, _)) = REGISTERED.take() {
        drop_target::revoke(list);
        drop_target::revoke(child);
    }
    CURRENT.take();
    APP.with(|cell| {
        if let Ok(mut app) = cell.try_borrow_mut()
            && let Some(a) = app.as_mut()
            && let Some(icons) = a.icons.as_mut()
        {
            icons.show(DETAIL_VIEW, &a.paths, &[], 0);
        }
    });
}
pub(super) fn sync(h: HWND) {
    if TAB.get() != 190 {
        if CURRENT.with_borrow(Option::is_some) {
            detach();
        }
        return;
    }
    let Some(id) = selected(h) else {
        detach();
        return;
    };
    // 安全：控件和拖放目标只在当前 STA 操作。
    unsafe {
        let Ok(child) = GetDlgItem(Some(h), 191) else {
            return;
        };
        let Ok(list) = GetDlgItem(Some(h), 190) else {
            return;
        };
        let px = windows::Win32::UI::HiDpi::GetDpiForWindow(h);
        let pixels = (px * 20 / 96).max(1);
        let Some(data) = APP.with_borrow(|s| {
            let a = s.as_ref()?;
            let state = a.base.box_by_id(&id)?.clone();
            Some(Detail {
                icon: state.icon_dip.unwrap_or(a.base.appearance.icon_dip),
                state,
                paths: a.paths.clone(),
                pixels,
            })
        }) else {
            detach();
            return;
        };
        if !REGISTERED.with_borrow(|old| {
            old.as_ref()
                .is_some_and(|(w, _, k)| *w == child && *k == id)
        }) {
            detach();
            match drop_target::register_at(child, &id, true) {
                Ok(()) => {
                    // 文件区和底部卡片都能投放，不要求精确命中某行。
                    if let Err(e) = drop_target::register_at(list, &id, true) {
                        message(h, &format!("请拖到底部卡片：{e}"));
                    }
                    REGISTERED.replace(Some((child, list, id.clone())));
                }
                Err(e) => message(h, &format!("拖入区不可用：{e}")),
            }
        }
        let n = data.state.items.len();
        let fixed = data.state.fixed_grid;
        SendDlgItemMessageW(h, 132, TBM_SETPOS, WPARAM(1), LPARAM(data.icon as isize));
        // 固定格数的加减按钮到达边界时禁用，避免点击后看起来没有反应。
        let (cols, rows) = grid(&data.state, data.icon);
        for cmd in 202..=205 {
            if let Ok(btn) = GetDlgItem(Some(h), cmd) {
                let _ = ShowWindow(btn, if fixed { SW_SHOWNA } else { SW_HIDE });
                let enabled = match cmd {
                    202 => cols > 1,
                    203 => cols < 24,
                    204 => rows > 1,
                    _ => rows < 16,
                };
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(btn, enabled);
            }
        }
        // 跨盒切换时重置首行和选中项，避免误操作新盒内的同序号文件。
        let same = CURRENT.with_borrow(|v| v.as_ref().is_some_and(|d| d.state.id == id));
        let old = SendMessageW(list, LB_GETTOPINDEX, None, None).0;
        let selection = SendMessageW(list, LB_GETCURSEL, None, None).0;
        SendMessageW(list, LB_RESETCONTENT, None, None);
        CURRENT.replace(Some(data));
        let mut r = windows::Win32::Foundation::RECT::default();
        let _ = GetClientRect(list, &mut r);
        SendMessageW(
            list,
            LB_SETITEMHEIGHT,
            None,
            Some(LPARAM((r.bottom / VISIBLE).max(1) as isize)),
        );
        CURRENT.with_borrow(|v| {
            if let Some(d) = v {
                for it in &d.state.items {
                    let name = HSTRING::from(it.name.as_str());
                    SendMessageW(
                        list,
                        LB_ADDSTRING,
                        None,
                        Some(LPARAM(name.as_ptr() as isize)),
                    );
                }
            }
        });
        if same && selection >= 0 && (selection as usize) < n {
            SendMessageW(list, LB_SETCURSEL, Some(WPARAM(selection as usize)), None);
        }
        if same && old > 0 {
            SendMessageW(list, LB_SETTOPINDEX, Some(WPARAM(old as usize)), None);
        }
        request_icons(h);
    }
}
/// 复用 Shell STA 的图标缓存，仅加载文件列表可见行。
pub(super) fn request_icons(h: HWND) {
    // 安全：读取原生列表滚动后的首行。
    let start = unsafe {
        SendDlgItemMessageW(h, 190, LB_GETTOPINDEX, WPARAM(0), LPARAM(0))
            .0
            .max(0) as usize
    };
    CURRENT.with_borrow(|v| {
        if let Some(d) = v {
            let rows = &d.state.items[start.min(d.state.items.len())..];
            APP.with_borrow_mut(|s| {
                if let Some(icons) = s.as_mut().and_then(|a| a.icons.as_mut()) {
                    icons.show(
                        DETAIL_VIEW,
                        &d.paths,
                        &rows[..rows.len().min(VISIBLE as usize)],
                        d.pixels,
                    );
                }
            });
        }
    });
}
pub(super) fn grid(b: &BoxState, size: u8) -> (i32, i32) {
    let g = crate::ui::grid::Grid::configured(
        b.layout.width,
        b.layout.height,
        96,
        0,
        0,
        size,
        b.filenames,
    )
    .hide_header(b.hide_title);
    let (cols, rows) = g.capacity();
    (cols as i32, rows.max(1) as i32)
}
pub(super) fn edit(h: HWND, cmd: usize, custom: Option<u8>) -> Result<()> {
    let id = selected(h).context("请选择收纳盒")?;
    if cmd == 200 {
        popup::show(h, &id, true)?;
        return Ok(());
    }
    if cmd == 201 {
        popup::show(h, &id, false)?;
        return Ok(());
    }
    ensure!(!drop_target::busy(), "正在移入，请稍后操作");
    APP.with_borrow_mut(|s| -> Result<()> {
        let a = s.as_mut().context("应用不可用")?;
        ensure!(
            !a.read_only && !a.session.summoning(),
            "请先结束临时唤出并确认配置可写"
        );
        let mut next = a.base.clone();
        let default = next.appearance.icon_dip;
        let b = next.box_mut(&id).context("收纳盒不存在")?;
        let old = b.icon_dip.unwrap_or(default);
        let (mut cols, mut rows) = grid(b, old);
        match cmd {
            192..=195 => b.icon_dip = Some(SIZES[cmd - 192]),
            132 => b.icon_dip = custom,
            196 => b.fixed_grid = false,
            197 if !b.fixed_grid => {
                b.fixed_grid = true;
                cols = 8;
                rows = 2;
            }
            197 => {}
            198 => b.classic = !b.classic,
            199 => {
                b.alphabetical = !b.alphabetical;
                if b.alphabetical {
                    b.sort_names();
                }
            }
            202 => cols -= 1,
            203 => cols += 1,
            204 => rows -= 1,
            205 => rows += 1,
            _ => return Ok(()),
        }
        if b.fixed_grid {
            let size = b.icon_dip.unwrap_or(old);
            resize_grid(b, size, cols, rows);
        }
        crate::store::save(&a.paths, &next)?;
        a.base = next;
        Ok(())
    })?;
    super::super::refresh_styles();
    super::super::refresh_layers();
    refresh();
    Ok(())
}
/// 删除映射只解除引用；已保管的原件或旧快捷方式经确认后还原到桌面。
pub(super) fn file(h: HWND, remove: bool) -> Result<()> {
    // 安全：只取当前列表的行号，后续按稳定 ID 二次核对。
    let row = unsafe { SendDlgItemMessageW(h, 190, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    let (id, item) = CURRENT
        .with_borrow(|d| {
            let b = &d.as_ref()?.state;
            Some((b.id.clone(), b.items.get(row as usize)?.clone()))
        })
        .context("请选择文件")?;
    if !remove {
        return APP.with_borrow(|s| {
            let a = s.as_ref().context("应用不可用")?;
            a.icons
                .as_ref()
                .context("Shell 不可用")?
                .open(crate::win::shell::Open {
                    item,
                    token: a.session.summon_token(),
                })
        });
    }
    let how = if matches!(item.target, Some(Target::Path(_))) {
        "解除映射，保留原件"
    } else {
        "从盒内移除并还原到桌面"
    };
    if !crate::ui::boxes::confirm_action(&format!("确定将「{}」{how}？", item.name)) {
        return Ok(());
    }
    ensure!(!drop_target::busy(), "正在移入，请稍后操作");
    APP.with_borrow_mut(|s| -> Result<()> {
        let a = s.as_mut().context("应用不可用")?;
        ensure!(
            !a.read_only
                && a.base
                    .box_by_id(&id)
                    .is_some_and(|b| b.items.contains(&item)),
            "条目已改变或只读"
        );
        crate::restore::one(&a.paths, &mut a.base, &item.id)?;
        Ok(())
    })?;
    super::super::repaint_box(&id);
    refresh();
    Ok(())
}
pub(super) fn kind(k: Kind) -> &'static str {
    match k {
        Kind::Mapped => "映射",
        Kind::Managed => "普通",
        Kind::Legacy => "快捷方式",
    }
}

/// 为行列按钮和文件名切换统一计算固定格子的实际尺寸。
pub(super) fn resize_grid(b: &mut BoxState, size: u8, cols: i32, rows: i32) {
    let g = crate::ui::grid::Grid::configured(320, 200, 96, 0, 0, size, b.filenames);
    b.layout.circular = false;
    b.layout.width = 16 + g.cell_w as i32 * cols.clamp(1, 24);
    b.layout.height =
        16 + if b.hide_title {
            0
        } else {
            crate::ui::grid::HEADER as i32
        } + g.cell_h as i32 * rows.clamp(1, 16);
}

use windows::Win32::Foundation::RECT;

/// 按参考图以约三行的占比缩放滑块，首尾两行分别贴齐轨道两端。
fn thumb(track: RECT, count: i32, first: i32) -> Option<(RECT, RECT, i32)> {
    let max = count - VISIBLE;
    if max <= 0 {
        return None;
    }
    let height = track.bottom - track.top;
    let size = (height * (VISIBLE - 1) / count)
        .max((track.right - track.left) * 2)
        .min(height);
    let top = track.top + ((height - size) as i64 * first.clamp(0, max) as i64 / max as i64) as i32;
    Some((
        track,
        RECT {
            top,
            bottom: top + size,
            ..track
        },
        max,
    ))
}

pub(super) fn first(h: HWND) -> i32 {
    // 安全：只读取本面板原生列表当前首行，绘制与命中共用该值。
    unsafe {
        SendDlgItemMessageW(h, 190, LB_GETTOPINDEX, WPARAM(0), LPARAM(0))
            .0
            .max(0) as i32
    }
}

pub(super) fn rail(h: HWND) -> Option<(RECT, RECT, i32)> {
    let count = CURRENT.with_borrow(|v| v.as_ref().map_or(0, |d| d.state.items.len() as i32));
    thumb(paint::area(h, 451, 122, 457, 208), count, first(h))
}

pub(super) fn scroll_to(h: HWND, row: i32) {
    if let Some((_, _, max)) = rail(h) {
        // 安全：仅同步改变当前列表的可见区域，不修改文件选择。
        unsafe {
            SendDlgItemMessageW(
                h,
                190,
                LB_SETTOPINDEX,
                WPARAM(row.clamp(0, max) as usize),
                LPARAM(0),
            );
        }
        request_icons(h);
        invalidate_thumb(h);
    }
}

pub(super) fn invalidate_thumb(h: HWND) {
    let track = paint::area(h, 450, 121, 459, 209);
    // 安全：矩形属于面板客户区，只擦除滑块所在窄条。
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(h), Some(&track), true);
    }
}

pub(super) fn wheel(h: HWND, lines: i32) {
    scroll_to(h, first(h) - lines * 3);
}

#[test]
fn panel_layout_tests_file_thumb() {
    for scale in [1, 2, 3] {
        let track = RECT {
            left: 0,
            right: 12 * scale,
            top: 10,
            bottom: 10 + 200 * scale,
        };
        assert!(thumb(track, 4, 0).is_none());
        for count in [5, 10, 10000] {
            let (_, start, max) = thumb(track, count, 0).unwrap();
            assert_eq!(start.top, track.top);
            assert_eq!(thumb(track, count, max).unwrap().1.bottom, track.bottom);
            assert!(start.bottom - start.top >= 24 * scale);
        }
    }
}
