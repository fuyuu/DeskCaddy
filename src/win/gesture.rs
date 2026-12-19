//! 桌面空白双击。钩子、命中检查和 UI 分属三个线程，任何不确定的命中都放弃。
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    System::{
        Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        LibraryLoader::GetModuleHandleW,
        Threading::GetCurrentThreadId,
        Variant::{VARIANT, VT_I4},
    },
    UI::{
        Accessibility::{AccessibleObjectFromWindow, IAccessible},
        Input::KeyboardAndMouse::GetDoubleClickTime,
        WindowsAndMessaging::*,
    },
};
use windows::core::Interface;

pub(super) const WM_GESTURE: u32 = WM_APP + 8;

#[derive(Clone, Copy)]
enum Event {
    Down(POINT, u32),
    Up(POINT, u32),
    Move(POINT),
    Cancel,
}

/// 只暂存未完成的按下和上一次有效点击，不保留历史。
#[derive(Default)]
struct Detector {
    down: Option<(POINT, u32)>,
    first: Option<(POINT, u32)>,
}

fn near(a: POINT, b: POINT, (x, y): (i32, i32)) -> bool {
    a.x.abs_diff(b.x) <= x.max(0) as u32 && a.y.abs_diff(b.y) <= y.max(0) as u32
}

impl Detector {
    /// 时间按两次按下计算，使用回绕差处理系统毫秒计数器溢出。
    fn feed(
        &mut self,
        event: Event,
        ms: u32,
        extent: (i32, i32),
        mut blank: impl FnMut(POINT) -> bool,
    ) -> bool {
        match event {
            Event::Cancel => *self = Self::default(),
            Event::Move(p) => {
                if self.down.is_some_and(|(at, _)| !near(at, p, extent)) {
                    *self = Self::default();
                }
            }
            Event::Down(p, time) => {
                if self.down.is_some() || !blank(p) {
                    *self = Self::default();
                } else {
                    self.down = Some((p, time));
                }
            }
            Event::Up(p, time) => {
                let Some((at, start)) = self.down.take() else {
                    self.first = None;
                    return false;
                };
                if time.wrapping_sub(start) > ms || !near(at, p, extent) || !blank(p) {
                    self.first = None;
                    return false;
                }
                if let Some((prev, t)) = self.first.take()
                    && start.wrapping_sub(t) <= ms
                    && near(prev, at, extent)
                    && blank(prev)
                    && blank(at)
                {
                    // 整对消费，三击中的第二击不能再作为新起点。
                    return true;
                }
                self.first = Some((at, start));
            }
        }
        false
    }
}

/// 仅承认 MSAA 明确返回列表自身。图标、文字、子对象和空 VARIANT 都拒绝。
fn list_self(hit: &VARIANT) -> bool {
    hit.vt() == VT_I4 && i32::try_from(hit).ok() == Some(CHILDID_SELF as i32)
}

fn class_is(hwnd: HWND, name: &str) -> bool {
    let mut buf = [0u16; 64];
    // 安全：只读系统窗口类名，缓冲区在调用期间有效。
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    n > 0 && buf[..n as usize].iter().copied().eq(name.encode_utf16())
}

