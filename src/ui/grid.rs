//! 所有命中、插入线和渲染共享的网格几何。

use std::ops::Range;

pub const HEADER: f32 = crate::model::GRID_HEADER as f32;
const PAD: f32 = 6.0;
const FOOT: f32 = 10.0;

/// 所有尺寸使用 DIP，只有客户区及鼠标事件在 API 边界换算物理像素。
#[derive(Debug, Clone, Copy)]
pub struct Grid<'a> {
    pub header_height: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub icon: f32,
    pub labels: bool,
    pinned: &'a [crate::model::Item],
    tail: usize,
    pub scroll: i32,
    pub max_scroll: i32,
    pub width: f32,
    pub height: f32,
    scale: f32,
    count: usize,
    cols: usize,
    left: f32,
}

impl<'a> Grid<'a> {
    fn top(&self) -> f32 {
        self.header_height + PAD
    }

    /// 去掉整条标题栏后，首行上移，滚动上限也按新的可用高度计算。
    pub(crate) fn hide_header(mut self, hide: bool) -> Self {
        if hide {
            self.header_height = 0.;
            self.max_scroll = (self.max_scroll - HEADER as i32).max(0);
            self.scroll = self.scroll.min(self.max_scroll);
        }
        self
    }

    /// 只数完整可见的格子，不把滚动预取行或底部残行算入容量。
    pub(crate) fn capacity(&self) -> (usize, usize) {
        (
            self.cols,
            ((self.height - self.top()) / self.cell_h).max(0.) as usize,
        )
    }

    /// 拖到空格时仍按实际行列定位，标题栏表示追加。
    pub(crate) fn marker(&self, x: i32, y: i32) -> (usize, (f32, f32, f32, f32)) {
        if self.header(x, y) {
            return (
                self.count,
                (self.width - 37., 3., self.width - 5., HEADER - 3.),
            );
        }
        let row =
            ((y as f32 / self.scale + self.scroll as f32 - self.top()) / self.cell_h) as usize;
        let col = (((x as f32 / self.scale - self.left) / self.cell_w) as usize).min(self.cols - 1);
        let at = row * self.cols + col;
        let (left, top) = self.origin(at);
        (
            at,
            // 预览与图标底框同心，在滚动区域边缘裁剪。
            (
                left + (self.cell_w - self.icon) * 0.5 - 7.,
                (top + if !self.labels { 1. } else { 0. }).max(self.header_height),
                left + (self.cell_w + self.icon) * 0.5 + 7.,
                (top + self.icon + if !self.labels { 15. } else { 12. }).min(self.height),
            ),
        )
    }

