//! 移动中的盒子与内置组件共享屏幕坐标。辅助线与间距提示不接收输入。
use super::{REGISTRY, Role, panel};
use std::cell::Cell;
use std::time::{Duration, Instant};

pub(super) const GUIDE_TIMER: usize = 12;
const FADE: Duration = Duration::from_millis(90);

#[derive(Clone, Copy)]
struct Guide {
    line: HWND,
    width: i32,
    height: i32,
    dpi: i32,
    vertical: bool,
}

/// 分层窗口要求预乘颜色，首帧保留足够对比度供快速拖动辨认。
fn guide_color(elapsed: Duration) -> u32 {
    let t = (elapsed.as_secs_f32() / FADE.as_secs_f32()).min(1.);
    let alpha = (255. - 160. * (1. - t).powi(3)).round() as u32;
    (alpha << 24) | ((8 * alpha / 255) << 16) | ((123 * alpha / 255) << 8) | (234 * alpha / 255)
}

fn paint_guides(guides: [Option<Guide>; 2], elapsed: Duration) {
    let color = guide_color(elapsed);
    for guide in guides.into_iter().flatten() {
        let Guide {
            line,
            width,
            height,
            dpi,
            vertical,
        } = guide;
        let px = |dip: i32| ((dip * dpi + 48) / 96) as usize;
        let _ = super::surface::present(line, width, height, None, |_, pixels| {
            for (i, v) in pixels.pixels().iter_mut().enumerate() {
                let offset = if vertical {
                    i / width as usize
                } else {
                    i % width as usize
                };
                *v = if offset % px(10) < px(6) { color } else { 0 };
            }
        });
    }
}

/// 系统移动循环只有一个拖动源。离开吸附范围或取消时先撤销计时再销毁辅助窗。
fn stop_fade() {
    if let Some((owner, _, _)) = FADING.take() {
        // 安全：仅移除本线程拖动源窗口的辅助线计时器。
        let _ = unsafe { KillTimer(Some(owner), GUIDE_TIMER) };
    }
}

pub(super) fn tick(h: HWND) {
    if let Some((owner, start, guides)) = FADING.get()
        && owner == h
    {
        let elapsed = start.elapsed();
        if elapsed >= FADE {
            stop_fade();
        }
        paint_guides(guides, elapsed);
    }
}

use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
};
use windows::core::w;

thread_local! {
    static FADING: Cell<Option<(HWND, Instant, [Option<Guide>; 2])>> = const { Cell::new(None) };
    static GUIDES: Cell<[Option<HWND>; 2]> = const {Cell::new([None;2])};
    static LABEL: Cell<Option<HWND>> = const { Cell::new(None) };
}

#[cfg(test)]
pub(super) fn label_visible() -> bool {
    // 安全：仅在所属线程检查拖动时创建的提示窗口。
    LABEL
        .get()
        .is_some_and(|h| unsafe { IsWindowVisible(h).as_bool() })
}

#[cfg(test)]
pub(super) fn visible_count() -> usize {
    // 安全：测试在窗口所属线程查询当前辅助线。
    GUIDES
        .get()
        .into_iter()
        .flatten()
        .filter(|h| unsafe { IsWindowVisible(*h).as_bool() })
        .count()
}

/// 只查询可见的本进程窗口，折叠时按当前可见边界吸附。
fn neighbors(h: HWND) -> Vec<RECT> {
    let boxes: Vec<_> = REGISTRY.with_borrow(|r| {
        r.slots
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Box))
            .map(|(&key, _)| HWND(key as _))
            .collect()
    });
    boxes
        .into_iter()
        .chain(panel::widgets::handles())
        .filter_map(|other| {
            let mut r = RECT::default();
            // 安全：句柄仅在所属线程同步查询，失败时跳过已销毁的窗口。
            unsafe {
                if h == other || super::groups::follows(other) || !IsWindowVisible(other).as_bool()
                {
                    return None;
                }
                GetWindowRect(other, &mut r).ok()?;
            }
            Some(r)
        })
        .collect()
}

/// 统一向左上取整，跨负坐标屏幕时奇数尺寸的中线也不会跳动。
fn center(a: i32, b: i32) -> i32 {
    a + (b - a) / 2
}

