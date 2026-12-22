//! 右侧滚动区域使用对话框单位，固定标题栏与收纳盒列表不随内容移动。
use super::*;
use windows::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::*,
};
thread_local! {
    pub(super) static OFFSET:Cell<i32>=const{Cell::new(0)};
    static ROWS:RefCell<Vec<(i32,i32)>>=const{RefCell::new(Vec::new())};
    static DRAG:Cell<Option<i32>>=const{Cell::new(None)};
    static WHEEL:Cell<i32>=const{Cell::new(0)};
}
// 每组包含作者资料和紧随其后的仓库卡片，单位与对话框资源一致。
pub(super) const DEVELOPER_TOP: i32 = 226;
pub(super) const GROUP_HEIGHT: i32 = 88;
pub(super) const SOURCE_TOP: i32 = DEVELOPER_TOP + GROUP_HEIGHT + 4;

// 固定标题位于内容区之外，每页按最后一张卡片限制滚动距离。
pub(super) fn end() -> i32 {
    match TAB.get() {
        171 => 345,
        230 if !widgets::MINE.get() => 76 * (widgets::TOTAL as i32 - 2),
        230 => 76 * (widgets::count() as i32 - 2).max(0),
        // 触底时开发者卡片停在标题裁剪线下方，保留完整圆角。
        172 => DEVELOPER_TOP - 65,
        _ => 0,
    }
}
fn belongs(id: i32) -> i32 {
    match id {
        132 | 190..=205 | 208 | 233 => 190,
        231
        | 232
        | 238
        | 239
        | 260
        | 265
        | 270
        | 275 | 280 | 285 | 290 | 295
        | 234..=236
        | 240..=259
        | 261..=264
        | 266..=269
        | 271..=274 | 276..=279 | 281..=284 | 286..=289 | 291..=294 => 230,
        186..=188 => 185,
        177..=179 => 170,
        180..=183 | 214..=216 => 172,
        110 | 174 | 176 => 173,
        _ => 171,
    }
}

/// 首次创建时从原生资源读取布局，保留每个子控件未滚动时的逻辑位置。
pub(super) fn init(h: HWND) {
    OFFSET.set(0);
    WHEEL.set(0);
    let mut rows = Vec::new();
    // 安全：仅查询同一面板已经创建的子控件，不缓存 HWND。
    unsafe {
        let unit = paint::area(h, 0, 0, 0, 256).bottom.max(1);
        for id in [
            120, 121, 122, 130, 131, 132, 133, 134, 135, 136, 137, 111, 112, 113, 114, 115, 116,
            117, 16, 19, 22, 23, 151, 152, 160, 161, 162, 163, 164, 165, 175, 177, 178, 179, 180,
            181, 182, 183, 214, 215, 216, 184, 110, 174, 176, 186, 187, 188, 189, 190, 191, 192,
            193, 194, 195, 196, 197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210,
            211, 212, 213, 231, 232, 233, 234, 235, 236, 237, 240, 241, 242, 243, 244, 245, 246,
            238, 239, 252, 253, 254, 255, 256, 257, 258, 259, 260, 261, 262, 263, 264, 265, 266,
            267, 268, 269, 270, 271, 272, 273, 274, 275, 276, 277, 278, 279, 280, 281, 282, 283, 284, 285, 286, 287, 288, 289, 290, 291, 292, 293, 294, 295, 247, 248, 249, 250, 251,
        ] {
            if let Ok(child) = GetDlgItem(Some(h), id) {
                let mut r = RECT::default();
                if GetWindowRect(child, &mut r).is_err() {
                    continue;
                }
                let mut p = POINT {
                    x: r.left,
                    y: r.top,
                };
                if ScreenToClient(h, &mut p).as_bool() {
                    rows.push((id, (p.y * 256 + unit / 2) / unit));
                }
            }
        }
    }
    ROWS.replace(rows);
    go(h, 0);
}

