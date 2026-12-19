//! 折叠高度与标题栏手势。时间由宿主传入，测试无需等待真实动画。

use super::boxes::TITLE_HEIGHT_DIP;
use std::time::{Duration, Instant};

/// 物理像素高度只决定可见范围，完整布局高度留给内容滚动和下次展开。
#[derive(Clone, Copy)]
pub(crate) struct Viewport {
    title: i32,
    expanded: i32,
}

impl Viewport {
    /// 固定标题栏位置，底边不足时裁短内容视口。
    pub fn new(dpi: u32, height_dip: i32, remaining: i32) -> Self {
        let scale = dpi as f64 / 96.0;
        let title = (TITLE_HEIGHT_DIP as f64 * scale).round() as i32;
        let expanded = (height_dip as f64 * scale).round() as i32;
        let limit = remaining.max(1);
        Self {
            title: title.min(limit),
            expanded: expanded.max(title).min(limit),
        }
    }

    /// 折叠时窗口和命中范围都只保留标题栏。
    pub fn height(self, collapsed: bool) -> i32 {
        if collapsed { self.title } else { self.expanded }
    }
}

/// 只记录当前这一段动画；反向时以当前采样高度开始新的一段。
#[derive(Clone, Copy)]
pub(crate) struct Fold {
    start: Instant,
    from: i32,
    pub collapsed: bool,
    pub target: i32,
}

impl Fold {
    /// 禁用动画时将起点直接放到终点，不启动定时器。
    pub fn new(start: Instant, from: i32, collapsed: bool, area: Viewport, animate: bool) -> Self {
        let target = area.height(collapsed);
        Self {
            start,
            from: if animate { from } else { target },
            collapsed,
            target,
        }
    }

    /// 按经过时间平滑加减速；漏帧或延迟投递也能在结束时精确到达目标。
    pub fn frame(self, now: Instant) -> (i32, bool) {
        const DURATION: Duration = Duration::from_millis(180);
        let elapsed = now.saturating_duration_since(self.start);
        if self.from == self.target || elapsed >= DURATION {
            return (self.target, true);
        }
        let t = elapsed.as_secs_f64() / DURATION.as_secs_f64();
        let eased = t * t * (3.0 - 2.0 * t);
        (
            (self.from as f64 + (self.target - self.from) as f64 * eased).round() as i32,
            false,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Toggle,
    Hide,
    Arrow,
}

/// 以客户区物理像素判断标题栏和菜单，右边界与下边界不计入。
fn hit(x: i32, y: i32, width: i32, dpi: u32) -> Option<Action> {
    let scale = dpi as f64 / 96.0;
    if !(0..width).contains(&x)
        || !(0..(TITLE_HEIGHT_DIP as f64 * scale).round() as i32).contains(&y)
    {
        None
    } else if x >= width - (32.0 * scale).round() as i32 {
        Some(Action::Hide)
    } else if x >= width - (64. * scale).round() as i32 {
        Some(Action::Arrow)
    } else {
        Some(Action::Toggle)
    }
}

/// 每个窗口独立跟踪一次按下，拖动或失去捕获后不再响应松开。
#[derive(Default)]
pub(crate) struct Press(Option<(i32, i32, Option<Action>)>);

impl Press {
    /// 空白处只允许拖动，松手没有单击动作。
    pub fn blank(&mut self, x: i32, y: i32) {
        self.0 = Some((x, y, None));
    }

    /// 只有在标题或菜单上按下才需要捕获鼠标。
    pub fn down(&mut self, x: i32, y: i32, width: i32, dpi: u32) -> bool {
        self.0 = hit(x, y, width, dpi).map(|action| (x, y, Some(action)));
        self.0.is_some()
    }

    /// 超过系统阈值后消费本次按下，菜单区域不能发起移动。
    pub fn drag(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> bool {
        let Some((sx, sy, action)) = self.0 else {
            return false;
        };
        if (x - sx).abs() < dx && (y - sy).abs() < dy {
            return false;
        }
        self.0 = None;
        matches!(action, None | Some(Action::Toggle))
    }

    /// 按下与松开必须命中同一区域。
    pub fn up(&mut self, x: i32, y: i32, width: i32, dpi: u32) -> Option<Action> {
        let (_, _, action) = self.0.take()?;
        let action = action?;
        hit(x, y, width, dpi).filter(|&end| end == action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn p09_fold_reverse_and_stop() {
        let now = Instant::now();
        let area = Viewport::new(144, 200, 600);
        let closing = Fold::new(now, 300, true, area, true);
        let mid = now + Duration::from_millis(90);
        assert_eq!(closing.frame(mid), (177, false));
        let opening = Fold::new(mid, closing.frame(mid).0, false, area, true);
        assert_eq!(opening.frame(mid), (177, false));
        assert_eq!(opening.frame(mid + Duration::from_millis(180)), (300, true));
        // 最终窗口只留下 36 DIP 标题栏，原面板区域全部释放。
        assert_eq!(closing.frame(now + Duration::from_millis(180)), (54, true));
        assert_eq!(closing.frame(now + Duration::from_secs(1)), (54, true));
    }

    #[test]
    fn p09_fold_rapid_clicks_and_viewport() {
        let mut now = Instant::now();
        let area = Viewport::new(96, 240, 97);
        let mut motion = Fold::new(now, 97, false, area, false);
        for _ in 0..10 {
            now += Duration::from_millis(23);
            let height = motion.frame(now).0;
            motion = Fold::new(now, height, !motion.collapsed, area, true);
            assert_eq!(motion.frame(now).0, height);
        }
        assert!(!motion.collapsed);
        assert_eq!(motion.frame(now + Duration::from_millis(180)), (97, true));
        // 系统关闭动画时立即到位，极小工作区也不越过屏幕底边。
        assert_eq!(Fold::new(now, 97, true, area, false).frame(now), (36, true));
        assert_eq!(Viewport::new(144, 240, 40).height(false), 40);
    }

    #[test]
    fn p09_fold_click_and_drag() {
        let mut press = Press::default();
        press.down(50, 15, 320, 96);
        assert_eq!(press.up(51, 16, 320, 96), Some(Action::Toggle));
        press.down(300, 10, 320, 96);
        assert_eq!(press.up(300, 10, 320, 96), Some(Action::Hide));
        for dpi in [96, 120, 144, 192] {
            let px = |v: i32| v * dpi as i32 / 96;
            for (x, expected) in [(272, Action::Arrow), (304, Action::Hide)] {
                press.down(px(x), px(14), px(320), dpi);
                assert_eq!(press.up(px(x), px(14), px(320), dpi), Some(expected));
            }
        }
        press.down(50, 15, 320, 96);
        assert!(!press.drag(52, 16, 4, 4));
        assert!(press.drag(60, 15, 4, 4));
        assert_eq!(press.up(50, 15, 320, 96), None);
        press.down(70, 90, 320, 96);
        assert_eq!(press.up(70, 10, 320, 96), None);
    }
}