/// 两轴分别选择最近的中线、同侧边缘或相邻间距，等距时优先中线。
fn snap(
    start: i32,
    end: i32,
    targets: impl Iterator<Item = (i32, i32)>,
    gap: i32,
    limit: i32,
) -> Option<(i32, i32)> {
    targets
        .flat_map(|(a, b)| {
            [
                (center(a, b) - center(start, end), center(a, b)),
                (a - start, a),
                (b - end, b),
                (a - gap - end, a - gap / 2),
                (b + gap - start, b + gap / 2),
            ]
        })
        .filter(|(delta, _)| delta.abs() <= limit)
        .min_by_key(|(delta, _)| delta.abs())
}

type Hit = Option<(i32, i32)>;

/// 两轴共用同一套规则，前两个值为吸附轴，后两个值用于判断是否同行或同列。
fn project(r: &RECT, x: bool) -> (i32, i32, i32, i32) {
    if x {
        (r.left, r.right, r.top, r.bottom)
    } else {
        (r.top, r.bottom, r.left, r.right)
    }
}

fn solve(r: &RECT, others: &[RECT], work: Option<RECT>, gap: i32, limit: i32) -> [Hit; 2] {
    [true, false].map(|x| {
        let (start, end, lo, hi) = project(r, x);
        let mut best = snap(
            start,
            end,
            others.iter().map(|t| {
                let (a, b, ..) = project(t, x);
                (a, b)
            }),
            gap,
            limit,
        );
        // 同距离优先保留已有的对齐方式，避免在多个参考点之间抖动。
        let mut offer = |delta: i32, edge| {
            if delta.abs() <= limit && best.is_none_or(|(d, _)| delta.abs() < d.abs()) {
                best = Some((delta, edge));
            }
        };
        if let Some(w) = work {
            let (a, b, ..) = project(&w, x);
            offer(a - start, a);
            offer(b - end, b);
        }
        // 只用相邻的两个组件推断间距，避免隔着其他窗口吸附。
        let mut row: Vec<_> = others
            .iter()
            .map(|t| project(t, x))
            .filter(|&(_, _, c, d)| c < hi && lo < d)
            .collect();
        row.sort_unstable();
        for pair in row.windows(2) {
            let [(a, b, c, d), (e, f, g, h)] = [pair[0], pair[1]];

            let space = e - b;
            if space <= 0 || c >= h || g >= d {
                continue;
            }
            // 中间插入时多余的一个物理像素留在右侧或下侧。
            let free = space - (end - start);
            if free >= 2 {
                offer(b + free / 2 - start, b + free / 4);
            }
            if row.last() == pair.last() {
                offer(f + space - start, f + space / 2);
            }
            if row.first() == pair.first() {
                offer(a - space - end, a - space / 2);
            }
        }
        best
    })
}

/// 依据建议矩形选择目标屏幕，避开任务栏，查询失败时仍可与其他组件对齐。
pub(super) fn work_area(r: &RECT) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // 安全：建议矩形与输出缓冲均在同步查询期间有效。
    unsafe {
        GetMonitorInfoW(MonitorFromRect(r, MONITOR_DEFAULTTONEAREST), &mut info)
            .as_bool()
            .then_some(info.rcWork)
    }
}

