//! 组合只记录成员关系。每次拖动以实际窗口矩形为起点，避免累计 DPI 舍入误差。
use super::*;
use crate::model::Member;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{MF_GRAYED, SWP_NOSIZE, SWP_NOZORDER};

const PLUGINS: [Member; 12] = [
    Member::Clock,
    Member::Meter,
    Member::Note,
    Member::Todo,
    Member::Calendar,
    Member::Pomodoro,
    Member::Weather,
    Member::Network,
    Member::Battery,
    Member::Disk,
    Member::Clipboard,
    Member::Countdown,
];

#[derive(Clone)]
struct Part {
    key: Member,
    h: HWND,
    rect: RECT,
}

struct Drag {
    source: Part,
    parts: Vec<Part>,
    shift: bool,
    blocked: bool,
}

thread_local! {
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
}

fn bounds(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    // 安全：输出只在本次同步查询期间可写。
    unsafe { GetWindowRect(h, &mut r).ok()? };
    Some(r)
}

/// 隐藏或停用的窗口不参与拖动，重新显示后仍保留组合关系。
fn visible() -> Vec<Part> {
    let mut handles = APP.with_borrow(|s| {
        let mut handles = Vec::new();
        if let Some(app) = s {
            REGISTRY.with_borrow(|r| {
                for (id, window) in &app.boxes {
                    if let Some(h) = r.hwnd(*window) {
                        handles.push((Member::Box(id.clone()), h));
                    }
                }
            });
        }
        handles
    });
    for (key, h) in PLUGINS.into_iter().zip(panel::widgets::slots()) {
        if let Some(h) = h {
            handles.push((key, h));
        }
    }
    handles
        .into_iter()
        .filter_map(|(key, h)| {
            // 安全：仅查询消息线程持有的进程内窗口。
            if !unsafe { IsWindowVisible(h) }.as_bool() {
                return None;
            }
            Some(Part {
                key,
                h,
                rect: bounds(h)?,
            })
        })
        .collect()
}

fn locked(base: &Base, key: &Member) -> bool {
    base.layout_locked
        || matches!(key, Member::Box(id) if base.box_by_id(id).is_none_or(|b| b.layout.locked))
}

fn snapshot(h: HWND) -> Option<Drag> {
    let mut parts = visible();
    let source = parts.iter().find(|p| p.h == h)?.clone();
    APP.with_borrow(|s| {
        let app = s.as_ref()?;
        if app.session.summoning() {
            return None;
        }
        let group = app.base.magnets.group(&source.key);
        parts.retain(|p| p.h == h || group.is_some_and(|g| g.contains(&p.key)));
        if let Some(g) = group {
            parts.sort_by_key(|p| g.iter().position(|m| *m == p.key));
        }
        let blocked = app.read_only || parts.iter().any(|p| locked(&app.base, &p.key));
        Some(Drag {
            source,
            parts,
            blocked,
            shift: false,
        })
    })
}

pub(super) fn follows(h: HWND) -> bool {
    DRAG.with_borrow(|d| d.as_ref().is_some_and(|d| d.parts.iter().any(|p| p.h == h)))
}

fn place(p: &Part, x: i32, y: i32) -> bool {
    // 安全：仅改变所属线程成员的位置，不改变尺寸、激活状态或层级。
    unsafe {
        SetWindowPos(
            p.h,
            None,
            x,
            y,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
        )
        .is_ok()
    }
}

fn restore(parts: &[Part]) {
    for p in parts {
        place(p, p.rect.left, p.rect.top);
    }
}

pub(super) fn cancel(h: HWND) {
    if let Some(d) = take(h) {
        restore(&d.parts);
    }
}

fn take(h: HWND) -> Option<Drag> {
    DRAG.with_borrow_mut(|slot| {
        if slot.as_ref()?.source.h == h {
            slot.take()
        } else {
            None
        }
    })
}