    /// 已定位条目有序，后续导入项紧跟末格，无需为空位分配对象。
    fn lower(&self, slot: usize) -> usize {
        if slot >= self.tail {
            self.pinned.len() + slot - self.tail
        } else {
            self.pinned.partition_point(|i| i.slot < Some(slot))
        }
    }
    pub fn item_origin(&self, i: usize) -> (f32, f32) {
        self.origin(
            self.pinned
                .get(i)
                .and_then(|it| it.slot)
                .unwrap_or_else(|| self.tail + i - self.pinned.len()),
        )
    }
    /// 预留左右边距，将剩余宽度平分到网格两侧。
    pub fn new(width: i32, height: i32, dpi: u32, count: usize, scroll: i32) -> Self {
        Self::sized(width, height, dpi, count, scroll, 40)
    }
    pub fn sized(width: i32, height: i32, dpi: u32, count: usize, scroll: i32, icon: u8) -> Self {
        Self::configured(width, height, dpi, count, scroll, icon, None)
    }
    /// 四舍五入后的物理尺寸可能少半个像素，整列判断需允许同等误差。
    pub fn configured(
        width: i32,
        height: i32,
        dpi: u32,
        count: usize,
        scroll: i32,
        icon: u8,
        labels: Option<bool>,
    ) -> Self {
        let labels = labels.unwrap_or(icon > 32);
        let (cw, ch) = crate::model::grid_cell(icon, labels);
        let (cw, ch) = (cw as f32, ch as f32);
        let icon = f32::from(icon);
        let scale = dpi.max(1) as f32 / 96.;
        let width = width.max(0) as f32 / scale;
        let height = height.max(0) as f32 / scale;
        let cols = (((width - 16. + 0.5 / scale) / cw) as usize).max(1);
        let left = (width - cols as f32 * cw) * 0.5;
        let max_scroll = if count == 0 {
            0
        } else {
            (HEADER + PAD + count.div_ceil(cols) as f32 * ch + FOOT - height)
                .max(0.)
                .ceil() as i32
        };
        Self {
            header_height: HEADER,
            labels,
            pinned: &[],
            tail: 0,
            cell_w: cw,
            cell_h: ch,
            icon,
            width,
            height,
            scale,
            count,
            cols,
            left,
            scroll: scroll.clamp(0, max_scroll),
            max_scroll,
        }
    }
    /// 标题栏菜单独立响应，调用方先检测菜单再判断折叠。
    pub fn menu(&self, x: i32, y: i32) -> bool {
        self.header(x, y) && x as f32 / self.scale >= self.width - 42.
    }
    /// 客户区以外的坐标一律不命中。
    pub fn header(&self, x: i32, y: i32) -> bool {
        x >= 0
            && y >= 0
            && (x as f32) < self.width * self.scale
            && (y as f32) < self.height.min(self.header_height) * self.scale
    }
    /// 使用面板设置的 DIP，在跨屏时重新请求相应的物理尺寸。
    pub fn icon_size(&self) -> u32 {
        (self.icon * self.scale).round().max(1.) as u32
    }
    /// 仅预取前后各一行，折叠后不申请任何图标。
    pub fn visible(&self) -> Range<usize> {
        if self.height <= self.header_height || self.count == 0 {
            return 0..0;
        }
        let offset = self.scroll as f32 - self.top();
        let start = ((offset + self.header_height) / self.cell_h).floor() as usize;
        let end = ((offset + self.height) / self.cell_h).ceil() as usize;
        self.lower((start.saturating_sub(1) * self.cols).min(self.count))
            ..self.lower(((end + 1) * self.cols).min(self.count))
    }
    /// 按同一套偏移定位绘制单元格和拖动插入线。
    pub fn origin(&self, index: usize) -> (f32, f32) {
        (
            self.left + (index % self.cols) as f32 * self.cell_w,
            self.top() + (index / self.cols) as f32 * self.cell_h - self.scroll as f32,
        )
    }
    /// 使用单元格中线决定插在条目前后，拖到折叠标题栏默认追加。
    pub fn insertion(&self, x: i32, y: i32) -> usize {
        if self.header(x, y) {
            return self.count;
        }
        let row =
            ((y as f32 / self.scale + self.scroll as f32 - self.top()) / self.cell_h) as usize;
        let col = ((x as f32 / self.scale - self.left) / self.cell_w).round() as usize;
        (row * self.cols + col.min(self.cols)).min(self.count)
    }
    /// 空格、最后一行的空余位置以及顶部固定标题栏都不能启动条目。
    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let (x, y) = (x as f32 / self.scale, y as f32 / self.scale);
        let local_y = y + self.scroll as f32 - self.top();
        if !(0.0..self.width).contains(&x)
            || !(self.header_height..self.height).contains(&y)
            || local_y < 0.
            || x < self.left
        {
            return None;
        }
        let col = ((x - self.left) / self.cell_w) as usize;
        let index = (local_y / self.cell_h) as usize * self.cols + col;
        (col < self.cols && index < self.count && self.lower(index + 1) > self.lower(index))
            .then(|| self.lower(index))
    }
}

/// 悬停仅影响绘制，不改变网格命中、缓存尺寸或拖放位置。
#[derive(Default)]
pub(crate) struct Zoom {
    index: Option<usize>,
    start: Option<std::time::Instant>,
    from: f32,
    target: f32,
}

impl Zoom {
    /// 同格反向从当前比例继续，换格或滚动时不沿用上一项的缩放。
    pub fn change(&mut self, next: Option<usize>, now: std::time::Instant, animate: bool) {
        let index = next.or(self.index);
        self.from = index.map_or(0., |i| self.amount(i, now));
        self.index = index;
        self.target = if next.is_some() { 1. } else { 0. };
        self.start = (animate && self.from != self.target).then_some(now);
    }