/// 内容滚到标题栏后裁掉相交部分，防止不可见的按钮截获点击。
pub(super) fn go(h: HWND, pos: i32) {
    let pos = pos.clamp(0, end());
    OFFSET.set(pos);
    let top = paint::area(h, 0, 0, 0, 62).bottom;
    // 安全：系统接管成功设置的裁剪区域，失败时由调用方释放。
    unsafe {
        ROWS.with_borrow(|rows| {
            for &(id, start) in rows {
                let Ok(child) = GetDlgItem(Some(h), id) else {
                    continue;
                };
                // 非当前页控件同时退出键盘导航和命中测试。
                // 隐藏的插件退出键盘导航，按钮始终跟随可见卡片。
                let start = match id {
                    231 | 232 | 238 | 239 | 260 | 265 | 270 | 275 | 280 | 285 | 290 | 295 => {
                        widgets::row(widgets::index(id)).map(|y| y + 10)
                    }
                    240..=259 | 261..=264 | 266..=269 | 271..=274 | 276..=279 | 281..=284 | 286..=289 | 291..=294 => widgets::row(
                        ((id - 240
                            - i32::from(id > 260)
                            - i32::from(id > 265)
                            - i32::from(id > 270)
                            - i32::from(id > 275)
                            - i32::from(id > 280)
                            - i32::from(id > 285)
                            - i32::from(id > 290))
                            / 4) as usize,
                    )
                    .map(|y| y + 42),
                    236 => (widgets::MINE.get() && widgets::count() == 0).then_some(start),
                    _ => Some(start),
                };
                let active = start.is_some()
                    && belongs(id) == TAB.get()
                    && id != 131
                    && (!matches!(id, 177 | 179) || !ARCHIVE.with_borrow(Vec::is_empty))
                    && (!(202..=205).contains(&id)
                        || detail::CURRENT
                            .with_borrow(|d| d.as_ref().is_some_and(|d| d.state.fixed_grid)));
                if (GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0) != active {
                    // 不逐个擦除旧控件，等整页位置与裁剪更新后统一失效。
                    let visibility = if active {
                        SWP_SHOWWINDOW
                    } else {
                        SWP_HIDEWINDOW
                    };
                    let _ = SetWindowPos(
                        child,
                        None,
                        0,
                        0,
                        0,
                        0,
                        visibility
                            | SWP_NOSIZE
                            | SWP_NOMOVE
                            | SWP_NOZORDER
                            | SWP_NOACTIVATE
                            | SWP_NOREDRAW,
                    );
                }
                if matches!(id, 199..=201 | 206 | 207) {
                    continue;
                }
                if !active {
                    continue;
                }
                let mut r = RECT::default();
                if GetWindowRect(child, &mut r).is_err() {
                    continue;
                }
                let mut p = POINT {
                    x: r.left,
                    y: r.top,
                };
                if !ScreenToClient(h, &mut p).as_bool() {
                    continue;
                }
                let y = paint::area(h, 0, 0, 0, start.unwrap_or_default() - pos).bottom;
                // 完全离开视区时移到客户区外，系统打印窗口时也不会盖住标题栏。
                let y = if y + r.bottom - r.top <= top {
                    r.top - r.bottom - 1
                } else {
                    y
                };
                let _ = SetWindowPos(
                    child,
                    None,
                    p.x,
                    y,
                    0,
                    0,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOREDRAW,
                );
                let height = r.bottom - r.top;
                let clip = if y < top {
                    Some(CreateRectRgn(
                        0,
                        (top - y).min(height),
                        r.right - r.left,
                        height,
                    ))
                } else {
                    None
                };
                if SetWindowRgn(child, clip, false) == 0
                    && let Some(region) = clip
                {
                    let _ = DeleteObject(region.into());
                }
            }
        });
    }
    paint::invalidate(h);
}