/// 先排除本组窗口再求吸附，避免跟随者把拖动源吸回上一帧。
pub(super) fn moving(h: HWND, r: &mut RECT) {
    if !follows(h) {
        let drag = snapshot(h);
        DRAG.set(drag);
    }
    alignment::moving(h, r);
    let Some(mut d) = take(h) else { return };
    // 安全：仅查询当前消息队列的修饰键，不安装全局钩子。
    d.shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
    if !d.blocked {
        let dx = r.left - d.source.rect.left;
        let dy = r.top - d.source.rect.top;
        for p in &d.parts {
            if p.h != h && !place(p, p.rect.left + dx, p.rect.top + dy) {
                d.blocked = true;
                restore(&d.parts);
                break;
            }
        }
    }
    if d.blocked {
        *r = d.source.rect;
    }
    DRAG.set(Some(d));
}

/// 必须有公共投影且边距与吸附间距相符；远处仅中线相同的窗口不能组合。
fn adjacent(a: RECT, b: RECT, gap: i32) -> bool {
    let near = |v: i32| (v - gap).abs() <= 1;
    (a.top < b.bottom && b.top < a.bottom && (near(a.left - b.right) || near(b.left - a.right)))
        || (a.left < b.right
            && b.left < a.right
            && (near(a.top - b.bottom) || near(b.top - a.bottom)))
}

fn gap(h: HWND) -> i32 {
    // 安全：拖动源在当前回调中有效，沿用吸附算法的 8 DIP。
    (unsafe { GetDpiForWindow(h) }.max(96) as i32 * 8 + 48) / 96
}

/// 松手后一次提交所有坐标及组合关系。任何成员失效时回退整组。
fn commit(d: &Drag, target: Option<Member>) -> bool {
    let screens = monitor::enumerate();
    let live = visible();
    let ok = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if app.read_only || app.session.summoning() || app.base.layout_locked {
            return None;
        }
        let mut next = app.base.clone();
        let mut keys: Vec<_> = d.parts.iter().map(|p| p.key.clone()).collect();
        if let Some(key) = target {
            if !locked(&next, &key) {
                keys.push(key.clone());
                next.magnets.join(d.source.key.clone(), key);
            }
        }
        let mut expected_boxes = Vec::new();
        for key in keys {
            if locked(&next, &key) {
                return None;
            }
            let r = live.iter().find(|p| p.key == key)?.rect;
            // 禁止将跟随成员整体拖出所有工作区，防止重启时各自回退破坏相对位置。
            if d.parts.len() > 1
                && !screens.iter().any(|m| {
                    r.left < m.work.right
                        && r.right > m.work.left
                        && r.top < m.work.bottom
                        && r.bottom > m.work.top
                })
            {
                return None;
            }
            let (screen, x, y) = monitor::record(
                &screens,
                &Rect {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                },
            )?;
            if let Member::Box(id) = &key {
                app.session.move_box_to(&mut next, id, &screen, x, y).ok()?;
                expected_boxes.push((id.clone(), screen, x, y));
            } else {
                let i = PLUGINS.iter().position(|m| *m == key)?;
                next.magnets.positions[i] = Some((screen, x, y));
            }
        }
        let expected = next.magnets.clone();
        app.base = next;
        Some((expected, expected_boxes))
    });
    let Some((expected, expected_boxes)) = ok else {
        return false;
    };
    persist();
    // 保存失败时宿主会恢复已提交模型，插件与盒窗也必须同步回退。
    APP.with_borrow(|s| {
        s.as_ref().is_some_and(|a| {
            a.base.magnets == expected
                && expected_boxes.iter().all(|(id, screen, x, y)| {
                    a.base.box_by_id(id).is_some_and(|b| {
                        b.layout.screen == *screen && b.layout.x == *x && b.layout.y == *y
                    })
                })
        })
    })
}