    pub fn running(&self, now: std::time::Instant) -> bool {
        self.start
            .is_some_and(|t| now.saturating_duration_since(t).as_millis() < 110)
    }

    pub fn amount(&self, index: usize, now: std::time::Instant) -> f32 {
        if self.index != Some(index) {
            return 0.;
        }
        let Some(start) = self.start else {
            return self.target;
        };
        let t = (now.saturating_duration_since(start).as_secs_f32() / 0.110).min(1.);
        self.from + (self.target - self.from) * t * t * (3. - 2. * t)
    }
}

/// 每盒的滚动与悬停只在本次会话有效，保留高精度滚轮不足一个刻度的余量。
#[derive(Default)]
pub(crate) struct GridState {
    scroll: i32,
    remainder: i32,
    pub hovered: Option<usize>,
    pub zoom: Zoom,
    pub header_hot: bool,
}

impl GridState {
    /// 绘制、悬停、点击与拖放共享同一份稀疏网格。
    #[allow(clippy::too_many_arguments)]
    pub fn arranged<'a>(
        &mut self,
        w: i32,
        h: i32,
        dpi: u32,
        items: &'a [crate::model::Item],
        icon: u8,
        labels: Option<bool>,
        hide: bool,
    ) -> Grid<'a> {
        let n = items.partition_point(|it| it.slot.is_some());
        let pinned = &items[..n];
        let tail = pinned.last().and_then(|i| i.slot).map_or(0, |v| v + 1);
        let mut grid =
            Grid::configured(w, h, dpi, tail + items.len() - n, self.scroll, icon, labels)
                .hide_header(hide);
        grid.pinned = pinned;
        grid.tail = tail;
        self.scroll = grid.scroll;
        grid
    }
    #[cfg(test)]
    /// 缩放、增减条目时再按当前客户区约束滚动位置。
    pub fn layout(&mut self, w: i32, h: i32, dpi: u32, count: usize) -> Grid<'static> {
        let grid = Grid::new(w, h, dpi, count, self.scroll);
        self.scroll = grid.scroll;
        grid
    }

    /// 每个滚轮刻度滚动一行，抵达边缘后不再重绘。
    pub fn wheel(&mut self, grid: &Grid, delta: i16) -> bool {
        if grid.height <= grid.header_height || grid.max_scroll == 0 {
            return false;
        }
        self.remainder += i32::from(delta);
        let rows = self.remainder / 120;
        self.remainder %= 120;
        let next = (grid.scroll - rows * grid.cell_h as i32).clamp(0, grid.max_scroll);
        if next == self.scroll {
            return false;
        }
        self.scroll = next;
        self.hovered = None;
        true
    }

    /// 复用绘制网格的偏移，滚动后同一鼠标位置对应新的条目。
    pub fn hover(&mut self, grid: &Grid, x: i32, y: i32) -> bool {
        let next = grid.hit(x, y);
        let changed = self.hovered != next;
        self.hovered = next;
        changed
    }
}

/// 系统跟踪提示按屏幕工作区定位，名称不受盒窗宽度和折叠裁剪影响。
pub(crate) struct NameTip {
    hwnd: windows::Win32::Foundation::HWND,
    _text: Vec<u16>,
}