pub(super) fn wheel(h: HWND, w: WPARAM) {
    let delta = WHEEL.get() + (w.0 >> 16) as i16 as i32;
    WHEEL.set(delta % 120);
    if delta.abs() >= 120 {
        if TAB.get() == 190 {
            detail::wheel(h, delta / 120);
        } else {
            go(h, OFFSET.get() - delta / 120 * 24);
        }
    }
}
pub(super) fn bar(h: HWND, w: WPARAM) {
    let pos = OFFSET.get();
    let next = match w.0 as u16 {
        0 => pos - 12,
        1 => pos + 12,
        2 => pos - 175,
        3 => pos + 175,
        4 | 5 => (w.0 >> 16) as i32,
        6 => 0,
        7 => end(),
        _ => return,
    };
    go(h, next);
}
/// Tab 进入超出可视范围的原生控件时自动滚到相应行。
pub(super) fn reveal(h: HWND) {
    // 安全：只读取当前线程焦点，固定栏控件不在滚动列表内。
    let id = unsafe { GetDlgCtrlID(windows::Win32::UI::Input::KeyboardAndMouse::GetFocus()) };
    if let Some((_, start)) = ROWS.with_borrow(|rows| rows.iter().find(|r| r.0 == id).copied()) {
        let y = start - OFFSET.get();
        if y < 63 {
            go(h, start - 68);
        } else if y > 229 {
            go(h, start - 217);
        }
    }
}

/// 滑轨和滑块共用绘制、命中与滚动换算，鼠标热区略宽于可见滑轨。
pub(super) fn rail(h: HWND) -> (RECT, RECT) {
    let rail = paint::area(h, 470, 64, 473, 243);
    let height = (rail.bottom - rail.top) * 182 / (182 + end());
    let top = rail.top + (rail.bottom - rail.top - height) * OFFSET.get() / end().max(1);
    (
        rail,
        RECT {
            top,
            bottom: top + height,
            ..rail
        },
    )
}
pub(super) fn pointer(h: HWND, msg: u32, l: LPARAM) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    let (x, y) = (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32);
    if msg == WM_CAPTURECHANGED || msg == WM_LBUTTONUP {
        if DRAG.take().is_some() && msg == WM_LBUTTONUP {
            // 安全：只释放本控件在按下滑块时取得的捕获。
            unsafe {
                let _ = ReleaseCapture();
            }
            return true;
        }
        return false;
    }
    if msg == WM_MOUSEMOVE && DRAG.get().is_none() {
        return false;
    }
    // 文件列表与页面滑轨复用捕获逻辑，前者按行滚动，后者按对话框单位滚动。
    let files = TAB.get() == 190;
    let (track, thumb, max, hit, step) = if files {
        let Some((track, thumb, max)) = detail::rail(h) else {
            return false;
        };
        (track, thumb, max, paint::area(h, 449, 122, 462, 208), 4)
    } else {
        if end() == 0 {
            return false;
        }
        let (track, thumb) = rail(h);
        (track, thumb, end(), paint::area(h, 468, 64, 479, 243), 175)
    };
    let jump = |pos| {
        if files {
            detail::scroll_to(h, pos)
        } else {
            go(h, pos)
        }
    };
    if msg == WM_LBUTTONDOWN {
        if !(hit.left..hit.right).contains(&x) || !(hit.top..hit.bottom).contains(&y) {
            return false;
        }
        if (thumb.top..thumb.bottom).contains(&y) {
            // 安全：面板当前处理按下消息，松开或丢失捕获时结束拖动。
            unsafe {
                SetCapture(h);
            }
            DRAG.set(Some(y - thumb.top));
        } else {
            let pos = if files {
                detail::first(h)
            } else {
                OFFSET.get()
            };
            jump(pos + if y < thumb.top { -step } else { step });
        }
        return true;
    }
    if let Some(offset) = DRAG.get() {
        let span = (track.bottom - track.top - thumb.bottom + thumb.top).max(1);
        let distance = (y - track.top - offset).clamp(0, span);
        jump(((distance as i64 * max as i64 + i64::from(span / 2)) / i64::from(span)) as i32);
        return true;
    }
    false
}

#[test]
fn about_four_cards_fit_at_bottom() {
    let previous = TAB.replace(172);
    let offset = end();
    TAB.set(previous);
    // 固定标题裁剪线为 62，客户区底部为 252，四张卡片两端均须留白。
    let top = DEVELOPER_TOP - offset;
    let bottom = SOURCE_TOP + GROUP_HEIGHT - offset;
    assert!(top >= 65 && bottom <= 246, "四张卡片范围 {top}..{bottom}");
}