pub(super) fn finish(h: HWND) -> bool {
    let Some(d) = take(h) else { return false };
    let Some(r) = bounds(h) else {
        restore(&d.parts);
        return true;
    };
    if d.blocked || (r.left, r.top) == (d.source.rect.left, d.source.rect.top) {
        restore(&d.parts);
        return true;
    }
    // 系统可能在松手前修正最终位置，以真实落点校正同组偏移。
    for p in &d.parts {
        if p.h != h
            && !place(
                p,
                p.rect.left + r.left - d.source.rect.left,
                p.rect.top + r.top - d.source.rect.top,
            )
        {
            restore(&d.parts);
            return true;
        }
    }
    let target = if d.shift {
        visible()
            .into_iter()
            .find(|p| !d.parts.iter().any(|m| m.h == p.h) && adjacent(r, p.rect, gap(h)))
            .map(|p| p.key)
    } else {
        None
    };
    // 单盒普通拖动复用宿主原有的轻量保存路径。
    if target.is_none() && d.parts.len() == 1 && matches!(d.source.key, Member::Box(_)) {
        return false;
    }
    if !commit(&d, target) {
        restore(&d.parts);
    }
    true
}

pub(super) const COMMANDS: std::ops::RangeInclusive<usize> = 20..=24;

/// 收纳盒与插件共享菜单。锁定时仍能看见组合状态。
pub(super) fn append(menu: HMENU, h: HWND) {
    let Some(d) = snapshot(h) else { return };
    let grouped = APP.with_borrow(|s| {
        s.as_ref()
            .is_some_and(|a| a.base.magnets.group(&d.source.key).is_some())
    });
    // 安全：菜单由调用方同步持有，所有标签均为静态宽字符串。
    unsafe {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        if !grouped {
            let _ = AppendMenuW(menu, MF_GRAYED, 0, w!("按住 Shift 拖至相邻位置组合"));
            return;
        }
        let flags = if d.blocked { MF_GRAYED } else { MF_STRING };
        for (cmd, label) in COMMANDS.zip([
            w!("组合横排"),
            w!("组合竖排"),
            w!("组合网格排列"),
            w!("退出组合"),
            w!("解散整个组合"),
        ]) {
            let _ = AppendMenuW(menu, flags, cmd, label);
        }
    }
}

/// 横排、竖排及网格使用同一间距，按每行最大高度换行。
fn arrange(sizes: &[(i32, i32)], columns: usize, gap: i32) -> Vec<(i32, i32)> {
    let mut result = Vec::new();
    let mut y = 0;
    let mut widths = vec![0; columns];
    for (i, &(w, _)) in sizes.iter().enumerate() {
        widths[i % columns] = widths[i % columns].max(w);
    }
    for row in sizes.chunks(columns) {
        let mut x = 0;
        let mut height = 0;
        for (i, &(_, h)) in row.iter().enumerate() {
            result.push((x, y));
            x += widths[i] + gap;
            height = height.max(h);
        }
        y += height + gap;
    }
    result
}

pub(super) fn command(h: HWND, cmd: usize) {
    let Some(d) = snapshot(h) else { return };
    if d.blocked || !COMMANDS.contains(&cmd) {
        return;
    }
    if cmd >= 23 {
        APP.with_borrow_mut(|s| {
            if let Some(app) = s {
                let magnets = &mut app.base.magnets;
                if cmd == 23 {
                    magnets.detach(&d.source.key);
                } else {
                    magnets.groups.retain(|g| !g.contains(&d.source.key));
                }
            }
        });
        persist();
        return;
    }
    let n = d.parts.len();
    let columns = match cmd {
        20 => n,
        21 => 1,
        _ => (n as f64).sqrt().ceil() as usize,
    };
    let sizes: Vec<_> = d
        .parts
        .iter()
        .map(|p| (p.rect.right - p.rect.left, p.rect.bottom - p.rect.top))
        .collect();
    let offsets = arrange(&sizes, columns, gap(h));
    let Some(work) = alignment::work_area(&d.source.rect) else {
        return;
    };
    let (width, height) = offsets
        .iter()
        .zip(&sizes)
        .fold((0, 0), |(w, h), ((x, y), (a, b))| {
            (w.max(x + a), h.max(y + b))
        });
    if width > work.right - work.left || height > work.bottom - work.top {
        notify_user("当前工作区放不下这个排列，请选择其他排列方式。");
        return;
    }
    let left = d.source.rect.left.clamp(work.left, work.right - width);
    let top = d.source.rect.top.clamp(work.top, work.bottom - height);
    if !d
        .parts
        .iter()
        .zip(offsets)
        .all(|(p, (x, y))| place(p, left + x, top + y))
        || !commit(&d, None)
    {
        restore(&d.parts);
    }
}