impl NameTip {
    /// 只在悬停条目变化时创建。文本缓冲区与提示窗同寿命，保留中文和 & 符号。
    pub fn show(
        owner: windows::Win32::Foundation::HWND,
        name: &str,
        x: i32,
        y: i32,
    ) -> Option<Self> {
        use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::UI::Controls::*;
        use windows::Win32::UI::WindowsAndMessaging::*;
        use windows::core::{PCWSTR, PWSTR};
        let mut text: Vec<_> = name.encode_utf16().chain([0]).collect();
        let mut point = POINT { x, y: y + 22 };
        // 安全：当前线程持有盒窗，发送的工具结构同步读取，文本由返回对象持有。
        unsafe {
            if !ClientToScreen(owner, &mut point).as_bool() {
                return None;
            }
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                TOOLTIPS_CLASSW,
                PCWSTR::null(),
                WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX),
                0,
                0,
                0,
                0,
                Some(owner),
                None,
                None,
                None,
            )
            .ok()?;
            let info = TTTOOLINFOW {
                cbSize: size_of::<TTTOOLINFOW>() as u32,
                hwnd: owner,
                uId: 1,
                uFlags: TTF_TRACK | TTF_TRANSPARENT,
                lpszText: PWSTR(text.as_mut_ptr()),
                ..Default::default()
            };
            let tip = Self { hwnd, _text: text };
            let param = LPARAM((&raw const info) as isize);
            if SendMessageW(hwnd, TTM_ADDTOOLW, None, Some(param)).0 == 0 {
                return None;
            }
            SendMessageW(hwnd, TTM_SETMAXTIPWIDTH, None, Some(LPARAM(600)));
            let pos = point.x as u16 as usize | ((point.y as u16 as usize) << 16);
            SendMessageW(hwnd, TTM_TRACKPOSITION, None, Some(LPARAM(pos as isize)));
            SendMessageW(hwnd, TTM_TRACKACTIVATE, Some(WPARAM(1)), Some(param));
            Some(tip)
        }
    }
}