pub(super) fn moving(h: HWND, r: &mut RECT) {
    let others = neighbors(h);
    // 安全：只在当前拖动窗口的回调期间查询 DPI。
    let dpi = unsafe { GetDpiForWindow(h) }.max(96) as i32;
    let px = |dip| (dip * dpi + 48) / 96;
    let (gap, limit) = (px(8), px(6));
    let [x, y] = solve(r, &others, work_area(r), gap, limit);
    if let Some((dx, _)) = x {
        r.left += dx;
        r.right += dx;
    }
    if let Some((dy, _)) = y {
        r.top += dy;
        r.bottom += dy;
    }
    let mut guides = GUIDES.get();
    let entering = guides.iter().all(Option::is_none);
    let mut frames = [None; 2];
    let mut distances = [None; 2];
    for (axis, found) in [x, y].into_iter().enumerate() {
        let Some((_, edge)) = found else {
            destroy(&mut guides[axis]);
            continue;
        };
        let vertical = axis == 0;
        let (start, end, mut lo, mut hi) = project(r, vertical);
        // 对齐线延伸到参与对齐的窗口，邻接时不延伸到无关的屏幕区域。
        for t in &others {
            let (a, b, c, d) = project(t, vertical);
            // 以吸附后的真实边界计算提示，奇数间距按参考窗口一侧取整。
            let distance = if edge < start && b < start && edge == b + (start - b) / 2 {
                Some(start - b)
            } else if edge > end && a > end && edge == a - (a - end) / 2 {
                Some(a - end)
            } else {
                None
            };
            if distance.is_some() {
                distances[axis] = distance;
            }
            if distance.is_some()
                || snap(start, end, [(a, b)].into_iter(), gap, 0) == Some((0, edge))
            {
                lo = lo.min(c);
                hi = hi.max(d);
            }
        }
        let thick = px(2);
        let (left, top, width, height) = if vertical {
            (edge - thick / 2, lo, thick, hi - lo)
        } else {
            (lo, edge - thick / 2, hi - lo, thick)
        };
        if let Some(line) = overlay(&mut guides[axis], h, left, top, width, height) {
            frames[axis] = Some(Guide {
                line,
                width,
                height,
                dpi,
                vertical,
            });
        }
    }
    GUIDES.set(guides);
    // 坐标始终精确吸附，连续移动只更新绘制范围，不重置渐显进度。
    if frames.iter().all(Option::is_none) {
        stop_fade();
    } else {
        if entering && super::animations_enabled() {
            // 安全：当前拖动窗口接收 WM_TIMER，不安装函数指针。
            if unsafe { SetTimer(Some(h), GUIDE_TIMER, 16, None) } != 0 {
                FADING.set(Some((h, Instant::now(), frames)));
            }
        }
        if let Some((owner, start, _)) = FADING.get() {
            FADING.set(Some((owner, start, frames)));
            tick(h);
        } else {
            paint_guides(frames, FADE);
        }
    }
    // 提示放在拖动窗口内侧，避免窄间距裁切文字。两轴同时命中时按横、纵顺序显示。
    let mut label = LABEL.take();
    let value = match distances {
        [Some(a), Some(b)] => format!("{a} × {b} px"),
        [Some(a), None] | [None, Some(a)] => format!("{a} px"),
        _ => {
            destroy(&mut label);
            return;
        }
    };
    let width = px(16 + value.chars().count() as i32 * 8);
    let height = px(23);
    if let Some(win) = overlay(
        &mut label,
        h,
        center(r.left, r.right) - width / 2,
        r.bottom - height - px(4),
        width,
        height,
    ) {
        let result = super::surface::present(win, width, height, None, |dc, buf| {
            buf.pixels().fill(0xff075bb4);
            let mut bounds = RECT {
                right: width,
                bottom: height,
                ..Default::default()
            };
            let mut text: Vec<_> = value.encode_utf16().collect();
            // 安全：DC 由本次绘制独占，文字仅同步读取，字体移出 DC 后释放。
            unsafe {
                let font = CreateFontW(
                    -px(13),
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    Default::default(),
                    Default::default(),
                    ANTIALIASED_QUALITY,
                    0,
                    w!("Segoe UI"),
                );
                let old = SelectObject(dc, font.into());
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0xffffff));
                DrawTextW(
                    dc,
                    &mut text,
                    &mut bounds,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                SelectObject(dc, old);
                let _ = DeleteObject(font.into());
            }
            // GDI 写字会清空 Alpha，分层窗口提交前恢复不透明度。
            for pixel in buf.pixels() {
                *pixel |= 0xff000000;
            }
        });
        if result.is_err() {
            destroy(&mut label);
        }
    }
    LABEL.set(label);
}

fn overlay(
    slot: &mut Option<HWND>,
    h: HWND,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> Option<HWND> {
    // 安全：系统静态窗口不持有外部指针，透明且不接收输入，释放由 clear 统一负责。
    unsafe {
        if slot.is_none() {
            *slot = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                None,
                WS_POPUP,
                left,
                top,
                width,
                height,
                None,
                None,
                None,
                None,
            )
            .ok();
        }
        if let Some(line) = *slot {
            // 紧贴拖动窗口上方绘制，避免中线被不透明盒子遮住。保持其他应用的层级。
            // 上一层可能属于受保护的外部窗口，定位失败时退回本进程窗口后方。
            let above = GetWindow(h, GW_HWNDPREV).unwrap_or(HWND_TOP);
            let place = |anchor, flags| {
                SetWindowPos(
                    line,
                    Some(anchor),
                    left,
                    top,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | flags,
                )
            };
            let order = if above == line {
                SWP_NOZORDER
            } else {
                SET_WINDOW_POS_FLAGS(0)
            };
            if place(above, order).is_err() || !IsWindowVisible(line).as_bool() {
                let _ = place(h, SET_WINDOW_POS_FLAGS(0));
            }
        }
    }
    *slot
}