/// 每次重新定位 Explorer 的桌面列表，不缓存重启前的 HWND 或辅助功能接口。
fn desktop_at(p: POINT) -> Option<HWND> {
    // 安全：只读取命中窗口及其实际父链，失效句柄或无法识别的窗口一律返回未知。
    unsafe {
        let shell = GetShellWindow();
        let list = WindowFromPoint(p);
        if shell.is_invalid() || !class_is(list, "SysListView32") {
            return None;
        }
        let view = GetParent(list).ok()?;
        let root = GetParent(view).ok()?;
        if !class_is(view, "SHELLDLL_DefView") || (root != shell && !class_is(root, "WorkerW")) {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(shell, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        for hwnd in [list, view, root] {
            let mut owner = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
            if owner != pid {
                return None;
            }
        }
        Some(list)
    }
}

/// 在检查线程调用 MSAA。跨进程查询期间窗口可能切换，返回前再核实一次。
fn blank_at(p: POINT) -> Option<HWND> {
    let list = desktop_at(p)?;
    let mut raw = std::ptr::null_mut();
    // 安全：本线程已初始化 COM，按 IAccessible 的 IID 接收一个拥有引用的接口，
    // 成功后交给 Rust 包装类型管理，VARIANT 和接口都在本线程释放。
    unsafe {
        AccessibleObjectFromWindow(list, OBJID_CLIENT.0 as u32, &IAccessible::IID, &mut raw)
            .ok()?;
        if raw.is_null() {
            return None;
        }
        let accessible = IAccessible::from_raw(raw);
        let hit = accessible.accHitTest(p.x, p.y).ok()?;
        if !list_self(&hit) {
            return None;
        }
    }
    (desktop_at(p) == Some(list)).then_some(list)
}

/// 序号缺口表示检查线程来不及接收，丢弃整对候选而不阻塞输入。
struct Sender {
    tx: mpsc::SyncSender<(u32, Event)>,
    seq: u32,
    held: bool,
}
thread_local! {
    static SINK:RefCell<Option<Sender>>=const {RefCell::new(None)};
}

/// 回调不查询桌面、不访问 COM 或文件，仅转发按键和按住期间的坐标。
unsafe extern "system" fn mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && l.0 != 0 {
        // 安全：HC_ACTION 的 lParam 在回调期间指向系统提供的 MSLLHOOKSTRUCT。
        let input = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
        let _ = SINK.try_with(|slot| {
            let Ok(mut cell) = slot.try_borrow_mut() else {
                return;
            };
            let Some(sink) = cell.as_mut() else { return };
            let event = if input.flags & LLMHF_INJECTED != 0 {
                if !sink.held && w.0 as u32 == WM_MOUSEMOVE {
                    return;
                }
                Event::Cancel
            } else {
                match w.0 as u32 {
                    WM_LBUTTONDOWN => Event::Down(input.pt, input.time),
                    WM_LBUTTONUP => Event::Up(input.pt, input.time),
                    WM_MOUSEMOVE if sink.held => Event::Move(input.pt),
                    WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_MOUSEWHEEL
                    | WM_MOUSEHWHEEL => Event::Cancel,
                    _ => return,
                }
            };
            sink.held = matches!(event, Event::Down(..) | Event::Move(_));
            sink.seq = sink.seq.wrapping_add(1);
            let _ = sink.tx.try_send((sink.seq, event));
        });
    }
    // 安全：无论是否识别都将原参数传给下一钩子，不吞掉任何鼠标消息。
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// 专用钩子线程先创建消息队列，确保启动成功后立即关闭也能收到退出消息。
fn listen(tx: mpsc::SyncSender<(u32, Event)>, ready: mpsc::Sender<Result<u32>>) {
    // 安全：钩子在当前线程安装和卸载，回调地址在进程整个生命周期内有效。
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let hook = GetModuleHandleW(None)
            .and_then(|module| SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), Some(module.into()), 0));
        let hook = match hook {
            Ok(h) => h,
            Err(err) => {
                let _ = ready.send(Err(err.into()));
                return;
            }
        };
        SINK.replace(Some(Sender {
            tx,
            seq: 0,
            held: false,
        }));
        if ready.send(Ok(GetCurrentThreadId())).is_ok() {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
        }
        let _ = UnhookWindowsHookEx(hook);
        SINK.take();
    }
}

/// 工作线程空闲时阻塞等待；一对点击必须命中同一个桌面列表。
fn detect(
    rx: mpsc::Receiver<(u32, Event)>,
    running: Arc<AtomicBool>,
    control: usize,
    generation: usize,
    ready: mpsc::Sender<Result<()>>,
) {
    // 安全：独立线程初始化 MTA，所有辅助功能对象均在反初始化前释放。
    if let Err(err) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        let _ = ready.send(Err(err.into()));
        return;
    }
    let _ = ready.send(Ok(()));
    let mut detector = Detector::default();
    let mut view = None;
    let mut last = 0u32;
    loop {
        // 不长时间保留单击位置。仅在存在候选时限时等待，其余时间完全阻塞。
        let received = if detector.down.is_some() || detector.first.is_some() {
            // 安全：只读取用户的系统双击时间。
            let timeout = std::time::Duration::from_millis(unsafe { GetDoubleClickTime() } as u64);
            match rx.recv_timeout(timeout) {
                Ok(input) => input,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    detector = Detector::default();
                    view = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if let Ok(input) = rx.recv() {
            input
        } else {
            break;
        };
        let (seq, event) = received;
        if !running.load(Ordering::Acquire) {
            break;
        }
        if seq != last.wrapping_add(1) {
            detector = Detector::default();
        }
        last = seq;
        if detector.down.is_none() && detector.first.is_none() {
            view = None;
        }
        // 安全：读取系统当前双击矩形的半宽半高及时间，不修改任何设置。
        let (time, extent) = unsafe {
            (
                GetDoubleClickTime(),
                (
                    GetSystemMetrics(SM_CXDOUBLECLK) / 2,
                    GetSystemMetrics(SM_CYDOUBLECLK) / 2,
                ),
            )
        };
        let paired = detector.feed(event, time, extent, |p| {
            let Some(hwnd) = blank_at(p) else {
                return false;
            };
            *view.get_or_insert(hwnd) == hwnd
        });
        if paired && running.load(Ordering::Acquire) {
            // 安全：只投递代次编号，不传递坐标或线程本地指针。窗口端丢弃过期消息。
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(control as _)),
                    WM_GESTURE,
                    WPARAM(generation),
                    LPARAM(0),
                );
            }
        }
    }
    // 安全：仅在本线程成功初始化后执行一次。
    unsafe {
        CoUninitialize();
    }
}