pub(super) fn widget_menu(h: HWND) {
    // 安全：在窗口线程创建、跟踪并释放弹出菜单，命令返回后才修改布局。
    unsafe {
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_err() {
            return;
        }
        let Ok(menu) = CreatePopupMenu() else { return };
        append(menu, h);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            point.x,
            point.y,
            Some(0),
            h,
            None,
        );
        let _ = DestroyMenu(menu);
        command(h, cmd.0 as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    #[test]
    fn magnetic_geometry_and_merge() {
        let sizes = [(100, 80), (120, 90), (70, 60)];
        assert_eq!(arrange(&sizes, 2, 10), [(0, 0), (110, 0), (0, 100)]);
        assert_eq!(arrange(&sizes, 1, 8), [(0, 0), (0, 88), (0, 186)]);
        assert_eq!(arrange(&sizes, 3, 8), [(0, 0), (108, 0), (236, 0)]);
        let a = RECT {
            left: -200,
            top: 0,
            right: -100,
            bottom: 80,
        };
        let mut b = RECT {
            left: -90,
            top: 40,
            right: 10,
            bottom: 120,
        };
        assert!(adjacent(a, b, 10));
        b.top = 80;
        assert!(!adjacent(a, b, 10));
        let mut base = Base::default();
        let id = base.create_box("测试").unwrap();
        let key = Member::Box(id.clone());
        let other = Member::Box(base.boxes[0].id.clone());
        let m = &mut base.magnets;
        m.join(key.clone(), Member::Clock);
        m.join(other.clone(), Member::Meter);
        m.join(key.clone(), other.clone());
        m.join(key.clone(), other.clone());
        assert_eq!(m.groups.len(), 1);
        assert_eq!(m.groups[0].len(), 4);
        base.remove_box(&id, None).unwrap();
        assert_eq!(base.magnets.groups[0].len(), 3);
        assert!(base.validate().is_ok());
        base.magnets.groups.push(vec![Member::Clock, Member::Meter]);
        assert!(base.validate().is_err());
        base.magnets.groups = vec![vec![Member::Box(id), Member::Clock]];
        assert!(base.validate().is_err());
    }

    #[test]
    fn magnetic_boxes_move_and_lock() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        let first = base.boxes[0].id.clone();
        let second = base.create_box("组合测试")?;
        for (i, b) in base.boxes.iter_mut().enumerate() {
            b.layout.x = 30 + i as i32 * 248;
            b.layout.y = 20;
            b.layout.width = 240;
            b.layout.height = 180;
        }
        base.magnets
            .join(Member::Box(first.clone()), Member::Box(second.clone()));
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let a = host.hwnd(WindowId(1)).unwrap();
        let b = host.hwnd(WindowId(2)).unwrap();
        // 安全：仅对本线程的两个隔离盒窗发送同步消息，建议矩形只在调用期间借用。
        unsafe {
            let _ = ShowWindow(a, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(b, SW_SHOWNOACTIVATE);
            let old = bounds(b).unwrap();
            let mut r = bounds(a).unwrap();
            let start = r.top;
            r.top += 40;
            r.bottom += 40;
            SendMessageW(a, WM_MOVING, None, Some(LPARAM((&raw mut r) as isize)));
            assert_eq!(bounds(b).unwrap().top - old.top, 40);
            SetWindowPos(
                a,
                None,
                r.left,
                r.top,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
            )?;
            SendMessageW(a, WM_EXITSIZEMOVE, None, None);
            let saved = store::load(&paths)?.base;
            assert_eq!(saved.boxes[0].layout.y, saved.boxes[1].layout.y);
            assert!(saved.boxes[0].layout.y > 20);
            APP.with_borrow_mut(|slot| {
                slot.as_mut()
                    .unwrap()
                    .base
                    .box_mut(&second)
                    .unwrap()
                    .layout
                    .locked = true
            });
            r.top += 30;
            r.bottom += 30;
            SendMessageW(a, WM_MOVING, None, Some(LPARAM((&raw mut r) as isize)));
            assert!((r.top - start - 40).abs() <= 1);
            SendMessageW(a, WM_CANCELMODE, None, None);
            APP.with_borrow_mut(|slot| {
                slot.as_mut()
                    .unwrap()
                    .base
                    .box_mut(&second)
                    .unwrap()
                    .layout
                    .locked = false
            });
        }
        command(a, 24);
        assert!(store::load(&paths)?.base.magnets.groups.is_empty());
        Ok(())
    }

    #[test]
    fn magnetic_widgets_drag_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        // 安全：只发送隔离实例的按钮消息，不操作全局键盘或鼠标。
        unsafe {
            let panel = panel::window().unwrap();
            SendDlgItemMessageW(panel, 230, BM_CLICK, WPARAM(0), LPARAM(0));
            SendDlgItemMessageW(panel, 231, BM_CLICK, WPARAM(0), LPARAM(0));
            SendDlgItemMessageW(panel, 232, BM_CLICK, WPARAM(0), LPARAM(0));
        }
        let [Some(a), Some(b), None, None, None, None, None, None, None, None, None, None] = panel::widgets::slots() else {
            bail!("插件未启用")
        };
        let source = snapshot(a).unwrap().source;
        let target = snapshot(b).unwrap().source;
        let work = alignment::work_area(&source.rect).unwrap();
        assert!(place(&target, work.left + 10, work.top + 10));
        let x = bounds(b).unwrap().right + gap(a);
        let y = work.top + 10;
        assert!(place(&source, x + 30, y));
        let mut r = bounds(a).unwrap();
        r.left -= 30;
        r.right -= 30;
        moving(a, &mut r);
        // 注入修饰键状态，保留真实窗口定位和吸附计算。
        DRAG.with_borrow_mut(|s| s.as_mut().unwrap().shift = true);
        assert!(place(&source, r.left, r.top));
        assert!(finish(a));
        assert_eq!(snapshot(b).unwrap().parts.len(), 2);
        let old = bounds(a).unwrap();
        let mut proposed = bounds(b).unwrap();
        proposed.top += 37;
        proposed.bottom += 37;
        moving(b, &mut proposed);
        assert_eq!(bounds(a).unwrap().top - old.top, proposed.top - y);
        cancel(b);
        assert_eq!(bounds(a).unwrap().top, old.top);
        moving(b, &mut proposed);
        assert!(place(&target, proposed.left, proposed.top));
        assert!(finish(b));
        assert_eq!(bounds(a).unwrap().top, proposed.top);
        command(b, 21);
        let saved = store::load(&paths)?.base.magnets;
        assert!(saved.positions[2].is_none());
        assert!(saved.positions[..2].iter().all(Option::is_some));
        assert_eq!(saved.groups.len(), 1);
        drop(host);
        // 每个 UI 线程只能创建一次 DispatcherQueue，复用同一数据目录启动新 STA。
        std::thread::spawn(move || -> Result<()> {
            let _host = Host::launch(&paths)?;
            let [Some(a), Some(b), None, None, None, None, None, None, None, None, None, None] = panel::widgets::slots()
            else {
                bail!("重启未恢复插件")
            };
            assert_eq!(snapshot(a).unwrap().parts.len(), 2);
            assert!((bounds(a).unwrap().left - bounds(b).unwrap().left).abs() <= 1);
            assert!((bounds(a).unwrap().bottom + gap(a) - bounds(b).unwrap().top).abs() <= 2);
            command(a, 23);
            assert!(store::load(&paths)?.base.magnets.groups.is_empty());
            Ok(())
        })
        .join()
        .unwrap()
    }
}
