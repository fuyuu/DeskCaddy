//! 专注与休息由用户分别开始。仅运行时占用窗口计时器，停用或退出丢弃本轮。
use super::*;
use std::time::Duration;

#[derive(Clone, Copy)]
struct Timer {
    rest: bool,
    left: Duration,
    deadline: Option<Instant>,
    completed: bool,
}
const FOCUS: Duration = Duration::from_secs(25 * 60);
const BREAK: Duration = Duration::from_secs(5 * 60);
const READY: Timer = Timer {
    rest: false,
    left: FOCUS,
    deadline: None,
    completed: false,
};
thread_local! {
    static TIMER:Cell<Timer>=const{Cell::new(READY)};
}
// 仅测试时将本轮截止时间设为当前时刻，仍通过原生计时消息切换。
#[cfg(test)]
pub(in crate::win::host) fn expire() {
    let mut t = TIMER.get();
    assert!(t.deadline.is_some());
    t.deadline = Some(Instant::now());
    TIMER.set(t);
}

pub(super) fn reset() {
    TIMER.set(READY)
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Toggle,
    Reset,
}

impl Timer {
    // 单调时钟按截止时间计算，消息迟到只切换一次，暂停保留不足一秒的余量。
    fn remaining(self, now: Instant) -> Duration {
        self.deadline
            .map_or(self.left, |end| end.saturating_duration_since(now))
    }
    fn advance(&mut self, now: Instant, action: Option<Action>) -> Option<&'static str> {
        if self.remaining(now).is_zero() {
            self.rest = !self.rest;
            self.left = if self.rest { BREAK } else { FOCUS };
            self.deadline = None;
            self.completed = true;
            return Some(if self.rest {
                "专注结束，请休息 5 分钟"
            } else {
                "休息结束，可以开始下一轮专注"
            });
        }
        match action {
            Some(Action::Reset) => *self = READY,
            Some(Action::Toggle) => {
                self.completed = false;
                if self.deadline.is_some() {
                    self.left = self.remaining(now);
                    self.deadline = None;
                } else {
                    self.deadline = Some(now + self.left);
                }
            }
            None => {}
        }
        None
    }
}

pub(in crate::win::host::panel) struct View {
    pub rest: bool,
    pub time: String,
    pub status: &'static str,
    pub action: &'static str,
}

// 向上取整，最后一秒仍显示 00:01。
pub(super) fn view() -> View {
    let t = TIMER.get();
    let seconds = t
        .remaining(Instant::now())
        .as_nanos()
        .div_ceil(1_000_000_000);
    let running = t.deadline.is_some();
    let paused = !running && t.left < if t.rest { BREAK } else { FOCUS };
    View {
        rest: t.rest,
        time: format!("{:02}:{:02}", seconds / 60, seconds % 60),
        status: match (t.rest, t.completed, paused, running) {
            (true, true, ..) => "专注结束，请休息",
            (false, true, ..) => "休息结束，准备专注",
            (true, _, true, _) => "休息已暂停",
            (false, _, true, _) => "专注已暂停",
            (true, ..) => "休息中",
            (false, _, _, true) => "专注中",
            _ => "准备专注",
        },
        action: if running {
            "暂停"
        } else if paused {
            "继续"
        } else if t.rest {
            "开始休息"
        } else {
            "开始专注"
        },
    }
}

// 同绘制使用 320 单位宽度，两个按钮之间留空。
pub(super) fn click(h: HWND, l: LPARAM, width: i32) {
    if width <= 0 {
        return;
    }
    let scale = |v: i16| i32::from(v) * 320 / width;
    let (x, y) = (scale(l.0 as i16), scale((l.0 >> 16) as i16));
    if !(166..210).contains(&y) {
        return;
    }
    match x {
        20..152 => update(h, Some(Action::Toggle)),
        168..300 => update(h, Some(Action::Reset)),
        _ => {}
    }
}

pub(super) fn update(h: HWND, action: Option<Action>) {
    let mut timer = TIMER.get();
    let running = timer.deadline.is_some();
    let notice = timer.advance(Instant::now(), action);
    // 安全：只操作当前窗口线程的番茄钟，编号 1 与对齐辅助线独立。
    unsafe {
        if running && timer.deadline.is_none() {
            let _ = KillTimer(Some(h), 1);
        }
        if !running && timer.deadline.is_some() && SetTimer(Some(h), 1, 1000, None) == 0 {
            super::super::super::notify_user("无法启动番茄钟");
            return;
        }
    }
    TIMER.set(timer);
    let _ = paint::widget(h, None, values(POMODORO));
    if let Some(text) = notice {
        // 桌面上保留阶段提示，托盘可用时再发出一次通知。
        super::super::super::TRAY.with_borrow(|tray| {
            if let Some(tray) = tray {
                tray.event(text);
            }
        });
    }
}

// 虚拟时间覆盖延迟消息、暂停、恢复、阶段边界及重置。
#[test]
fn pomodoro_phases() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut t = READY;
    let toggle = Some(Action::Toggle);
    t.advance(start, toggle);
    t.advance(at(1250), toggle);
    assert_eq!(
        t.remaining(at(2000000)),
        FOCUS - Duration::from_millis(1250)
    );
    t.advance(at(2000000), toggle);
    assert_eq!(t.advance(at(3498749), None), None);
    assert_eq!(
        t.advance(at(3498750), None),
        Some("专注结束，请休息 5 分钟")
    );
    assert!(t.rest && t.deadline.is_none());
    assert_eq!(t.advance(at(4000000), None), None);
    t.advance(at(4000000), toggle);
    assert_eq!(
        t.advance(at(4301000), None),
        Some("休息结束，可以开始下一轮专注")
    );
    assert!(!t.rest && t.deadline.is_none());
    t.advance(at(4302000), toggle);
    t.advance(at(4303000), Some(Action::Reset));
    assert_eq!(t.remaining(at(5000000)), FOCUS);
}