fn destroy(slot: &mut Option<HWND>) {
    if let Some(h) = slot.take() {
        // 安全：仅销毁当前 UI 线程创建、且已从槽中取出的辅助窗口。
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

/// 松手、取消、丢失捕获或宿主退出时移除两条辅助线。
pub(super) fn clear() {
    stop_fade();
    destroy(&mut LABEL.take());
    for slot in &mut GUIDES.take() {
        destroy(slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn motion_guide_fade() {
        let after = |ms| guide_color(std::time::Duration::from_millis(ms));
        assert_ne!(after(0), 0xff087bea);
        assert!(after(40) > after(10));
        assert_eq!(after(90), 0xff087bea);
    }

    #[test]
    fn polish_snap_center() {
        assert_eq!(
            snap(-201, -100, [(-240, -54)].into_iter(), 8, 6),
            Some((4, -147))
        );
        assert_eq!(snap(42, 142, [(0, 170)].into_iter(), 8, 6), None);
        assert_eq!(snap(42, 142, [(0, 170)].into_iter(), 12, 9), Some((-7, 85)));
    }
    #[test]
    fn polish_snap_threshold() {
        assert_eq!(
            snap(-124, -24, [(-120, 40)].into_iter(), 8, 6),
            Some((4, -120))
        );
        assert_eq!(
            snap(12, 112, [(120, 240)].into_iter(), 8, 6),
            Some((0, 116))
        );
        assert_eq!(snap(12, 112, [(132, 240)].into_iter(), 8, 6), None);
    }

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    #[test]
    fn smart_spacing_row() {
        let row = [rect(0, 0, 100, 80), rect(130, 0, 70, 80)];
        assert_eq!(
            solve(&rect(234, 0, 50, 80), &row, None, 8, 6)[0].map(|h| h.0),
            Some(-4)
        );
        assert_eq!(
            solve(&rect(-84, 0, 50, 80), &row, None, 8, 6)[0].map(|h| h.0),
            Some(4)
        );
        assert_eq!(solve(&rect(234, 200, 50, 80), &row, None, 8, 6)[0], None);
    }

    #[test]
    fn smart_spacing_column() {
        let col = [rect(-200, 51, 80, 80), rect(-200, -200, 80, 100)];
        assert_eq!(
            solve(&rect(-200, -55, 80, 51), &col, None, 8, 6)[1].map(|h| h.0),
            Some(5)
        );
    }

    #[test]
    fn smart_spacing_dpi_and_odd_remainder() {
        // 屏幕坐标包括负数，半个像素的余量始终留给第二个间隙。
        for dpi in [96, 120, 144, 168, 192] {
            let px = |dip: i32| (dip * dpi + 48) / 96;
            let limit = px(6);
            let gap = px(8);
            let width = px(80);
            let space = px(30);
            let row = [
                rect(-width, 0, width, width),
                rect(2 * space + width + 1, 0, width, width),
            ];
            let hit = |offset| {
                solve(
                    &rect(space + offset, 0, width, width),
                    &row,
                    None,
                    gap,
                    limit,
                )[0]
            };
            assert_eq!(hit(limit), Some((-limit, space / 2)));
            assert_eq!(hit(-limit), Some((limit, space / 2)));
            assert_eq!(hit(limit + 1), None);
        }
    }

    #[test]
    fn smart_work_edges() {
        let work = Some(rect(-1920, 40, 1920, 1000));
        assert_eq!(
            solve(&rect(-1915, 37, 80, 80), &[], work, 8, 6),
            [Some((-5, -1920)), Some((3, 40))]
        );
        assert_eq!(
            solve(&rect(-87, 954, 80, 80), &[], work, 8, 6),
            [None, Some((6, 1040))]
        );
    }
}
