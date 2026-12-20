//! 移动中的盒子与内置组件共享屏幕坐标。辅助线始终在拖动窗口下方，不遮挡应用。
use super::{REGISTRY, Role, panel};
use std::cell::Cell;
use windows::Win32::{
    Foundation::*,
    UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
};
use windows::core::w;

thread_local! {
    static GUIDES: Cell<[Option<HWND>; 2]> = const {Cell::new([None;2])};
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
                if h == other || !IsWindowVisible(other).as_bool() {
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

pub(super) fn moving(h: HWND, r: &mut RECT) {
    let others = neighbors(h);
    // 安全：只在当前拖动窗口的回调期间查询 DPI。
    let dpi = unsafe { GetDpiForWindow(h) }.max(96) as i32;
    let px = |dip| (dip * dpi + 48) / 96;
    let (gap, limit) = (px(8), px(6));
    let x = snap(
        r.left,
        r.right,
        others.iter().map(|t| (t.left, t.right)),
        gap,
        limit,
    );
    let y = snap(
        r.top,
        r.bottom,
        others.iter().map(|t| (t.top, t.bottom)),
        gap,
        limit,
    );
    if let Some((dx, _)) = x {
        r.left += dx;
        r.right += dx;
    }
    if let Some((dy, _)) = y {
        r.top += dy;
        r.bottom += dy;
    }
    let mut guides = GUIDES.get();
    for (axis, found) in [x, y].into_iter().enumerate() {
        let Some((_, edge)) = found else {
            destroy(&mut guides[axis]);
            continue;
        };
        let vertical = axis == 0;
        let (mut lo, mut hi) = if vertical {
            (r.top, r.bottom)
        } else {
            (r.left, r.right)
        };
        // 对齐线延伸到参与对齐的窗口，邻接时不延伸到无关的屏幕区域。
        for t in &others {
            let (a, b, c, d) = if vertical {
                (t.left, t.right, t.top, t.bottom)
            } else {
                (t.top, t.bottom, t.left, t.right)
            };
            // 仅连接实际重合的中线、边缘或间距中心。
            let (start, end) = if vertical {
                (r.left, r.right)
            } else {
                (r.top, r.bottom)
            };
            if snap(start, end, [(a, b)].into_iter(), gap, 0) == Some((0, edge)) {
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
        // 安全：系统静态窗口不持有外部指针，透明且不接收输入，释放由 clear 统一负责。
        unsafe {
            if guides[axis].is_none() {
                guides[axis] = CreateWindowExW(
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
            if let Some(line) = guides[axis] {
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
                let _ = super::surface::present(line, width, height, None, |_, pixels| {
                    for (i, v) in pixels.pixels().iter_mut().enumerate() {
                        let offset = if vertical {
                            i / width as usize
                        } else {
                            i % width as usize
                        };
                        *v = if offset % (px(10) as usize) < px(6) as usize {
                            0xff087bea
                        } else {
                            0
                        };
                    }
                });
            }
        }
    }
    GUIDES.set(guides);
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
    for slot in &mut GUIDES.take() {
        destroy(slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