impl Drop for NameTip {
    fn drop(&mut self) {
        // 安全：只在创建提示的 STA 销毁自有窗口，随后才释放文本缓冲区。
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

/// 只在同一条目、同一次显示中接受松手。位置使用物理像素，时间使用系统消息时间。
#[derive(Default)]
pub(crate) struct ItemClick {
    pressed: Option<(String, Option<u64>, (i32, i32))>,
    last: Option<(String, Option<u64>, u32)>,
}

impl ItemClick {
    pub fn down(&mut self, id: &str, token: Option<u64>, point: (i32, i32)) {
        self.pressed = Some((id.to_owned(), token, point));
    }
    pub fn active(&self) -> bool {
        self.pressed.is_some()
    }
    pub fn cancel(&mut self) {
        self.pressed = None;
    }
    /// 越过阈值后即使移回原处也不再启动。
    pub fn motion(
        &mut self,
        (x, y): (i32, i32),
        (dx, dy): (i32, i32),
    ) -> Option<(String, Option<u64>)> {
        if let Some((_, _, (a, b))) = &self.pressed
            && ((x - a).abs() >= dx || (y - b).abs() >= dy)
        {
            return self.pressed.take().map(|(id, session, _)| (id, session));
        }
        None
    }
    /// 双击只执行一次，消息时间在系统计数器回绕时仍可比较。
    pub fn up(&mut self, id: &str, token: Option<u64>, now: u32, interval: u32) -> bool {
        let Some((original, session, _)) = self.pressed.take() else {
            return false;
        };
        if original != id || token != session {
            return false;
        }
        if let Some((last, prev, time)) = &self.last
            && last == id
            && *prev == token
            && now.wrapping_sub(*time) <= interval
        {
            return false;
        }
        self.last = Some((original, token, now));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p17_open_same_item_threshold_cancel_and_double_click() {
        let mut click = ItemClick::default();
        let down = |c: &mut ItemClick| c.down("a", Some(9), (30, 50));
        let up = |c: &mut ItemClick, id: &str, time| c.up(id, Some(9), time, 500);
        down(&mut click);
        assert!(!up(&mut click, "b", 10));
        down(&mut click);
        click.motion((34, 50), (4, 4));
        assert!(!up(&mut click, "a", 20));
        down(&mut click);
        click.cancel();
        assert!(!up(&mut click, "a", 30));
        down(&mut click);
        assert!(!click.up("a", Some(10), 40, 500));
        down(&mut click);
        assert!(up(&mut click, "a", 100));
        down(&mut click);
        assert!(!up(&mut click, "a", 200));
        down(&mut click);
        assert!(up(&mut click, "a", 700));
    }

    #[test]
    fn p16_grid_scroll_hover_and_clip() {
        let mut view = GridState::default();
        let first = view.layout(640, 400, 192, 100);
        assert_eq!(first.origin(4), (8., 120.));
        assert!(view.hover(&first, 90, 130));
        assert_eq!(view.hovered, Some(0));
        assert!(view.wheel(&first, -120));
        assert_eq!(view.hovered, None);
        let next = view.layout(640, 400, 192, 100);
        assert_eq!(next.hit(90, 130), Some(4));
        assert_eq!(next.hit(90, 71), None);
        assert_eq!(next.visible(), 0..20);
        assert!(view.wheel(&next, 120));
        assert!(!view.wheel(&first, 120));
        let folded = view.layout(640, 72, 192, 100);
        assert!(!view.wheel(&folded, -120));
        assert!(!view.wheel(&first, -60));
        assert!(view.wheel(&first, -60));
        assert_eq!(view.layout(640, 400, 192, 1).scroll, 0);
    }

    #[test]
    fn hidden_header_grid() {
        for dpi in [96, 120, 144, 192] {
            let px = |v: i32| v * dpi / 96;
            let g = Grid::sized(px(304), px(88), dpi as u32, 16, 100, 20).hide_header(true);
            assert_eq!(g.capacity(), (8, 2));
            assert_eq!(g.scroll, 0);
            assert!(!g.header(px(284), px(18)));
            assert_eq!(g.hit(px(26), px(18)), Some(0));
            assert_eq!(g.marker(px(26), px(18)).0, 0);
            assert_eq!(g.origin(0).1, 6.);
        }
    }

    #[test]
    fn fix_grid_fixed_capacity() -> anyhow::Result<()> {
        use crate::model::Base;
        let mut base = Base::default();
        base.appearance.icon_dip = 20;
        let b = &mut base.boxes[0];
        b.fixed_grid = true;
        b.layout.width = 196;
        b.layout.height = 124;
        let id = b.id.clone();
        for i in 0..10 {
            base.add_item(&id, &format!("{i}.url"))?;
        }
        let first = base.boxes[0].items[0].id.clone();
        let saved = base.clone();
        assert!(base.place_item(&first, &id, 10, |_| Ok(())).is_err());
        assert_eq!(base, saved);
        let other = base.create_box("另一个")?;
        let incoming = base.add_item(&other, "外部.url")?;
        assert!(base.place_item(&incoming, &id, 9, |_| Ok(())).is_err());
        base.place_item(&first, &id, 9, |_| Ok(()))?;
        assert_eq!(base.boxes[0].items[9].id, first);
        Ok(())
    }

    #[test]
    fn r14_fixed_grid_rounding() {
        // 逻辑宽度换算物理像素时会舍入，不能因此丢掉刚增加的最后一列。
        for dpi in [96, 120, 144, 168, 192] {
            for cols in 1..=12 {
                let w = ((16 + cols * 33) as f32 * dpi as f32 / 96.).round() as i32;
                let h = (118. * dpi as f32 / 96.).round() as i32;
                let g = Grid::sized(w, h, dpi, 0, 0, 17);
                assert_eq!(g.capacity(), (cols, 2), "dpi {dpi}");
            }
        }
    }
    #[test]
    fn panel_capacity_counts_only_complete_rows() {
        // 预览统计完整单元格，和滚动深度、条目总数以及屏幕缩放无关。
        for (w, h, dpi, expected) in [
            (320, 200, 96, (4, 2)),
            (480, 300, 144, (4, 2)),
            (168, 130, 96, (2, 1)),
            (320, 197, 96, (4, 1)),
            (320, 36, 96, (4, 0)),
        ] {
            assert_eq!(Grid::new(w, h, dpi, 100, 35).capacity(), expected);
        }
    }

    #[test]
    fn sparse_grid_move_swap_restart_and_zoom() -> anyhow::Result<()> {
        use crate::model::{Base, BoxState};
        let mut b = Base::default();
        let id = b.boxes[0].id.clone();
        let a = b.add_item(&id, "A.lnk")?;
        let second = b.add_item(&id, "B.lnk")?;
        let before = b.clone();
        assert!(
            b.place_item(&a, &id, 5, |_| anyhow::bail!("模拟保存失败"))
                .is_err()
        );
        assert_eq!(before, b);
        b.place_item(&a, &id, 5, |_| Ok(()))?;
        let mut b: Base = serde_json::from_slice(&serde_json::to_vec(&b)?)?;
        for dpi in [96, 120, 144, 192] {
            for size in [16, 20, 32, 40, 56] {
                let px = |dip: f32| (dip * dpi as f32 / 96.).round() as i32;
                let mut view = GridState::default();
                let g = view.arranged(
                    px(320.),
                    px(400.),
                    dpi,
                    &b.boxes[0].items,
                    size,
                    None,
                    false,
                );
                assert_eq!(g.icon_size(), px(size as f32) as u32);
                assert_eq!(g.visible(), 0..2);
                for slot in 0..7 {
                    let (x, y) = g.origin(slot);
                    let (x, y) = (px(x + 10.), px(y + 10.));
                    assert_eq!(g.marker(x, y).0, slot);
                    assert_eq!(
                        g.hit(x, y),
                        match slot {
                            1 => Some(0),
                            5 => Some(1),
                            _ => None,
                        }
                    );
                }
            }
        }
        b.place_item(&second, &id, 5, |_| Ok(()))?;
        assert_eq!(b.boxes[0].items[0].id, a);
        assert_eq!(b.boxes[0].items[0].slot, Some(1));
        let dest = BoxState::new("其他");
        let target = dest.id.clone();
        b.boxes.push(dest);
        b.add_item(&target, "C.lnk")?;
        b.place_item(&a, &target, 0, |_| Ok(()))?;
        assert_eq!(b.boxes[1].items[0].id, a);
        assert_eq!(b.boxes[1].items[1].slot, None);
        assert_eq!(b.boxes[0].items[0].slot, Some(5));
        b.validate()
    }

    #[test]
    fn p16_grid() {
        for dpi in [96, 120, 144, 192] {
            let px = |dip: i32| dip * dpi as i32 / 96;
            let grid = |n, scroll| Grid::new(px(332), px(192), dpi, n, scroll);
            let empty = grid(0, 100);
            assert_eq!(empty.scroll, 0);
            assert!(empty.visible().is_empty());
            assert_eq!(empty.hit(px(30), px(60)), None);
            let one = grid(1, 0);
            assert_eq!(one.hit(px(30), px(60)), Some(0));
            assert_eq!(one.hit(px(120), px(60)), None);
            assert_eq!(one.hit(px(30), px(30)), None);
            assert!(one.menu(px(310), px(15)));
            assert_eq!(one.icon_size(), px(40) as u32);
            let many = grid(100, -50);
            assert_eq!(many.scroll, 0);
            assert_eq!(many.visible(), 0..12);
            assert_eq!(many.hit(px(298), px(140)), Some(7));
            assert_eq!(many.insertion(px(300), px(140)), 8);
            let bottom = grid(100, i32::MAX);
            assert_eq!(bottom.visible().end, 100);
            assert_eq!(bottom.hit(px(290), px(150)), Some(99));
            assert_eq!(bottom.insertion(px(290), px(150)), 100);
            assert_eq!(bottom.insertion(px(20), px(20)), 100);
        }
        assert!(Grid::new(330, 36, 96, 100, 180).visible().is_empty());
    }
}

#[cfg(test)]
#[test]
fn motion_hover_reverse() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let mid = now + Duration::from_millis(55);
    let end = mid + Duration::from_millis(110);
    let mut zoom = Zoom::default();
    zoom.change(Some(2), now, true);
    assert_eq!(zoom.amount(2, now), 0.);
    let value = zoom.amount(2, mid);
    assert!(value > 0. && value < 1.);
    zoom.change(None, mid, true);
    assert_eq!(zoom.amount(2, mid), value);
    assert_eq!(zoom.amount(2, end), 0.);
    zoom.change(Some(3), end, false);
    assert_eq!(zoom.amount(3, end), 1.);
    assert_eq!(zoom.amount(2, end), 0.);
    assert!(!zoom.running(end));
}