/// 每次启用分配独立代次。关闭时只等待钩子卸载，不在 UI 线程等待可能迟缓的 Explorer。
pub(super) struct Listener {
    hook: Option<JoinHandle<()>>,
    thread_id: u32,
    running: Arc<AtomicBool>,
    pub generation: usize,
}
impl Listener {
    pub fn start(control: HWND) -> Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        let running = Arc::new(AtomicBool::new(true));
        let active = running.clone();
        let address = control.0 as usize;
        let (tx, rx) = mpsc::sync_channel(32);
        let (ready, started) = mpsc::channel();
        thread::Builder::new()
            .name("DeskCaddy MSAA".into())
            .spawn(move || detect(rx, active, address, generation, ready))?;
        started.recv().context("桌面识别线程启动失败")??;
        let (ready, started) = mpsc::channel();
        let hook = thread::Builder::new()
            .name("DeskCaddy gesture".into())
            .spawn(move || listen(tx, ready))?;
        let thread_id = started.recv().context("手势线程启动失败")??;
        Ok(Self {
            hook: Some(hook),
            thread_id,
            running,
            generation,
        })
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        // 安全：线程 ID 在钩子线程建好消息队列后返回，只通知该线程退出。
        if let Some(hook) = self.hook.take()
            && !hook.is_finished()
            && unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok()
        {
            let _ = hook.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p22_click_msaa_requires_explicit_self() {
        assert!(list_self(&VARIANT::from(0i32)));
        // 图标及其文字属于子项，空值和可转换为 0 的字符串也不能视为自身。
        assert!(!list_self(&VARIANT::from(1i32)));
        assert!(!list_self(&VARIANT::from("0")));
        assert!(!list_self(&VARIANT::default()));
    }

    #[test]
    fn p22_click_recheck_both_points_and_release() {
        let mut detector = Detector::default();
        let a = POINT { x: 0, y: 10 };
        let b = POINT { x: 2, y: 10 };
        for event in [Event::Down(a, 0), Event::Up(a, 10), Event::Down(b, 30)] {
            assert!(!detector.feed(event, 500, (2, 2), |_| true));
        }
        // 第二次松手时第一点已变为非空白，放弃这一对。
        assert!(!detector.feed(Event::Up(b, 50), 500, (2, 2), |p| p.x != 0));
        detector.feed(Event::Down(b, 60), 500, (2, 2), |_| true);
        assert!(!detector.feed(Event::Up(POINT { x: 2, y: 13 }, 61), 500, (2, 2), |_| true));
    }

    // 合成的鼠标事件仅供状态机测试，不安装真实系统钩子。
    fn clicks(input: &[(u32, i32, bool)]) -> usize {
        let mut detector = Detector::default();
        input
            .iter()
            .filter(|&&(time, x, blank)| {
                let at = POINT { x, y: 10 };
                detector.feed(Event::Down(at, time), 500, (2, 2), |_| blank);
                detector.feed(Event::Up(at, time.wrapping_add(1)), 500, (2, 2), |_| blank)
            })
            .count()
    }

    #[test]
    fn p22_click_time_distance_icon_and_unknown() {
        assert_eq!(clicks(&[(100, 10, true), (600, 12, true)]), 1);
        assert_eq!(clicks(&[(100, 10, true), (601, 10, true)]), 0);
        assert_eq!(clicks(&[(100, 10, true), (300, 13, true)]), 0);
        assert_eq!(clicks(&[(100, 10, true), (300, 10, false)]), 0);
        assert_eq!(clicks(&[(100, 10, false), (300, 10, true)]), 0);
        assert_eq!(clicks(&[(u32::MAX, 10, true), (10, 10, true)]), 1);
        assert_eq!(
            clicks(&[(100, 10, true), (150, 10, true), (200, 10, true)]),
            1
        );
    }

    #[test]
    fn p22_click_move_and_unknown() {
        let mut detector = Detector::default();
        let p = POINT { x: -100, y: 40 };
        let q = POINT { x: -100, y: 45 };
        for event in [
            Event::Down(p, 10),
            Event::Move(q),
            Event::Move(p),
            Event::Up(p, 30),
            Event::Down(p, 40),
            Event::Up(p, 50),
        ] {
            assert!(!detector.feed(event, 500, (2, 2), |_| true));
        }
        assert!(!detector.feed(Event::Down(p, 60), 500, (2, 2), |_| false));
        assert!(!detector.feed(Event::Up(p, 61), 500, (2, 2), |_| false));
    }

    #[test]
    fn p22_click_drag_cancels_even_when_back_at_origin() {
        let mut detector = Detector::default();
        let p = POINT { x: 50, y: 60 };
        for event in [
            Event::Down(p, 10),
            Event::Up(p, 15),
            Event::Down(p, 100),
            Event::Cancel,
            Event::Up(p, 105),
            Event::Down(p, 150),
            Event::Up(p, 160),
        ] {
            assert!(!detector.feed(event, 500, (2, 2), |_| true));
        }
    }
}
