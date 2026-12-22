//! 窗口宿主：一个 STA 消息线程持有控制窗、托盘与各盒 HWND。
//!
//! 宿主负责窗口生命周期与消息分发；常驻数据与会话状态放在线程局部的 [`App`] 里，
//! 这样托盘菜单和盒窗回调都能同线程访问，不需要跨线程共享。
//! 所有窗口都必须在创建它们的线程上销毁，因此注册表同样放在线程局部存储里。

mod actions;
mod alignment;
mod groups;
mod panel;
mod surface;
pub(super) use actions::busy as restore_busy;
use actions::{manual_snapshot, restore_item};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::Instant;

use windows::System::DispatcherQueueController;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::Win32::Graphics::DirectWrite::IDWriteFactory;
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_PER_MONITOR_AWARE,
    GetAwarenessFromDpiAwarenessContext, GetDpiForWindow, GetThreadDpiAwarenessContext,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, FindWindowExW,
    GetCursorPos, GetMessageW, GetWindowTextW, HMENU, HWND_MESSAGE, IDC_ARROW, IsWindowVisible,
    LoadCursorW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
    SetWindowPos, SetWindowTextW, ShowWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TRACK_POPUP_MENU_FLAGS, TrackPopupMenu, TranslateMessage, UnregisterClassW, WINDOW_STYLE,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_LBUTTONUP, WM_NCDESTROY, WM_RBUTTONUP, WNDCLASSEXW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::model::{Appearance, Base, Launch, Session, Shown};
use crate::session::Paths;
use crate::store;
use crate::ui::appearance;
use crate::ui::boxes::{self, BoxView};
use crate::ui::device::Device;
use crate::ui::fold::{Action, Fold, Press, Viewport};
use crate::ui::grid::{GridState, NameTip};
use crate::ui::scene::{DEFAULT_RADIUS_DIP, Scene};
use crate::win::drop_target;
use crate::win::hotkey::{Action as HotkeyAction, Hotkeys};
use crate::win::icons::{Icons, WM_ICONS};
use crate::win::layer::{Layer, apply_layer};
use crate::win::monitor::{self, Rect};
use crate::win::tray::{Command, Tray, WM_TRAY};
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::WM_HOTKEY;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, KillTimer, SM_CXDRAG, SM_CYDRAG, SPI_GETCLIENTAREAANIMATION, SetTimer,
    SystemParametersInfoW, WM_CAPTURECHANGED, WM_MOUSEMOVE, WM_TIMER,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, HTCAPTION, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_LBUTTONDOWN,
    WM_MOVING, WM_NCLBUTTONDOWN, WM_SETTINGCHANGE,
};
use windows::Win32::UI::WindowsAndMessaging::{WM_MOUSEWHEEL, WM_SHOWWINDOW, WM_SIZE};

/// 窗口类名，控制窗与盒窗共用同一个类。
const CLASS_NAME: PCWSTR = w!("DeskCaddy.Host");
/// 改名对话框的窗口类名，可激活。
const RENAME_CLASS: PCWSTR = w!("DeskCaddy.Rename");

/// 请求退出的自定义消息，发给控制窗即结束消息循环。
pub const WM_REQUEST_QUIT: u32 = WM_APP + 1;

/// 验收用层级切换消息：`wParam` 是 [`Layer::from_index`] 的序号。
pub const WM_LAYER: u32 = WM_APP + 4;

/// 唤起已有实例的界面：第二个实例启动时发给第一个实例的控制窗。
pub const WM_SHOW_ALL: u32 = WM_APP + 5;
/// 延迟到当前绘制和借用结束后重建设备。
const WM_REBUILD: u32 = WM_APP + 6;
/// 桌面入口只请求打开面板，不改变常驻或临时唤出状态。
const WM_SHOW_PANEL: u32 = WM_APP + 9;

/// 盒窗菜单命令：重命名。
const BOX_CMD_RENAME: usize = 1;
/// 盒窗菜单命令：折叠或展开。
const BOX_CMD_COLLAPSE: usize = 2;
/// 右键菜单中的位置锁定开关。
const BOX_CMD_LOCK: usize = 3;
const BOX_RESTORE: usize = 4;
const BOX_DELETE: usize = 5;
// 外形命令与动态转移菜单分开编号。
const BOX_SHAPE: usize = 6;
const BOX_RESET_SIZE: usize = 7;
const BOX_TRANSFER: usize = 100;
/// 定时器按窗口隔离，只在折叠动画期间存在。
const ZOOM_TIMER: usize = 11;
const AUTO_TIMER: usize = 13;
const FOLD_TIMER: usize = 9;
/// 合并同一批图标完成通知，避免每个图标单独提交整个合成表面。
const ICON_FRAME_TIMER: usize = 10;

/// `TPM_NOACTIVATE`（0x0010）：菜单显示时不激活窗口。
const TPM_NOACTIVATE_RAW: u32 = 0x0010;

/// 窗口身份。控制窗固定为 0，盒窗由宿主分配。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowId(pub u32);

/// 控制窗的固定身份。
pub const CONTROL: WindowId = WindowId(0);

/// 窗口角色，用于区分系统消息入口与盒窗口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 隐藏控制窗，接收系统消息与退出请求。
    Control,
    /// 收纳盒窗口。
    Box,
}

/// 窗口事件处理器。返回 `None` 表示交回默认窗口过程。
pub type Handler = Box<dyn FnMut(WindowId, u32, WPARAM, LPARAM) -> Option<LRESULT>>;

struct Slot {
    id: WindowId,
    role: Role,
    /// 处理器在调用期间被临时取出，避免回调里再发消息时重复借用注册表。
    handler: Option<Handler>,
}

/// 窗口注册表。键为 HWND 的数值，便于按句柄分发。
#[derive(Default)]
pub struct Registry {
    slots: BTreeMap<isize, Slot>,
}

impl Registry {
    /// 登记一个窗口。句柄或身份重复时拒绝，避免两条记录指向同一扇窗。
    pub fn insert(&mut self, hwnd: HWND, id: WindowId, role: Role, handler: Handler) -> bool {
        let key = hwnd.0 as isize;
        if self.slots.contains_key(&key) || self.slots.values().any(|slot| slot.id == id) {
            return false;
        }
        self.slots.insert(
            key,
            Slot {
                id,
                role,
                handler: Some(handler),
            },
        );
        true
    }

    /// 移除一个窗口。重复移除返回 `None`，保证不会重复释放。
    pub fn remove(&mut self, hwnd: HWND) -> Option<(WindowId, Role)> {
        self.slots
            .remove(&(hwnd.0 as isize))
            .map(|slot| (slot.id, slot.role))
    }

    /// 按身份查句柄。
    pub fn hwnd(&self, id: WindowId) -> Option<HWND> {
        self.slots
            .iter()
            .find(|(_, slot)| slot.id == id)
            .map(|(key, _)| HWND(*key as *mut core::ffi::c_void))
    }

    /// 取出处理器准备调用，同时带回窗口身份。
    fn take_handler(&mut self, hwnd: HWND) -> Option<(WindowId, Handler)> {
        let slot = self.slots.get_mut(&(hwnd.0 as isize))?;
        let id = slot.id;
        slot.handler.take().map(|handler| (id, handler))
    }

    /// 归还处理器。窗口已被移除时直接丢弃，由注册表负责释放。
    fn restore_handler(&mut self, hwnd: HWND, handler: Handler) {
        if let Some(slot) = self.slots.get_mut(&(hwnd.0 as isize))
            && slot.handler.is_none()
        {
            slot.handler = Some(handler);
        }
    }

    /// 当前登记的全部句柄，按身份排序，便于稳定释放。
    fn handles(&self) -> Vec<(WindowId, HWND)> {
        let mut all: Vec<(WindowId, HWND)> = self
            .slots
            .iter()
            .map(|(key, slot)| (slot.id, HWND(*key as *mut core::ffi::c_void)))
            .collect();
        all.sort_by_key(|(id, _)| *id);
        all
    }
}

/// 每段动画固定标题栏锚点和 DPI，每帧无需再枚举显示器。
#[derive(Clone, Copy)]
struct Animation {
    automatic: bool,
    motion: Fold,
    rect: Rect,
    dpi: u32,
}

/// 应用状态：常驻数据、会话与盒 ID 到窗口身份的映射。
pub struct App {
    /// 隔离路径集合，保存配置时使用。
    paths: Paths,
    /// 常驻数据。
    base: Base,
    /// 未确认的外观只用于渲染，常规保存仍然读取 Base。
    preview: Option<Appearance>,
    /// 会话状态：手势隐藏与临时唤出。
    session: Session,
    /// 注册随应用状态释放，必须早于控制窗销毁。
    hotkeys: Hotkeys,
    /// 只有允许手势的常驻会话持有监听器。
    gesture: Option<super::gesture::Listener>,
    /// 只读打开时不再保存，避免覆盖比本程序新的配置或损坏现场。
    read_only: bool,
    /// 盒 ID → 窗口身份。
    boxes: BTreeMap<String, WindowId>,
    /// 各盒独立记录滚动位置，所有盒共享一个 Shell 线程和缓存预算。
    grids: BTreeMap<String, GridState>,
    icons: Option<Icons>,
    pending_icons: BTreeMap<String, Instant>,
    effects_enabled: bool,
    /// 动画中间状态不进入配置，结束后才提交最终折叠状态。
    // 自动收起只改变当前视图，保留手动折叠偏好。
    auto_hidden: std::collections::BTreeSet<String>,
    folds: BTreeMap<String, Animation>,
    /// 只有正在移动或缩放的盒子显示容量。
    preview_grid: Option<String>,
    /// 下一个窗口身份。
    next_id: u32,
}

type RenameCallback = Box<dyn FnOnce(String)>;
thread_local! {
    /// 注册表只属于创建窗口的 STA 线程，窗口回调同线程读取，无需加锁。
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::default());
    /// 每个盒窗的合成场景，同样只属于 UI 线程。
    static SCENES: RefCell<BTreeMap<WindowId, Scene>> = const { RefCell::new(BTreeMap::new()) };
    /// 验收消息批量切换时，记录每个盒窗前置前的层级。
    static LAYER_BEFORE: RefCell<BTreeMap<WindowId, Layer>> = const { RefCell::new(BTreeMap::new()) };
    /// 应用状态；`Host::launch` 之后才有值。
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// UI 线程共享的合成设备。
    static DEVICE: RefCell<Option<Device>> = const { RefCell::new(None) };
    /// 正式托盘图标。
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    /// 改名对话框的确认回调。
    static RENAME: RefCell<Option<RenameCallback>> = const { RefCell::new(None) };
    /// Explorer 重建任务栏时广播的消息编号。
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

/// 按句柄分发消息。处理器调用期间不持有注册表借用，允许回调里再次发消息。
fn dispatch(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    let (id, mut handler) = REGISTRY.with(|cell| cell.borrow_mut().take_handler(hwnd))?;
    // 仅原型窗口保留背景切换，正式盒窗右键打开操作菜单。
    if msg == WM_RBUTTONUP && APP.with(|app| app.borrow().is_none()) {
        SCENES.with(|cell| {
            if let Some(scene) = cell.borrow_mut().get_mut(&id)
                && let Err(err) = scene.toggle()
            {
                eprintln!("切换背景失败：{err:#}");
            }
        });
    }
    // 处理器里的 panic 不允许继续向外传播，这里就地拦下。
    let result = catch_unwind(AssertUnwindSafe(|| handler(id, msg, wparam, lparam)));
    REGISTRY.with(|cell| cell.borrow_mut().restore_handler(hwnd, handler));
    result.ok().flatten()
}

/// 把全部盒窗切到同一层级（验收消息用）。
///
/// 切到临时前置时记下每个盒窗原先是常驻还是隐藏，收回时按记录恢复。
pub fn set_layer_all(layer: Layer) {
    let handles = REGISTRY.with(|cell| cell.borrow().handles());
    for (id, hwnd) in handles {
        if id == CONTROL {
            continue;
        }
        let target = match layer {
            Layer::Temporary => {
                // SAFETY: 只查询可见性，句柄来自注册表且有效。
                let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
                let before = if visible {
                    Layer::Resident
                } else {
                    Layer::Hidden
                };
                LAYER_BEFORE.with(|cell| {
                    cell.borrow_mut().insert(id, before);
                });
                Layer::Temporary
            }
            Layer::Resident | Layer::Hidden => LAYER_BEFORE
                .with(|cell| cell.borrow_mut().remove(&id))
                .unwrap_or(layer),
        };
        if let Err(err) = apply_layer(hwnd, target) {
            eprintln!("切换层级失败（{id:?}）：{err:#}");
        }
    }
}

/// 冲突及启动失败通过托盘提示；无托盘时仍保留诊断信息。
pub(crate) fn notify_user(message: &str) {
    eprintln!("{message}");
    TRAY.with(|cell| {
        if let Some(tray) = cell.borrow_mut().as_mut() {
            tray.notice(message);
        }
    });
}

/// 仅在唤出期间占用 Esc，冲突不阻断唤出。
fn sync_escape() {
    let conflict = APP.with(|cell| {
        let mut cell = cell.borrow_mut();
        let app = cell.as_mut()?;
        app.hotkeys.escape(app.session.summoning()).err()?;
        Some(format!(
            "Esc 不可用，请用 {} 或托盘菜单收回。",
            app.base.hotkey
        ))
    });
    if let Some(message) = conflict {
        notify_user(&message);
    }
}

/// 热键只改变临时会话，不解除手势隐藏，也不保存位置。
fn on_hotkey(id: i32) {
    let action = APP.with(|cell| cell.borrow().as_ref()?.hotkeys.action(id));
    let Some(action) = action else { return };
    // 场景键不进入临时唤出，也不需要打开设置窗口。
    if let HotkeyAction::Scene(slot) = action {
        if let Err(e) = panel::scene(slot, false) {
            notify_user(&format!("场景切换失败：{e:#}"));
        }
        return;
    }
    finish_all_folds();
    let entering = APP.with(|cell| {
        let mut cell = cell.borrow_mut();
        let Some(app) = cell.as_mut() else {
            return false;
        };
        if app.session.dismiss() || action == HotkeyAction::Cancel {
            return false;
        }
        app.session.summon(&app.base);
        true
    });
    // 唤出时只调层级，不重新计算两个屏幕上的物理位置。
    update_layers(!entering);
    if !entering || APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.base.search_on_summon)) {
        panel::quick(entering);
    }
}

/// 启动请求发出前在 UI 线程取令牌，未唤出时无需收回。
pub fn summon_token() -> Option<u64> {
    APP.with(|cell| cell.borrow().as_ref()?.session.summon_token())
}

/// 在 UI 线程消费启动结果，上一轮迟到的结果不能打断当前动画或会话。
pub fn on_launch_result(token: u64, result: Launch, reason: &str) {
    if summon_token() != Some(token) {
        return;
    }
    if result != Launch::Failed {
        finish_all_folds();
    }
    let accepted = APP.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .is_some_and(|app| app.session.launch(token, result))
    });
    if !accepted {
        return;
    }
    if result == Launch::Failed {
        notify_user(&format!("启动失败，收纳盒保持打开。{reason}"));
    } else {
        refresh_layers();
    }
}

/// 恢复布局后按会话状态刷新每个盒窗的层级。
fn refresh_layers() {
    if summon_token().is_none() {
        panel::quick(false);
    }
    update_layers(true);
}

fn update_layers(restore: bool) {
    sync_gesture();
    sync_escape();
    let pairs: Vec<(String, WindowId)> = APP.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|app| {
                app.boxes
                    .iter()
                    .map(|(id, window)| (id.clone(), *window))
                    .collect()
            })
            .unwrap_or_default()
    });
    for (box_id, window) in pairs {
        let Some(hwnd) = REGISTRY.with(|cell| cell.borrow().hwnd(window)) else {
            continue;
        };
        let layer = APP.with(|cell| {
            let cell = cell.borrow();
            let app = cell.as_ref()?;
            Some(match app.session.shown(&app.base, &box_id)? {
                Shown::Temporary(_) => Layer::Temporary,
                Shown::Resident => Layer::Resident,
                Shown::Hidden => Layer::Hidden,
            })
        });
        if let Some(layer) = layer {
            // 收回临时视图时重新套用常驻坐标。
            if restore
                || APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.auto_hidden.contains(&box_id)))
            {
                restore_position(hwnd, window, &box_id);
            } else {
                repaint_box(&box_id);
            }
            if let Err(err) = apply_layer(hwnd, layer) {
                eprintln!("切换层级失败（{box_id}）：{err:#}");
            }
        }
    }
}

/// 折叠时仍需保留展开入口，鼠标与拖放按当前会话的布局命中。
fn header_hidden(app: &App, id: &str) -> Option<bool> {
    let b = app.base.box_by_id(id)?;
    let collapsed = match app.session.shown(&app.base, id)? {
        Shown::Temporary(l) => l.collapsed,
        _ => b.layout.collapsed || app.auto_hidden.contains(id),
    };
    Some(b.hide_title && !collapsed)
}

/// 初次创建、设备恢复和重绘都使用同一份可见状态。
fn box_view(box_id: &str) -> Option<BoxView> {
    APP.with(|cell| {
        let cell = cell.borrow();
        let app = cell.as_ref()?;
        let mut view = boxes::view(&app.base, box_id)?;
        view.header_hot = app.grids.get(box_id).is_some_and(|g| g.header_hot);
        // 收起时由窗口底边逐步裁剪内容，完成后才切换为纯标题栏。
        if app.folds.contains_key(box_id) {
            view.collapsed = false;
        } else if let Some(Shown::Temporary(layout)) = app.session.shown(&app.base, box_id) {
            view.collapsed = layout.collapsed;
        } else {
            view.collapsed |= app.auto_hidden.contains(box_id);
        }
        // 旧配置或右键折叠后保留展开入口，展开后恢复无标题模式。
        view.hide_title &= !view.collapsed;
        Some(view)
    })
}

pub(super) fn redraw_drop_panel() {
    panel::redraw_files();
}
#[cfg(test)]
pub(super) fn test_panel() -> HWND {
    panel::window().unwrap()
}

/// 只读模式不接收拖入，快照不含窗口句柄或 COM 指针。
pub(super) fn drop_snapshot(id: &str) -> Option<(Paths, Base)> {
    APP.with(|cell| {
        let cell = cell.borrow();
        let app = cell.as_ref()?;
        if app.read_only || !app.boxes.contains_key(id) {
            return None;
        }
        app.base.box_by_id(id)?;
        Some((app.paths.clone(), app.base.clone()))
    })
}

/// 工作线程已逐项提交索引，只合并该盒的内容，保留等待期间用户更新的界面状态。
pub(super) fn commit_drop(id: &str, items: Vec<crate::model::Item>) {
    APP.with(|cell| {
        if let Some(state) = cell
            .borrow_mut()
            .as_mut()
            .and_then(|app| app.base.box_mut(id))
        {
            state.items = items;
        }
    });
    panel::refresh();
}

/// 松手后先归还 OLE 控制权，再把高亮消失与条目变化一起提交。
pub(super) fn queue_paint(id: &str) {
    let first = APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return false;
        };
        let first = app.pending_icons.is_empty();
        app.pending_icons
            .entry(id.to_owned())
            .or_insert_with(Instant::now);
        first
    });
    if !first {
        return;
    }
    let control = REGISTRY.with_borrow(|r| r.hwnd(CONTROL));
    // 安全：仅在本线程的控制窗口安装短时定时器，不传回调指针。
    if control.is_none() || unsafe { SetTimer(control, ICON_FRAME_TIMER, 60, None) } == 0 {
        flush_paints(true);
    }
}

/// 同一盒内尽量等本批图标就绪再绘制，慢链接最多延迟约半秒，避免一直饿死刷新。
fn flush_paints(force: bool) -> bool {
    let (ids, empty) = APP.with_borrow_mut(|slot| {
        let mut ids = Vec::new();
        let Some(app) = slot.as_mut() else {
            return (ids, true);
        };
        app.pending_icons.retain(|id, first| {
            if !force
                && first.elapsed().as_millis() < 450
                && app.icons.as_ref().is_some_and(|icons| icons.loading(id))
            {
                return true;
            }
            ids.push(id.clone());
            false
        });
        (ids, app.pending_icons.is_empty())
    });
    for id in ids {
        repaint_box(&id);
    }
    empty
}

/// 合成前景时先绘制拖入高亮，标题栏在折叠时也能显示反馈。
fn paint_box(
    ctx: &ID2D1DeviceContext,
    w: f32,
    h: f32,
    font: &IDWriteFactory,
    view: &BoxView,
) -> Result<()> {
    use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
    let mut style = active_style().unwrap_or_default();
    // 容量预览、实际绘制与请求图标使用同一个盒子的尺寸。
    if let Some((size, classic)) = APP.with_borrow(|s| {
        let b = s.as_ref()?.base.box_by_id(&view.id)?;
        Some((b.icon_dip, b.classic))
    }) {
        style.icon_dip = size.unwrap_or(style.icon_dip);
        if classic {
            style.tile_opacity = 0;
        }
    }
    let light = crate::ui::wallpaper::current(&style).0;
    let ink = if light { 0.1 } else { 1. };
    if style.theme == crate::model::Theme::Glass || style.border_opacity > 0 {
        crate::ui::scene::glass_finish(
            ctx,
            w,
            h,
            if view.circular {
                w.min(h) * 0.5
            } else {
                style.radius_dip
            },
            &style,
        )?;
    }
    // 圆形内容放进内接正方形，标题、网格和插入线共享同一坐标原点。
    // 边缘短线标明可以拖动的位置，折叠时隐藏。
    if !view.collapsed && !view.hide_title && h > 90. {
        // 安全：画刷和矩形都只在本次绘制期间使用。
        unsafe {
            let grip = ctx.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: ink,
                    g: ink,
                    b: ink,
                    a: 0.36,
                },
                None,
            )?;
            ctx.FillRectangle(
                &D2D_RECT_F {
                    left: w - 6.,
                    right: w - 4.,
                    top: h / 2. - 11.,
                    bottom: h / 2. + 11.,
                },
                &grip,
            );
            ctx.FillRectangle(
                &D2D_RECT_F {
                    left: w / 2. - 11.,
                    right: w / 2. + 11.,
                    top: h - 6.,
                    bottom: h - 4.,
                },
                &grip,
            );
        }
    }
    // 留白取整到物理像素，避免非整数缩放下绘制和命中相差一列。
    let (mut dx, mut dy) = (0., 0.);
    // 安全：当前设备上下文及输出地址在绘制期间有效。
    unsafe {
        ctx.GetDpi(&mut dx, &mut dy);
    }
    let inset = (content_inset(view.circular, w, h) * dx / 96.).round() * 96. / dx;
    let (w, h) = (w - 2. * inset, h - 2. * inset);
    if inset > 0. {
        // 安全：保留合成表面分配的绘制原点，再叠加圆形内边距。
        unsafe {
            let mut transform = windows_numerics::Matrix3x2::default();
            ctx.GetTransform(&mut transform);
            transform.M31 += inset;
            transform.M32 += inset;
            ctx.SetTransform(&transform);
        }
    }
    let preview = APP.with_borrow(|s| {
        s.as_ref()
            .is_some_and(|a| a.preview_grid.as_ref() == Some(&view.id))
    });
    let dpi = dx.round().max(1.) as u32;
    let (pw, ph) = ((w * dx / 96.).round() as i32, (h * dy / 96.).round() as i32);
    let slots = preview.then(|| {
        // 折叠移动时按展开尺寸显示容量，标题栏内不绘制格线。
        if view.collapsed
            && let Some(l) = current_layout(&view.id)
        {
            let (width, height) = if l.circular {
                (l.diameter, l.diameter)
            } else {
                (l.width, l.height)
            };
            let pad = content_inset(l.circular, width as f32, height as f32);
            return crate::ui::grid::Grid::configured(
                (width as f32 - 2. * pad).round() as i32,
                (height as f32 - 2. * pad).round() as i32,
                96,
                0,
                0,
                style.icon_dip,
                view.filenames,
            );
        }
        crate::ui::grid::Grid::configured(pw, ph, dpi, 0, 0, style.icon_dip, view.filenames)
            .hide_header(view.hide_title)
    });
    // 白色主题下文字和格线切换为深色，保证背景与前景同步。

    boxes::paint(ctx, w, h, font, view, slots.as_ref(), light)?;
    // 绘制表面已按实际 DPI 设置，跨屏首帧直接使用新尺寸。

    APP.with_borrow_mut(|slot| {
        let Some(app) = slot.as_mut() else {
            return Ok(());
        };
        let Some(state) = app.base.box_by_id(&view.id) else {
            return Ok(());
        };
        let grid_state = app.grids.entry(view.id.clone()).or_default();
        let grid = grid_state.arranged(
            pw,
            ph,
            dpi,
            &state.items,
            style.icon_dip,
            view.filenames,
            view.hide_title,
        );
        let hidden = matches!(app.session.shown(&app.base, &view.id), Some(Shown::Hidden));
        let active = !view.collapsed && !hidden;
        if let Some(icons) = app.icons.as_mut() {
            let requests = if active {
                &state.items[grid.visible()]
            } else {
                &[]
            };
            icons.show(&view.id, &app.paths, requests, grid.icon_size());
        }
        if !active {
            grid_state.hovered = None;
            grid_state.zoom = Default::default();
            return Ok(());
        }
        crate::ui::scene::paint_grid(
            ctx,
            font,
            &grid,
            &state.items,
            app.icons.as_mut(),
            grid_state,
            light,
            style.tile_opacity,
        )
    })?;
    // 落点框在图标之后绘制，保留磨砂底和图标本色。无效或离开的拖动不留高亮。
    if let Some((left, top, right, bottom)) = drop_target::line(&view.id) {
        use windows::Win32::Graphics::Direct2D::{
            D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_DASH, D2D1_ROUNDED_RECT,
            D2D1_STROKE_STYLE_PROPERTIES,
        };
        // 安全：画刷与虚线样式只在当前表面的 BeginDraw 到 EndDraw 区间使用。
        unsafe {
            let blue = |a| {
                ctx.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.47,
                        b: 0.92,
                        a,
                    },
                    None,
                )
            };
            let ink = blue(0.98)?;
            let dash = ctx.GetFactory()?.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES {
                    dashStyle: D2D1_DASH_STYLE_DASH,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    ..Default::default()
                },
                None,
            )?;
            if !view.circular {
                let radius = style.radius_dip.min(w.min(h) / 2.);
                ctx.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: 0.7,
                            top: 0.7,
                            right: w - 0.7,
                            bottom: h - 0.7,
                        },
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &ink,
                    1.2,
                    None,
                );
            }
            if bottom > top + 2. {
                let tile = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left,
                        top,
                        right,
                        bottom,
                    },
                    radiusX: 8.,
                    radiusY: 8.,
                };
                let fill = blue(0.14)?;
                ctx.FillRoundedRectangle(&tile, &fill);
                ctx.DrawRoundedRectangle(&tile, &ink, 1.45, &dash);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(super) static PAINT_COUNT: Cell<usize> = const { Cell::new(0) };
}

/// 重绘一个盒窗的前景，用于改名或条目数量变化。
pub(super) fn repaint_box(box_id: &str) {
    #[cfg(test)]
    PAINT_COUNT.set(PAINT_COUNT.get() + 1);
    let Some(view) = box_view(box_id) else { return };
    let window = APP.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|app| app.boxes.get(box_id).copied())
    });
    let Some(window) = window else { return };
    DEVICE.with(|cell| {
        let cell = cell.borrow();
        let Some(device) = cell.as_ref() else { return };
        SCENES.with(|scenes| {
            let scenes = scenes.borrow();
            let Some(scene) = scenes.get(&window) else {
                return;
            };
            let painter = |ctx: &ID2D1DeviceContext, w: f32, h: f32, dwrite: &IDWriteFactory| {
                paint_box(ctx, w, h, dwrite, &view)
            };
            if let Err(err) = scene.repaint(device, &painter) {
                eprintln!("重绘盒窗失败（{box_id}）：{err:#}");
                request_rebuild();
            }
        });
    });
}

/// 获取全局可见偏好，新建盒和恢复的设备也要显示当前预览。
pub(crate) fn active_style() -> Option<Appearance> {
    APP.with(|cell| {
        let cell = cell.borrow();
        let app = cell.as_ref()?;
        let mut style = app.preview.as_ref().unwrap_or(&app.base.appearance).clone();
        panel::preview(&mut style);
        Some(style)
    })
}

/// 取消时清空草稿，回到最近一次成功应用的外观。
pub(crate) fn preview_style(style: Option<Appearance>) {
    let old_ink = active_style().map(|s| crate::ui::wallpaper::current(&s).0);
    let glass = active_style().is_some_and(|s| s.theme == crate::model::Theme::Glass);
    APP.with(|cell| {
        if let Some(app) = cell.borrow_mut().as_mut() {
            app.preview = style;
        }
    });
    refresh_styles();
    // 玻璃高光属于前景，调整透明度或取消预览时也要同步更新。
    if glass || old_ink != active_style().map(|s| crate::ui::wallpaper::current(&s).0) {
        repaint_all_boxes();
    }
}

/// 先复制盒子标识，重绘过程中允许再次借用应用状态。
fn repaint_all_boxes() {
    let ids = APP.with_borrow(|s| {
        s.as_ref()
            .map(|a| a.boxes.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    });
    for id in ids {
        repaint_box(&id);
    }
}

pub(crate) fn configured_gesture() -> bool {
    APP.with_borrow(|slot| slot.as_ref().is_some_and(|a| a.base.desktop_gesture))
}

/// 仅在模式切换时安装或撤销监听。失败时保留快捷键和托盘。
fn sync_gesture() {
    let control = REGISTRY.with_borrow(|r| r.hwnd(CONTROL));
    let error = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if !app.session.accepts_gesture(&app.base) || control.is_none() {
            app.gesture.take();
        } else if app.gesture.is_none() {
            match super::gesture::Listener::start(control?) {
                Ok(listener) => app.gesture = Some(listener),
                Err(err) => return Some(err),
            }
        }
        None
    });
    if let Some(err) = error {
        notify_user(&format!("桌面手势不可用，请使用快捷键或托盘。{err:#}"));
    }
}

/// 设置窗显示最后一次成功保存的组合，启动冲突时也可直接改键。
pub(crate) fn configured_hotkey() -> String {
    APP.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|app| app.base.hotkey.clone())
            .unwrap_or_default()
    })
}

/// 未自定义时留空，避免把默认位置固化成特定用户的绝对路径。
pub(crate) fn configured_backup() -> Option<std::path::PathBuf> {
    APP.with(|cell| cell.borrow().as_ref()?.base.backup.clone())
}

/// 只有持有当前 UI 宿主的线程可以显示决策框，无法提示时保守取消。
pub fn backup_before_import(job: &crate::backup::Job<'_>) -> crate::backup::Outcome {
    if !APP.with(|cell| cell.borrow().is_some()) {
        return crate::backup::Outcome::Cancelled;
    }
    job.run(appearance::backup_decision)
}

/// 仅设置窗口读取登录项状态，隔离环境返回不可用。
pub(crate) fn configured_startup() -> Result<Option<bool>> {
    APP.with_borrow(|slot| super::startup::status(&slot.as_ref().context("应用尚未初始化")?.paths))
}

/// 新热键可用后再修改自启项，配置写入失败时同时回滚。
pub(crate) fn commit_settings(
    style: &Appearance,
    key: &str,
    backup: Option<&Path>,
    gesture: bool,
    startup: Option<bool>,
) -> Result<()> {
    if drop_target::busy() {
        bail!("正在移入，请完成后再保存设置");
    }
    APP.with(|cell| {
        let mut cell = cell.borrow_mut();
        let app = cell.as_mut().context("应用尚未初始化")?;
        if app.read_only {
            bail!("配置只读，无法保存设置");
        }
        let mut next = app.base.clone();
        // 已保存的备份盘暂时离线时仍允许修改其他设置。
        if backup != app.base.backup.as_deref() {
            next.backup = backup
                .map(|dir| crate::backup::validate_root(&app.paths, dir))
                .transpose()?;
        }
        next.appearance = style.clone();
        next.desktop_gesture = gesture;
        next.hotkey = key.trim().to_owned();
        app.hotkeys.replace(&next.hotkey, || {
            super::startup::apply(&app.paths, startup, || store::save(&app.paths, &next))
        })?;
        app.base = next;
        // 关闭手势后解除手势隐藏，保留常驻偏好和临时布局。
        if !gesture {
            app.session.clear_gesture();
        }
        app.preview = None;
        Ok::<(), anyhow::Error>(())
    })?;
    refresh_layers();
    // 高级设置保存后刷新面板中的快捷键和外观值。
    panel::refresh();
    if startup == Some(true) {
        notify_user("已写入并核对登录启动项。实际登录启动还取决于 Windows 的启动应用设置。");
    }
    Ok(())
}

/// 仅由实际绘制失败触发一次异步恢复；失败后等系统通知或再次打开设置。
fn request_rebuild() {
    if let Some(hwnd) = REGISTRY.with(|cell| cell.borrow().hwnd(CONTROL)) {
        // 安全：同线程控制窗，消息不携带任何临时指针。
        let _ = unsafe { PostMessageW(Some(hwnd), WM_REBUILD, WPARAM(0), LPARAM(0)) };
    }
}

/// 初次显示或设备恢复时补建缺失场景，滑动预览只复用已有视觉树。
fn style_box(id: &str, window: WindowId, style: &Appearance, effects: bool) -> Result<bool> {
    // 合成裁剪与系统命中区域都按短边一半限制圆角，折叠后自然成为胶囊。
    let mut local = style.clone();
    if current_layout(id).is_some_and(|l| l.circular) {
        local.radius_dip = 4096.;
    }
    let style = &local;
    if !SCENES.with(|cell| cell.borrow().contains_key(&window)) {
        let hwnd = REGISTRY
            .with(|cell| cell.borrow().hwnd(window))
            .context("找不到盒窗")?;
        let view = box_view(id).context("找不到收纳盒")?;
        let mut client = RECT::default();
        // 安全：注册表持有当前窗口，客户区矩形可写，尺寸与当前折叠帧一致。
        let dpi = unsafe {
            GetClientRect(hwnd, &mut client)?;
            GetDpiForWindow(hwnd)
        };
        let scene = DEVICE.with(|cell| {
            let cell = cell.borrow();
            let device = cell.as_ref().context("图形设备不可用")?;
            Scene::new_with(
                device,
                hwnd,
                client.right,
                client.bottom,
                dpi,
                style.radius_dip,
                &|ctx, w, h, font| paint_box(ctx, w, h, font, &view),
            )
        })?;
        SCENES.with(|cell| cell.borrow_mut().insert(window, scene));
    }
    SCENES.with(|cell| {
        cell.borrow_mut()
            .get_mut(&window)
            .context("场景已释放")?
            .apply_style(style, effects)
    })
}

/// 仅根据应用内磨砂偏好、高对比度策略和场景实际结果决定提示。
fn refresh_styles() {
    let Some(style) = active_style() else { return };
    let windows = APP.with(|cell| cell.borrow().as_ref().unwrap().boxes.clone());
    let effects = style.frosted && appearance::blur_allowed();
    APP.with_borrow_mut(|slot| {
        if let Some(app) = slot.as_mut() {
            app.effects_enabled = effects;
        }
    });
    let mut degraded = false;
    let mut failed = false;
    DEVICE.with(|cell| {
        if cell.borrow().is_none() {
            match Device::new() {
                Ok(device) => *cell.borrow_mut() = Some(device),
                Err(err) => {
                    eprintln!("图形设备重建失败：{err:#}");
                    failed = true;
                }
            }
        }
    });
    for (id, window) in windows {
        match style_box(&id, window, &style, effects) {
            Ok(available) => degraded |= !available,
            Err(err) => {
                eprintln!("更新盒窗外观失败：{err:#}");
                failed = true;
            }
        }
    }
    let notice = if failed {
        "图形设备或场景不可用，预览受限。恢复后将重试。"
    } else if degraded && style.opacity == 0 {
        "背景完全透明，暂用普通透明模式。提高不透明度可恢复磨砂。"
    } else if degraded && style.opacity == 100 {
        "底色完全遮住背景，暂用普通透明模式。降低不透明度可恢复磨砂。"
    } else if degraded && !effects {
        "高对比度已开启或无法读取，暂用普通透明。"
    } else if degraded {
        "当前设备不支持磨砂，暂用普通透明。恢复后将重试。"
    } else {
        ""
    };
    panel::blur_status(notice);
    appearance::status(notice);
    TRAY.with(|cell| {
        if let Some(tray) = cell.borrow_mut().as_mut() {
            tray.notice(notice);
        }
    });
}

/// 保存常驻配置。只读打开时不保存。
pub(super) fn persist() {
    panel::refresh();
    // 等待文件线程期间仍允许布局变化，合并条目后再保存，防止旧索引覆盖新索引。
    if drop_target::defer_save() {
        return;
    }
    // 未提交的修改不能留在界面等待下次误写。先回滚模型，再释放借用并同步原生窗口。
    let failure = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if app.read_only || store::committed(&app.paths).as_ref() == Some(&app.base) {
            return None;
        }
        let error = store::save(&app.paths, &app.base).err()?;
        let mut discarded = Vec::new();
        if let Some(old) = store::committed(&app.paths) {
            app.base = old;
            app.boxes.retain(|id, window| {
                if app.base.box_by_id(id).is_some() {
                    return true;
                }
                discarded.push(*window);
                false
            });
        }
        Some((error, discarded))
    });
    if let Some((error, discarded)) = failure {
        for window in discarded {
            close_deleted_box(window);
        }
        panel::refresh();
        refresh_styles();
        refresh_layers();
        notify_user(&format!("保存配置失败，已恢复上次提交的状态。{error:#}"));
    }
}

/// 所有窗口实时读取同一个开关，新建盒子和刚启用的插件无需复制锁状态。
fn layout_locked() -> bool {
    APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.base.layout_locked))
}

/// 系统菜单与已投递的标题栏拖动也须检查锁，系统自动重排仍可正常定位。
fn blocked_layout_message(msg: u32, w: WPARAM) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SC_MOVE, SC_SIZE, WM_SYSCOMMAND};
    (msg == WM_MOVING
        || (msg == WM_NCLBUTTONDOWN && w.0 == HTCAPTION as usize)
        || (msg == WM_SYSCOMMAND && matches!(w.0 as u32 & 0xfff0, SC_MOVE | SC_SIZE)))
        && layout_locked()
}

/// 数据库提交后再重建差异窗口，避免 Win32 回调重入借用。
fn restore_history(id: i64) -> Result<()> {
    if drop_target::busy() {
        bail!("正在处理文件，请稍后再试")
    }
    let (removed, added, moved) = APP.with_borrow_mut(|slot| -> Result<_> {
        let a = slot.as_mut().context("未启动")?;
        if a.read_only || a.session.summoning() || a.base.layout_locked {
            bail!("请先结束唤出并解锁可写布局")
        }
        let positions = a.base.magnets.positions.clone();
        a.base = crate::db::history::restore(&a.paths, &a.base, id)?;
        let moved = std::array::from_fn(|i| positions[i] != a.base.magnets.positions[i]);
        a.auto_hidden.clear();
        a.grids.clear();
        let mut removed = Vec::new();
        a.boxes.retain(|key, w| {
            if a.base.box_by_id(key).is_some() {
                return true;
            }
            if let Some(icons) = a.icons.as_mut() {
                icons.show(key, &a.paths, &[], 0);
            }
            removed.push(*w);
            false
        });
        let added = a
            .base
            .boxes
            .iter()
            .filter(|b| !a.boxes.contains_key(&b.id))
            .map(|b| b.id.clone())
            .collect::<Vec<_>>();
        Ok((removed, added, moved))
    })?;
    for win in removed {
        close_deleted_box(win);
    }
    for key in added {
        open_box_window(&key).context("布局已保存，请重启重建盒窗")?;
    }
    refresh_styles();
    refresh_layers();
    panel::refresh();
    panel::widgets::restore_positions(moved)?;
    Ok(())
}

/// 执行托盘菜单命令。
fn handle_command(command: Command) {
    // 托盘操作会切换布局或退出，先把动画提交至原来的会话。
    finish_all_folds();
    match command {
        Command::LayoutHistory(id) => {
            if let Err(e) = restore_history(id) {
                notify_user(&format!("恢复布局时出错。{e:#}"));
            }
        }
        Command::Panel => {
            if let Err(err) = panel::open() {
                notify_user(&format!("打开控制面板失败。{err:#}"));
            }
        }
        Command::RestoreAll => run_box_action(None, false, None),
        Command::Recover => {
            // 不依赖已保存的备份位置，弹窗期间不持有应用状态借用。
            if drop_target::busy() {
                notify_user("正在移入，请稍后再找回。");
                return;
            }
            if let Some(paths) = APP.with_borrow(|slot| slot.as_ref().map(|app| app.paths.clone()))
                && let Err(err) = crate::ui::recovery::open(&paths)
            {
                notify_user(&format!("从备份找回失败。{err:#}"));
            }
        }
        Command::Appearance => {
            if let Some(style) = active_style() {
                if let Err(err) = appearance::open(&style) {
                    eprintln!("打开外观设置失败：{err:#}");
                }
                refresh_styles();
            }
        }
        Command::NewBox => {
            let created = APP.with(|cell| {
                let mut cell = cell.borrow_mut();
                let app = cell.as_mut()?;
                let mut next = app.base.clone();
                let id = next.create_box("新收纳盒").ok()?;
                if let Err(e) = place_new_box(&mut next, &id) {
                    notify_user(&e.to_string());
                    return None;
                }
                app.base = next;
                Some(id)
            });
            if let Some(box_id) = created {
                if let Err(err) = open_box_window(&box_id) {
                    eprintln!("创建盒窗失败：{err:#}");
                }
                refresh_styles();
                refresh_layers();
                persist();
            }
        }
        Command::ToggleLayoutLock => {
            // 复用文件操作期间的延迟保存和失败回滚，不覆盖单盒的锁定偏好。
            APP.with_borrow_mut(|slot| {
                if let Some(app) = slot.as_mut().filter(|app| !app.read_only) {
                    app.base.layout_locked = !app.base.layout_locked;
                }
            });
            alignment::clear();
            persist();
            repaint_all_boxes();
        }
        Command::ToggleResident => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    app.base.resident = !app.base.resident;
                }
            });
            refresh_layers();
            persist();
        }
        Command::ShowAll => {
            // 显示全部：先结束临时显示，解除手势隐藏；常驻关闭时改为临时前置。
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    app.session.dismiss();
                    for b in &mut app.base.boxes {
                        b.hidden = false;
                    }
                    if app.session.gesture_hidden() {
                        app.session.toggle_gesture();
                    }
                    if !app.base.resident {
                        app.session.summon(&app.base);
                    }
                }
            });
            refresh_layers();
            persist();
        }
        Command::Dismiss => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    app.session.dismiss();
                }
            });
            refresh_layers();
        }
        Command::Quit => {
            // 退出保留数据。
            persist();
            // SAFETY: PostQuitMessage 无前置条件，可在任意线程上下文调用。
            unsafe { PostQuitMessage(0) };
        }
    }
}

/// 为一个收纳盒创建窗口并建立合成场景。
fn open_box_window(box_id: &str) -> Result<WindowId> {
    let window = APP.with(|cell| {
        let mut cell = cell.borrow_mut();
        let app = cell.as_mut().context("应用状态未初始化")?;
        app.base.box_by_id(box_id).context("盒子不存在")?;
        if app.boxes.contains_key(box_id) {
            bail!("盒子已有窗口：{box_id}");
        }
        app.next_id += 1;
        let window = WindowId(app.next_id);
        app.boxes.insert(box_id.to_string(), window);
        Ok::<WindowId, anyhow::Error>(window)
    })?;

    let layout = APP.with(|cell| {
        let cell = cell.borrow();
        let app = cell.as_ref()?;
        app.base.box_by_id(box_id).map(|state| state.layout.clone())
    });
    let layout = layout.context("盒子不存在")?;

    // 创建时就选定目标屏，避免先在主屏创建再跨屏跳动。
    let (rect, _, _) = box_bounds(&layout).context("没有可用屏幕")?;
    let (width, height) = (rect.width(), rect.height());
    // 初始保持隐藏，等布局与常驻偏好就绪后由 refresh_layers 一次性显示，避免登录时闪窗。
    let hwnd = create_window(CLASS_NAME, None, rect.left, rect.top, width, height, false)
        .with_context(|| format!("创建收纳盒窗口 {box_id} 失败"))?;
    let mut moved = false;
    let mut tracking = false;
    let mut pending_hide = None;
    let mut sizing: Option<SizeDrag> = None;
    let mut press = Press::default();
    let mut click = crate::ui::grid::ItemClick::default();
    let mut tip = None;
    let id = box_id.to_string();
    let inserted = REGISTRY.with(|cell| {
        cell.borrow_mut().insert(
            hwnd,
            window,
            Role::Box,
            Box::new(move |_id, msg, w, lparam| {
                if blocked_layout_message(msg, w) {
                    return Some(LRESULT(0));
                }
                // 每次进入只登记一次，空白区、标题和缩放边缘均可触发离开。
                if msg == WM_MOUSELEAVE || (msg == WM_MOUSEMOVE && !tracking) {
                    let hide = msg == WM_MOUSELEAVE;
                    // 安全：当前线程拥有该窗口，系统同步读取跟踪参数。
                    unsafe {
                        tracking = !hide
                            && TrackMouseEvent(&mut TRACKMOUSEEVENT {
                                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                ..Default::default()
                            })
                            .is_ok();
                        let _ = KillTimer(Some(hwnd), AUTO_TIMER);
                        pending_hide = None;
                        if should_auto_fold(&id, hide)
                            && SetTimer(Some(hwnd), AUTO_TIMER, if hide { 450 } else { 150 }, None)
                                != 0
                        {
                            pending_hide = Some(hide);
                        }
                    }
                }
                match msg {
                    WM_TIMER if w.0 == AUTO_TIMER => {
                        // 安全：只操作本窗口计时器，拖动与捕获期间延后处理。
                        unsafe {
                            if moved
                                || sizing.is_some()
                                || click.active()
                                || !GetCapture().0.is_null()
                                || super::drop_source::current().is_some()
                                || drop_target::busy()
                            {
                                return Some(LRESULT(0));
                            }
                            let _ = KillTimer(Some(hwnd), AUTO_TIMER);
                        }
                        if let Some(hide) = pending_hide.take()
                            && should_auto_fold(&id, hide)
                        {
                            start_fold(hwnd, &id, true);
                        }
                        return Some(LRESULT(0));
                    }
                    WM_MOUSEWHEEL | WM_MOUSELEAVE | WM_SHOWWINDOW | WM_SIZE => {
                        if msg != WM_MOUSELEAVE && click.active() {
                            click.cancel();
                            release_item(hwnd);
                        }
                        grid_pointer(hwnd, &id, msg, w, lparam, &mut tip);
                        if msg == WM_MOUSEWHEEL {
                            return Some(LRESULT(0));
                        }
                    }
                    WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP => {
                        // 调整尺寸优先于图标拖放，松手才写盘，取消时恢复旧布局。
                        if let Some(drag) = &sizing {
                            if msg == WM_LBUTTONUP {
                                set_grid_preview(None);
                            }
                            drag.update(hwnd, window, &id, lparam, msg == WM_LBUTTONUP);
                            if msg == WM_LBUTTONUP {
                                sizing = None;
                                release_item(hwnd);
                            }
                            return Some(LRESULT(0));
                        }
                        if msg != WM_LBUTTONUP
                            && !click.active()
                            && unsafe { GetCapture() } != hwnd
                            && let Some(drag) =
                                SizeDrag::begin(hwnd, &id, lparam, msg == WM_LBUTTONDOWN)
                        {
                            if msg == WM_LBUTTONDOWN {
                                tip.take();
                                // 安全：只捕获当前盒窗的左键拖动。
                                unsafe {
                                    SetCapture(hwnd);
                                }
                                sizing = Some(drag);
                                set_grid_preview(Some(&id));
                                repaint_box(&id);
                            }
                            return Some(LRESULT(0));
                        }
                        if msg == WM_MOUSEMOVE || msg == WM_LBUTTONDOWN {
                            grid_pointer(hwnd, &id, msg, w, lparam, &mut tip);
                        }
                        if !item_pointer(hwnd, &id, &mut click, msg, lparam) {
                            handle_pointer(hwnd, window, &id, &mut press, msg, lparam);
                        }
                    }
                    WM_CAPTURECHANGED | windows::Win32::UI::WindowsAndMessaging::WM_CANCELMODE => {
                        alignment::clear();
                        if msg == windows::Win32::UI::WindowsAndMessaging::WM_CANCELMODE && moved {
                            groups::cancel(hwnd);
                            moved = false;
                            set_grid_preview(None);
                            restore_position(hwnd, window, &id);
                        }
                        click.cancel();
                        press = Press::default();
                        if sizing.take().is_some() {
                            set_grid_preview(None);
                            release_item(hwnd);
                            restore_position(hwnd, window, &id);
                        }
                    }
                    WM_TIMER if w.0 == alignment::GUIDE_TIMER => {
                        alignment::tick(hwnd);
                        return Some(LRESULT(0));
                    }
                    WM_TIMER if w.0 == ZOOM_TIMER => {
                        let running = APP.with_borrow(|slot| {
                            slot.as_ref()
                                .and_then(|app| app.grids.get(&id))
                                .is_some_and(|grid| grid.zoom.running(Instant::now()))
                        });
                        if !running {
                            // 安全：仅停止本盒窗的悬停计时器，最后一帧绘制精确终态。
                            let _ = unsafe { KillTimer(Some(hwnd), ZOOM_TIMER) };
                        }
                        repaint_box(&id);
                        return Some(LRESULT(0));
                    }
                    WM_TIMER if w.0 == FOLD_TIMER => {
                        step_fold(hwnd, window, &id, false);
                        return Some(LRESULT(0));
                    }
                    WM_RBUTTONUP => actions::context_menu(hwnd, &id, lparam),
                    WM_MOVING => {
                        if !moved {
                            moved = true;
                            set_grid_preview(Some(&id));
                            repaint_box(&id);
                        }
                        // 安全：仅在系统移动回调内修改建议矩形，测试空参数不解引用。
                        if let Some(r) = unsafe { (lparam.0 as *mut RECT).as_mut() } {
                            groups::moving(hwnd, r);
                            return Some(LRESULT(1));
                        }
                    }
                    WM_EXITSIZEMOVE if std::mem::take(&mut moved) => {
                        alignment::clear();
                        set_grid_preview(None);
                        if !groups::finish(hwnd) {
                            finish_drag(hwnd, &id);
                        }
                        restore_position(hwnd, window, &id);
                    }
                    WM_DISPLAYCHANGE | WM_SETTINGCHANGE
                        if !moved
                            && (msg == WM_DISPLAYCHANGE
                                || w.0
                                    == windows::Win32::UI::WindowsAndMessaging::SPI_SETWORKAREA.0
                                        as usize) =>
                    {
                        step_fold(hwnd, window, &id, true);
                        restore_position(hwnd, window, &id);
                        // 系统透明度或显示设备恢复后重新尝试原偏好。
                        refresh_styles();
                    }
                    WM_SETTINGCHANGE
                        if w.0
                            == windows::Win32::UI::WindowsAndMessaging::SPI_SETDESKWALLPAPER.0
                                as usize =>
                    {
                        // 更换壁纸可能同时改变文字对比度和高斯画刷。
                        if crate::ui::wallpaper::invalidate() {
                            refresh_styles();
                            repaint_all_boxes();
                        }
                    }
                    WM_SETTINGCHANGE => {
                        // 与工作区无关的 Shell 广播不重新定位窗口。透明效果实际变化时才更新画刷。
                        if active_style().is_some_and(|style| style.frosted) {
                            let enabled = appearance::blur_allowed();
                            if APP.with_borrow(|s| {
                                s.as_ref().is_some_and(|app| app.effects_enabled != enabled)
                            }) {
                                refresh_styles();
                            }
                        }
                    }
                    WM_DPICHANGED if lparam.0 != 0 => {
                        // 安全：系统在本次 DPI 消息处理期间提供有效建议矩形，立即复制。
                        let r = unsafe { *(lparam.0 as *const RECT) };
                        step_fold(hwnd, window, &id, true);
                        let mut suggested = Rect {
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                        };
                        let dpi = (w.0 & 0xffff) as u32;
                        // 缩放时沿用建议位置，按新屏幕的底边重新计算可见高度。
                        if let Some(layout) = current_layout(&id) {
                            let screens = monitor::enumerate();
                            if let Some(screen) =
                                screens.iter().max_by_key(|m| m.bounds.overlap(&suggested))
                            {
                                let area = Viewport::new(
                                    dpi,
                                    if layout.circular {
                                        layout.diameter
                                    } else {
                                        layout.height
                                    },
                                    if layout.circular {
                                        suggested.width()
                                    } else {
                                        screen.work.bottom - r.top
                                    },
                                );
                                suggested.bottom = r.top + area.height(layout.collapsed);
                            }
                        }
                        apply_position(hwnd, window, &id, suggested, dpi, false);
                        return Some(LRESULT(0));
                    }
                    _ => {}
                }
                None
            }),
        )
    });
    if !inserted {
        // SAFETY: 句柄由本函数创建，尚未交给其他组件。
        let _ = unsafe { DestroyWindow(hwnd) };
        bail!("窗口身份重复：{window:?}");
    }

    // 拖放注册失败不妨碍查看已有内容，明确提示该窗口无法拖入。
    if let Err(err) = drop_target::register(hwnd, box_id) {
        notify_user(&format!("收纳盒无法接收拖入。{err:#}"));
    }
    // 全部注册完成后由 refresh_styles 按当前偏好统一创建场景。
    Ok(window)
}

/// 临时唤出优先读取会话副本，隐藏时仍保留常驻布局。
fn current_layout(id: &str) -> Option<crate::model::Layout> {
    APP.with(|cell| {
        let app = cell.borrow();
        let app = app.as_ref()?;
        match app.session.shown(&app.base, id)? {
            Shown::Temporary(layout) => Some(layout),
            _ => {
                let mut layout = app.base.box_by_id(id)?.layout.clone();
                layout.collapsed |= app.auto_hidden.contains(id);
                Some(layout)
            }
        }
    })
}

/// 按现有盒的展开边界寻找空位，不移动原盒。主屏放不下再尝试其他屏幕。
fn place_new_box(base: &mut Base, id: &str) -> Result<()> {
    let screens = monitor::enumerate();
    let mut occupied: Vec<_> = base
        .boxes
        .iter()
        .filter(|b| b.id != id && !b.archived)
        .filter_map(|b| {
            let mut l = b.layout.clone();
            l.collapsed = false;
            bounds_on(&screens, &l).map(|x| x.0)
        })
        .collect();
    occupied.extend(panel::widgets::occupied());
    let layout = &mut base.box_mut(id).context("缺少新盒")?.layout;
    for screen in screens
        .iter()
        .filter(|m| m.primary)
        .chain(screens.iter().filter(|m| !m.primary))
    {
        // 优先留白，空间紧张时允许贴边。向上取整避免分数缩放下侵入相邻窗口。
        for margin in [12, 0] {
            let scale = monitor::scale(screen.dpi);
            let gap = (margin as f64 * scale).ceil() as i32;
            let mut xs = vec![screen.work.left + gap];
            let mut ys = vec![screen.work.top + gap];
            for other in &occupied {
                xs.push(other.right + gap);
                ys.push(other.bottom + gap);
            }
            xs.sort_unstable();
            xs.dedup();
            ys.sort_unstable();
            ys.dedup();
            for y in ys {
                for &x in &xs {
                    let dx = ((x - screen.work.left) as f64 / scale).ceil() as i32;
                    let dy = ((y - screen.work.top) as f64 / scale).ceil() as i32;
                    let mut candidate = layout.clone();
                    candidate.screen = screen.id.clone();
                    candidate.x = dx;
                    candidate.y = dy;
                    let rect = monitor::place(screen, &candidate);
                    if screen.work.contains(&rect) && occupied.iter().all(|r| r.overlap(&rect) == 0)
                    {
                        *layout = candidate;
                        return Ok(());
                    }
                }
            }
        }
    }
    bail!("桌面没有足够空位，请先缩小或归档收纳盒")
}

/// 只用标题栏确定锚点，展开时不向上跳动，也不覆盖完整布局高度。
fn box_bounds(layout: &crate::model::Layout) -> Option<(Rect, u32, Viewport)> {
    bounds_on(&monitor::enumerate(), layout)
}

fn bounds_on(
    screens: &[monitor::Monitor],
    layout: &crate::model::Layout,
) -> Option<(Rect, u32, Viewport)> {
    let mut anchor = layout.clone();
    if layout.circular {
        anchor.width = layout.diameter.clamp(240, 8192);
        anchor.height = anchor.width;
    } else {
        anchor.height = boxes::TITLE_HEIGHT_DIP as i32;
    }
    let placed = monitor::resolve(screens, &anchor)?;
    let mut rect = placed.rect;
    if layout.circular {
        // 屏幕放不下时等比缩小，不覆盖用户保存的直径。
        let side = rect.width().min(rect.height());
        rect.right = rect.left + side;
        let area = Viewport::new(placed.dpi, anchor.height, side);
        rect.bottom = rect.top + area.height(layout.collapsed);
        return Some((rect, placed.dpi, area));
    }
    let remaining = screens[placed.monitor].work.bottom - rect.top;
    let area = Viewport::new(placed.dpi, layout.height, remaining);
    rect.bottom = rect.top + area.height(layout.collapsed);
    Some((rect, placed.dpi, area))
}

/// 显示器或工作区变化只调整窗口，不把临时落点写回配置。
fn restore_position(hwnd: HWND, window: WindowId, id: &str) {
    let Some(layout) = current_layout(id) else {
        return;
    };
    if let Some((rect, dpi, _)) = box_bounds(&layout) {
        apply_position(hwnd, window, id, rect, dpi, true);
    }
}

/// 窗口、圆角和裁剪共用物理尺寸。末帧和会话切换即使同高也要同步箭头。
fn apply_position(hwnd: HWND, window: WindowId, id: &str, rect: Rect, dpi: u32, sync_view: bool) {
    let (width, height) = (rect.width(), rect.height());
    // 安全：在窗口所属线程调整本盒句柄，保持原有层级和焦点。
    if let Err(err) = unsafe {
        SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    } {
        eprintln!("调整盒窗失败：{err}");
        return;
    }
    let resized = SCENES.with(|cell| {
        let mut scenes = cell.borrow_mut();
        let Some(scene) = scenes.get_mut(&window) else {
            return Ok(false);
        };
        scene.resize(hwnd, width, height, dpi)
    });
    match resized {
        Ok(changed) if changed || sync_view => repaint_box(id),
        Err(err) => {
            eprintln!("缩放盒窗失败：{err:#}");
            request_rebuild();
        }
        _ => {}
    }
}

/// 只在手势开始与结束切换预览，普通移动帧复用合成表面。
fn set_grid_preview(id: Option<&str>) {
    APP.with_borrow_mut(|s| {
        if let Some(a) = s.as_mut() {
            a.preview_grid = id.map(str::to_owned);
        }
    });
}

/// 面板与右键菜单共用同一套形状切换和尺寸重置逻辑。
fn shape_action(hwnd: HWND, win: WindowId, id: &str, toggle: bool) {
    step_fold(hwnd, win, id, true);
    change_size(hwnd, win, id, |l| {
        if toggle {
            l.circular = !l.circular;
        } else if l.circular {
            l.diameter = crate::model::DEFAULT_WIDTH_DIP;
        } else {
            l.width = crate::model::DEFAULT_WIDTH_DIP;
            l.height = crate::model::DEFAULT_HEIGHT_DIP;
        }
    });
}

/// 每次手势只提交一次尺寸，避免拖动期间持续写入配置。
fn change_size(hwnd: HWND, window: WindowId, id: &str, update: impl Fn(&mut crate::model::Layout)) {
    let old = current_layout(id);
    APP.with_borrow_mut(|s| {
        if let Some(app) = s.as_mut() {
            app.session.set_size(&mut app.base, id, update);
        }
    });
    restore_position(hwnd, window, id);
    if old.map(|l| l.circular) != current_layout(id).map(|l| l.circular) {
        refresh_styles();
    }
    persist();
}

/// 保存按下时的物理尺寸和光标位置，预览以拖动边的对边为锚点。
struct SizeDrag {
    start: Rect,
    dpi: u32,
    x: i32,
    y: i32,
    horizontal: i32,
    vertical: i32,
    cells: Option<(i32, i32, i32)>,
    circle: bool,
    max_w: i32,
    max_h: i32,
}

impl SizeDrag {
    /// 矩形支持四边四角，锁定位置时只允许向右或向下调整。
    fn begin(hwnd: HWND, id: &str, pos: LPARAM, pressed: bool) -> Option<Self> {
        // 全局锁同时固定尺寸，单盒位置锁仍可向右下调整。
        if layout_locked() {
            return None;
        }
        use windows::Win32::UI::WindowsAndMessaging::{
            IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, SetCursor,
        };
        let mut r = RECT::default();
        // 安全：本线程只读当前盒窗几何信息。
        let dpi = unsafe {
            GetWindowRect(hwnd, &mut r).ok()?;
            GetDpiForWindow(hwnd).max(96)
        };
        let start = Rect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        };
        let (x, y) = (pos.0 as i16 as i32, (pos.0 >> 16) as i16 as i32);
        let edge = (7. * monitor::scale(dpi)).round() as i32;
        let layout = current_layout(id)?;
        if layout.collapsed || x < 0 || y < 0 || x >= start.width() || y >= start.height() {
            return None;
        }
        // 大圆角裁掉了最外侧像素，沿圆弧留出可命中的斜向调整区。
        let edge = if !layout.circular
            && x.min(start.width() - x) <= edge * 2
            && y.min(start.height() - y) <= edge * 2
        {
            edge * 2
        } else {
            edge
        };
        let axis = |v: i32, length: i32| {
            if v < edge && !layout.locked && !layout.circular {
                -1
            } else if length - v <= edge {
                1
            } else {
                0
            }
        };
        let (horizontal, vertical) = (axis(x, start.width()), axis(y, start.height()));
        let cursor = match (horizontal, vertical) {
            (0, 0) => return None,
            (0, _) => IDC_SIZENS,
            (_, 0) => IDC_SIZEWE,
            (a, b) if a == b => IDC_SIZENWSE,
            _ => IDC_SIZENESW,
        };
        let cells = APP.with_borrow(|s| {
            let a = s.as_ref()?;
            if a.folds.contains_key(id) || a.read_only {
                return None;
            }
            let b = a.base.box_by_id(id)?;
            Some((b.fixed_grid && !layout.circular).then(|| {
                let g = crate::ui::grid::Grid::configured(
                    0,
                    0,
                    96,
                    0,
                    0,
                    b.icon_dip.unwrap_or(a.base.appearance.icon_dip),
                    b.filenames,
                )
                .hide_header(b.hide_title);
                (
                    g.cell_w as i32,
                    g.cell_h as i32,
                    16 + g.header_height as i32,
                )
            }))
        })?;
        // 安全：加载系统共享指针，无需手动释放。
        unsafe {
            SetCursor(Some(LoadCursorW(None, cursor).ok()?));
        }
        if !pressed {
            return None;
        }
        let screen = monitor::enumerate()
            .into_iter()
            .max_by_key(|m| m.bounds.overlap(&start))?;
        Some(Self {
            start,
            dpi,
            x,
            y,
            horizontal,
            vertical,
            circle: layout.circular,
            cells,
            max_w: if horizontal < 0 {
                r.right - screen.work.left
            } else {
                screen.work.right - r.left
            },
            max_h: if vertical < 0 {
                r.bottom - screen.work.top
            } else {
                screen.work.bottom - r.top
            },
        })
    }

    /// 预览按屏幕工作区限制，圆形两轴等比变化，最终按 DIP 保存。
    fn update(&self, hwnd: HWND, window: WindowId, id: &str, pos: LPARAM, commit: bool) {
        let scale = monitor::scale(self.dpi);
        let dip = |px: i32| (px as f64 / scale).round() as i32;
        let px = |d: i32| (d as f64 * scale).round() as i32;
        // 左边或上边移动后客户区原点改变，先换回按下时的坐标系。
        let mut bounds = RECT::default();
        // 安全：消息线程读取当前窗口边界，输出矩形在调用期间有效。
        if unsafe { GetWindowRect(hwnd, &mut bounds) }.is_err() {
            return;
        }
        let dx = pos.0 as i16 as i32 - self.x + bounds.left - self.start.left;
        let dy = (pos.0 >> 16) as i16 as i32 - self.y + bounds.top - self.start.top;
        let mut w = dip(self.start.width() + self.horizontal * dx);
        let mut h = dip(self.start.height() + self.vertical * dy);
        if self.circle {
            w = (if self.horizontal != 0 { w } else { h })
                .clamp(240, dip(self.max_w.min(self.max_h)).max(240));
            h = w;
        } else if let Some((cw, ch, pad)) = self.cells {
            // 固定模式按最近的整格吸附，保留控制台的行列上限。
            let snap = |value: i32, max: i32, cell: i32, margin: i32, limit: i32| {
                let count = ((value - margin + cell / 2) / cell)
                    .clamp(1, ((dip(max) - margin) / cell).clamp(1, limit));
                margin + count * cell
            };
            w = snap(w, self.max_w, cw, 16, 24);
            h = snap(h, self.max_h, ch, pad, 16);
        } else {
            w = w.clamp(168, dip(self.max_w).max(168));
            h = h.clamp(130, dip(self.max_h).max(130));
        }
        if commit {
            change_size(hwnd, window, id, |l| {
                if self.circle {
                    l.diameter = w;
                } else {
                    if self.horizontal != 0 {
                        if self.horizontal < 0 {
                            l.x += dip(self.start.width()) - w;
                        }
                        l.width = w;
                    }
                    if self.vertical != 0 {
                        if self.vertical < 0 {
                            l.y += dip(self.start.height()) - h;
                        }
                        l.height = h;
                    }
                }
            });
            panel::refresh();
        } else {
            let mut rect = self.start;
            if self.horizontal < 0 {
                rect.left = rect.right - px(w);
            } else if self.horizontal > 0 || self.circle {
                rect.right = rect.left + px(w);
            }
            if self.vertical < 0 {
                rect.top = rect.bottom - px(h);
            } else if self.vertical > 0 || self.circle {
                rect.bottom = rect.top + px(h);
            }
            apply_position(hwnd, window, id, rect, self.dpi, false);
        }
    }
}

/// 正圆内接正方形每侧约需 14.65% 留白，折叠标题栏使用完整宽度。
fn content_inset(circle: bool, w: f32, h: f32) -> f32 {
    if circle && h > boxes::TITLE_HEIGHT_DIP + 1. {
        w.min(h) * 0.15
    } else {
        0.
    }
}

/// 将物理客户区转换成与绘制一致的内容区域，返回鼠标坐标需扣除的偏移。
fn content_rect(id: &str, r: &mut RECT, dpi: u32) -> i32 {
    let scale = monitor::scale(dpi) as f32;
    let pad = content_inset(
        current_layout(id).is_some_and(|l| l.circular),
        r.right as f32 / scale,
        r.bottom as f32 / scale,
    );
    let offset = (pad * scale).round() as i32;
    r.right -= 2 * offset;
    r.bottom -= 2 * offset;
    offset
}

/// 鼠标命中与绘制使用相同的客户区和缩放。先释放 App 借用，再更新原生提示和场景。
fn grid_pointer(hwnd: HWND, id: &str, msg: u32, w: WPARAM, pos: LPARAM, tip: &mut Option<NameTip>) {
    let (x, y) = (pos.0 as i16 as i32, (pos.0 >> 16) as i16 as i32);
    let mut rect = RECT::default();
    // 安全：窗口属于当前消息线程，客户区输出结构可写。
    let dpi = unsafe {
        if GetClientRect(hwnd, &mut rect).is_err() {
            return;
        }
        GetDpiForWindow(hwnd).max(96)
    };
    let offset = content_rect(id, &mut rect, dpi);
    let change = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        let hide_header = header_hidden(app, id)?;
        let state = app.base.box_by_id(id)?;
        let items = &state.items;
        let view = app.grids.entry(id.to_owned()).or_default();
        let grid = view.arranged(
            rect.right,
            rect.bottom,
            dpi,
            items,
            state.icon_dip.unwrap_or(app.base.appearance.icon_dip),
            state.filenames,
            hide_header,
        );
        let hot =
            matches!(msg, WM_MOUSEMOVE | WM_LBUTTONDOWN) && grid.header(x - offset, y - offset);
        let header_changed = std::mem::replace(&mut view.header_hot, hot) != hot;
        let changed = match msg {
            WM_MOUSEWHEEL => view.wheel(&grid, (w.0 >> 16) as i16),
            // 点击时保留同一格的悬停状态，避免按下和下一次移动各重绘一次。
            WM_MOUSEMOVE | WM_LBUTTONDOWN => view.hover(&grid, x - offset, y - offset),
            _ => view.hovered.take().is_some(),
        };
        if changed {
            // 仅鼠标进出使用过渡，滚动或布局变化立即清除旧位置的高亮。
            let now = Instant::now();
            let animate = matches!(msg, WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN)
                && animations_enabled();
            view.zoom.change(view.hovered, now, animate);
            // 安全：当前消息线程持有盒窗，定时器不使用回调，创建失败直接到终点。
            unsafe {
                if !view.zoom.running(now) {
                    let _ = KillTimer(Some(hwnd), ZOOM_TIMER);
                } else if SetTimer(Some(hwnd), ZOOM_TIMER, 16, None) == 0 {
                    view.zoom.change(view.hovered, now, false);
                }
            }
        }
        (changed || header_changed).then(|| {
            view.hovered
                .and_then(|i| items.get(i))
                .map(|it| it.name.clone())
        })
    });
    if let Some(name) = change {
        tip.take();
        if name.is_some() || msg == WM_MOUSEMOVE {
            // 安全：仅给当前盒窗登记离开通知，系统同步读取结构内容。
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                ..Default::default()
            };
            if unsafe { TrackMouseEvent(&mut track) }.is_ok() {
                *tip = name.and_then(|name| NameTip::show(hwnd, &name, x, y));
            }
        }
        repaint_box(id);
    } else if !matches!(msg, WM_MOUSEMOVE | WM_MOUSEWHEEL) {
        tip.take();
    }
}

/// OLE 提供屏幕坐标，先转为目标盒客户区，再按目标显示器缩放和滚动位置计算插入线。
pub(super) fn insertion(
    id: &str,
    pt: &windows::Win32::Foundation::POINTL,
) -> Option<(usize, drop_target::Line)> {
    let moving = super::drop_source::current();
    let win = APP.with_borrow(|slot| slot.as_ref()?.boxes.get(id).copied())?;
    let hwnd = REGISTRY.with_borrow(|r| r.hwnd(win))?;
    let mut p = POINT { x: pt.x, y: pt.y };
    let mut rect = RECT::default();
    // 安全：仅使用当前注册窗口，坐标和矩形为本次调用独占。
    let dpi = unsafe {
        if !windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut p).as_bool() {
            return None;
        }
        GetClientRect(hwnd, &mut rect).ok()?;
        GetDpiForWindow(hwnd)
    };
    let offset = content_rect(id, &mut rect, dpi);
    p.x = (p.x - offset).clamp(0, (rect.right - 1).max(0));
    p.y = (p.y - offset).clamp(0, (rect.bottom - 1).max(0));
    if !(0..rect.right).contains(&p.x) || !(0..rect.bottom).contains(&p.y) {
        return None;
    }
    APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if app.read_only || matches!(app.session.shown(&app.base, id)?, Shown::Hidden) {
            return None;
        }
        let hide_header = header_hidden(app, id)?;
        let state = app.base.box_by_id(id)?;
        let items = &state.items;
        let grid = app.grids.entry(id.to_owned()).or_default().arranged(
            rect.right,
            rect.bottom,
            dpi,
            items,
            state.icon_dip.unwrap_or(app.base.appearance.icon_dip),
            state.filenames,
            hide_header,
        );
        let (slot, line) = grid.marker(p.x, p.y);
        // 末行下方留白不是新的一行。折叠标题仍可投放到盒内首个空位。
        let same = moving
            .as_ref()
            .is_some_and(|id| items.iter().any(|it| &it.id == id));
        let requested =
            if state.fixed_grid && !state.layout.circular && grid.header(p.x, p.y) && !same {
                None
            } else {
                Some(slot)
            };
        let at = state
            .drop_slot(app.base.appearance.icon_dip, requested, same)
            .ok()?
            .unwrap_or(slot);
        Some((at, line))
    })
}

/// 保存前不修改活动列表，源盒和目标盒在同一份常驻索引中一起提交。
pub(super) fn sort_item(item: &str, target: &str, at: usize) -> Result<()> {
    let source = APP.with_borrow_mut(|slot| -> Result<String> {
        let app = slot.as_mut().context("应用状态不可用")?;
        if app.read_only || drop_target::busy() {
            bail!("暂时无法修改收纳盒");
        }
        let source = app
            .base
            .boxes
            .iter()
            .find(|b| b.items.iter().any(|it| it.id == item))
            .context("原条目已失效")?
            .id
            .clone();
        app.base
            .place_item(item, target, at, |next| store::save(&app.paths, next))?;
        Ok(source)
    })?;
    super::drop_source::finish();
    repaint_box(&source);
    if source != target {
        repaint_box(target);
    }
    Ok(())
}

/// OLE 嵌套消息循环结束后以当前配置为准，保留拖动期间的其他布局修改。
pub(super) fn finish_external(
    id: &str,
    drag: crate::transfer::DragFile,
    ok: bool,
    effect: u32,
    performed: Option<u32>,
) -> Result<()> {
    let notice = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut().context("拖出期间应用已关闭")?;
        if app.read_only || drop_target::busy() {
            bail!("配置暂不可写，请核对拖出位置");
        }
        crate::transfer::finish_drag(&app.paths, &mut app.base, drag, ok, effect, performed)
    })?;
    repaint_box(id);
    if let Some(text) = notice {
        notify_user(&text);
    }
    Ok(())
}

/// 只释放仍由本盒持有的鼠标捕获。
fn release_item(hwnd: HWND) {
    // 安全：由窗口所属线程检查当前捕获，避免释放别的窗口。
    unsafe {
        if GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
    }
}

/// 右键与左键共用网格、滚动偏移、折叠状态和 DPI 换算。
fn hit_item(
    id: &str,
    mut rect: RECT,
    dpi: u32,
    point: (i32, i32),
) -> Option<(crate::model::Item, Option<u64>)> {
    let offset = content_rect(id, &mut rect, dpi);
    let hit = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        if matches!(app.session.shown(&app.base, id)?, Shown::Hidden) || app.folds.contains_key(id)
        {
            return None;
        }
        let hide_header = header_hidden(app, id)?;
        let state = app.base.box_by_id(id)?;
        let items = &state.items;
        let grid = app.grids.get_mut(id)?.arranged(
            rect.right,
            rect.bottom,
            dpi,
            items,
            state.icon_dip.unwrap_or(app.base.appearance.icon_dip),
            state.filenames,
            hide_header,
        );
        Some((
            items
                .get(grid.hit(point.0 - offset, point.1 - offset)?)?
                .clone(),
            app.session.summon_token(),
        ))
    });
    hit
}

/// 网格与标题栏分别处理鼠标捕获，松手时再次按最新网格核对条目身份。
fn item_pointer(
    hwnd: HWND,
    id: &str,
    click: &mut crate::ui::grid::ItemClick,
    msg: u32,
    pos: LPARAM,
) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
    use windows::Win32::UI::WindowsAndMessaging::GetMessageTime;
    if msg != WM_LBUTTONDOWN && !click.active() {
        return false;
    }
    let point = (pos.0 as i16 as i32, (pos.0 >> 16) as i16 as i32);
    let mut rect = RECT::default();
    // 安全：在所属 STA 读取本窗口物理尺寸及系统鼠标阈值，不跨线程操作捕获。
    let dpi = unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        if msg != WM_LBUTTONDOWN {
            let drag = click.motion(
                point,
                (
                    GetSystemMetricsForDpi(SM_CXDRAG, dpi),
                    GetSystemMetricsForDpi(SM_CYDRAG, dpi),
                ),
            );
            if let Some((item, token)) = drag {
                let captured = GetCapture() == hwnd;
                release_item(hwnd);
                // 只有按住左键越过阈值才进入 OLE，松手时才发现位移则取消本次点击。
                if captured
                    && msg == WM_MOUSEMOVE
                    && token == summon_token()
                    && drop_snapshot(id).is_some()
                    && let Err(err) = super::drop_source::start(id, &item)
                {
                    notify_user(&format!("拖放未完成，请核对原件和目标位置。{err:#}"));
                }
                return true;
            }
            if GetCapture() != hwnd || !click.active() {
                click.cancel();
                release_item(hwnd);
                return true;
            }
            if msg == WM_MOUSEMOVE {
                return true;
            }
            release_item(hwnd);
        }
        if GetClientRect(hwnd, &mut rect).is_err() {
            click.cancel();
            return true;
        }
        dpi
    };
    let hit = hit_item(id, rect, dpi, point);
    let Some((item, token)) = hit else {
        click.cancel();
        return msg != WM_LBUTTONDOWN;
    };
    // 安全：系统时间和双击配置均在当前鼠标回调内读取，捕获仅作用于此盒窗。
    unsafe {
        if msg == WM_LBUTTONDOWN {
            click.down(&item.id, token, point);
            SetCapture(hwnd);
            return true;
        }
        if !click.up(
            &item.id,
            token,
            GetMessageTime() as u32,
            GetDoubleClickTime(),
        ) {
            return true;
        }
    }
    let result = APP.with_borrow(|slot| {
        slot.as_ref()
            .and_then(|app| app.icons.as_ref())
            .context("Shell 服务不可用")?
            .open(super::shell::Open { item, token })
    });
    if let Err(err) = result {
        notify_user(&format!("启动失败。{err:#}"));
    }
    true
}

/// 使用捕获区分点击和拖动，避免原生拖动检测吞掉单击的松开消息。
fn handle_pointer(
    hwnd: HWND,
    window: WindowId,
    id: &str,
    press: &mut Press,
    msg: u32,
    pos: LPARAM,
) {
    let x = pos.0 as i16 as i32;
    let y = (pos.0 >> 16) as i16 as i32;
    // 安全：处理本线程盒窗的鼠标消息，只释放本窗口已取得的捕获。
    unsafe {
        if msg != WM_LBUTTONDOWN && GetCapture() != hwnd {
            return;
        }
        let dpi = GetDpiForWindow(hwnd).max(96);
        if msg != WM_LBUTTONDOWN {
            let dx = GetSystemMetricsForDpi(SM_CXDRAG, dpi);
            let dy = GetSystemMetricsForDpi(SM_CYDRAG, dpi);
            // 移动消息可能被合并，松开时也要检查位移，防止把快速拖动判成点击。
            let mut bounds = RECT::default();
            let _ = GetClientRect(hwnd, &mut bounds);
            let offset = content_rect(id, &mut bounds, dpi);
            if press.drag(x - offset, y - offset, dx, dy) {
                let _ = ReleaseCapture();
                // 锁定时拖动同样取消点击，但不启动移动循环。
                if msg == WM_MOUSEMOVE
                    && !layout_locked()
                    && current_layout(id).is_some_and(|layout| !layout.locked)
                {
                    step_fold(hwnd, window, id, true);
                    let mut point = POINT::default();
                    if GetCursorPos(&mut point).is_ok() {
                        let coords = (point.x as u16 as usize) | ((point.y as u16 as usize) << 16);
                        // 异步投递，先归还处理器以便移动中接收 DPI 变化。
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_NCLBUTTONDOWN,
                            WPARAM(HTCAPTION as usize),
                            LPARAM(coords as isize),
                        );
                    }
                }
                return;
            }
            if msg == WM_MOUSEMOVE {
                return;
            }
        }
        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client).is_err() {
            return;
        }
        let offset = content_rect(id, &mut client, dpi);
        let (x, y) = (x - offset, y - offset);
        if msg == WM_LBUTTONDOWN {
            // 无标题时空白区仅用于移动，单击不能触发原来的折叠或关闭。
            if box_view(id).is_some_and(|b| b.hide_title) {
                press.blank(x, y);
                let _ = SetCapture(hwnd);
            } else if press.down(x, y, client.right, dpi) {
                let _ = SetCapture(hwnd);
            }
        } else {
            let action = press.up(x, y, client.right, dpi);
            let _ = ReleaseCapture();
            match action {
                Some(Action::Toggle | Action::Arrow) => toggle_collapsed(hwnd, id),
                Some(Action::Hide) => {
                    if let Err(e) = panel::box_option(id, 220, None) {
                        notify_user(&e.to_string());
                    }
                }
                None => {}
            }
        }
    }
}

/// 只有用户主动移动结束才记录落点，临时唤出不触发磁盘保存。
fn finish_drag(hwnd: HWND, id: &str) {
    let mut r = RECT::default();
    // 安全：窗口仍在本线程移动循环中，输出指针指向有效矩形。
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
        return;
    }
    let rect = Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    };
    let Some((screen, x, y)) = monitor::record(&monitor::enumerate(), &rect) else {
        return;
    };
    let save = APP.with(|cell| {
        let mut app = cell.borrow_mut();
        let Some(app) = app.as_mut() else {
            return false;
        };
        app.session
            .move_box_to(&mut app.base, id, &screen, x, y)
            .is_ok()
            && !app.session.summoning()
    });
    if save {
        persist();
    }
}

/// 读取系统客户区动画偏好，查询失败时保守地即时切换。
fn animations_enabled() -> bool {
    let mut enabled = windows::core::BOOL::default();
    // 安全：查询操作只写入本地 BOOL，不修改系统偏好。
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            Default::default(),
        )
        .is_ok()
            && enabled.as_bool()
    }
}

/// 标题和菜单共用入口，连续点击从当前时间对应的高度反向。
fn toggle_collapsed(hwnd: HWND, id: &str) {
    start_fold(hwnd, id, false);
}

// 手动折叠与临时唤出由用户控制，自动动画可在中途反向。
fn should_auto_fold(id: &str, hide: bool) -> bool {
    APP.with_borrow(|slot| {
        let Some(app) = slot.as_ref() else {
            return false;
        };
        if !matches!(app.session.shown(&app.base, id), Some(Shown::Resident))
            || app.base.box_by_id(id).is_none_or(|b| b.layout.collapsed)
        {
            return false;
        }
        match app.folds.get(id) {
            Some(a) => a.automatic && a.motion.collapsed != hide,
            None => app.auto_hidden.contains(id) != hide,
        }
    })
}

// 自动与手动共用相同的视口、缓动和系统动画开关。
fn start_fold(hwnd: HWND, id: &str, automatic: bool) {
    let Some(layout) = current_layout(id) else {
        return;
    };
    let Some((rect, dpi, area)) = box_bounds(&layout) else {
        return;
    };
    let animate = animations_enabled();
    let now = Instant::now();
    let pending = APP.with(|cell| {
        let mut cell = cell.borrow_mut();
        let app = cell.as_mut()?;
        let window = *app.boxes.get(id)?;
        let (from, target) = match app.folds.get(id) {
            Some(a) => (a.motion.frame(now).0, !a.motion.collapsed),
            None => (rect.height(), !layout.collapsed),
        };
        let motion = Fold::new(now, from, target, area, animate);
        app.folds.insert(
            id.to_owned(),
            Animation {
                automatic,
                motion,
                rect,
                dpi,
            },
        );
        Some((window, motion.frame(now).1))
    });
    let Some((window, instant)) = pending else {
        return;
    };
    // 安全：定时器属于当前盒窗，不提供裸回调；创建失败时立即完成。
    let settle = instant || unsafe { SetTimer(Some(hwnd), FOLD_TIMER, 16, None) == 0 };
    step_fold(hwnd, window, id, settle);
}

/// 定时器消息只负责唤醒。到达终点时移除动画，忽略已排队的旧消息。
fn step_fold(hwnd: HWND, window: WindowId, id: &str, settle: bool) {
    let frame = APP.with(|cell| {
        let mut cell = cell.borrow_mut();
        let app = cell.as_mut()?;
        let animation = *app.folds.get(id)?;
        let motion = animation.motion;
        let (height, done) = if settle {
            (motion.target, true)
        } else {
            motion.frame(Instant::now())
        };
        let mut rect = animation.rect;
        rect.bottom = rect.top + height;
        let mut save = false;
        if done {
            app.folds.remove(id);
            // 多次反向可能回到原值，只有最终状态发生改变才提交。
            let collapsed = match app.session.shown(&app.base, id)? {
                Shown::Temporary(layout) => layout.collapsed,
                _ => app.base.box_by_id(id)?.layout.collapsed,
            };
            if !app.session.summoning() {
                if animation.automatic && motion.collapsed {
                    app.auto_hidden.insert(id.to_owned());
                } else {
                    app.auto_hidden.remove(id);
                }
            }
            if !animation.automatic && collapsed != motion.collapsed {
                match app.session.toggle_collapsed(&mut app.base, id) {
                    Ok(_) => save = !app.session.summoning(),
                    Err(err) => eprintln!("提交折叠状态失败：{err:#}"),
                }
            }
        }
        Some((rect, animation.dpi, done, save))
    });
    let Some((rect, dpi, done, save)) = frame else {
        return;
    };
    if done {
        // 安全：只停止该盒专用的动画定时器；即时切换时可能尚未创建。
        let _ = unsafe { KillTimer(Some(hwnd), FOLD_TIMER) };
    }
    apply_position(hwnd, window, id, rect, dpi, done);
    if save {
        persist();
    }
}

/// 切换会话前完成原会话的动画，避免迟到的消息写入另一份布局。
fn finish_all_folds() {
    let pending = APP.with(|cell| {
        let cell = cell.borrow();
        let Some(app) = cell.as_ref() else {
            return Vec::new();
        };
        app.folds
            .keys()
            .map(|id| (id.clone(), app.boxes[id]))
            .collect::<Vec<_>>()
    });
    for (id, window) in pending {
        if let Some(hwnd) = REGISTRY.with(|cell| cell.borrow().hwnd(window)) {
            step_fold(hwnd, window, &id, true);
        }
    }
}

/// 还原和删除只由菜单明确触发。退出、隐藏与折叠不进入此流程。
fn run_box_action(scope: Option<&str>, delete: bool, dest: Option<&str>) {
    if let Err(err) = box_action(scope, delete, dest) {
        notify_user(&format!("操作未完成。{err:#}"));
    }
}

/// 对话框和文件处理期间不持有 APP 借用，部分成功时也同步已经提交的列表。
fn box_action(scope: Option<&str>, delete: bool, dest: Option<&str>) -> Result<()> {
    use crate::restore;
    let _guard = actions::Guard::enter()?;
    finish_all_folds();
    if drop_target::busy() {
        bail!("正在移入，请稍后重试");
    }
    let (paths, mut base) = APP
        .with_borrow(|slot| {
            slot.as_ref()
                .filter(|app| !app.read_only)
                .map(|app| (app.paths.clone(), app.base.clone()))
        })
        .context("配置只读或应用不可用")?;
    let name = scope
        .and_then(|id| base.box_by_id(id))
        .map_or("全部收纳盒", |b| b.name.as_str());
    let has_items = base
        .boxes
        .iter()
        .any(|b| scope.is_none_or(|id| b.id == id) && !b.items.is_empty());
    let policy = if has_items && dest.is_none() {
        let Some(policy) = boxes::restore_policy() else {
            return Ok(());
        };
        policy
    } else {
        restore::Policy::Original
    };
    let plan = restore::plan_with(&paths, &base, scope, policy)?;
    if plan.items.is_empty() && !delete {
        notify_user("没有可还原的条目。");
        return Ok(());
    }
    let question = if let Some(target) = dest {
        let other = base.box_by_id(target).context("目标盒已不存在")?;
        format!(
            "将「{name}」中的 {} 项转入「{}」并删除原盒？快捷方式和备份保留在原处。",
            plan.items.len(),
            other.name
        )
    } else if plan.items.is_empty() {
        format!("确定删除空盒「{name}」？")
    } else {
        boxes::restore_preview(&plan, name, delete)
    };
    if !boxes::confirm_action(&question) {
        return Ok(());
    }
    if drop_target::busy()
        || !APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.base == base && !a.read_only))
    {
        bail!("确认期间数据已变化，请重新查看计划");
    }
    let summary = if dest.is_none() && !plan.items.is_empty() {
        Some(boxes::run_restore(&paths, &mut base, &plan, false)?)
    } else {
        None
    };
    let remove = delete
        && summary
            .as_ref()
            .is_none_or(|r| r.cancelled == 0 && r.failed.is_empty() && r.skipped.is_empty());
    let deletion = if remove {
        restore::delete_box(&paths, &mut base, scope.context("缺少原盒")?, dest)
    } else {
        Ok(())
    };
    let deleted = remove && deletion.is_ok();
    let removed = APP.with_borrow_mut(|slot| {
        let app = slot.as_mut()?;
        app.base = base;
        if !deleted {
            return None;
        }
        let id = scope?;
        app.grids.remove(id);
        app.folds.remove(id);
        if let Some(icons) = app.icons.as_mut() {
            icons.show(id, &app.paths, &[], 0);
        }
        app.boxes.remove(id)
    });
    if let Some(win) = removed {
        close_deleted_box(win);
    }
    refresh_layers();
    panel::refresh();
    if let Some(result) = summary {
        boxes::show_summary(&result, deleted);
    }
    deletion
}

/// 只有删除索引成功后才撤掉拖放注册、合成场景和对应盒窗。
fn close_deleted_box(win: WindowId) {
    let Some(hwnd) = REGISTRY.with_borrow(|r| r.hwnd(win)) else {
        return;
    };
    drop_target::revoke(hwnd);
    SCENES.with_borrow_mut(|scenes| scenes.remove(&win));
    REGISTRY.with_borrow_mut(|r| r.remove(hwnd));
    // 安全：当前 STA 销毁自己创建并已注销的盒窗，控制窗和托盘继续运行。
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

/// 在鼠标位置弹出盒菜单。
fn show_box_menu(hwnd: HWND, box_id: &str, point: POINT) {
    // SAFETY: 菜单句柄在本函数内创建并销毁；窗口句柄由宿主提供且有效。
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING, BOX_CMD_RENAME, w!("重命名"));
        let _ = AppendMenuW(menu, MF_STRING, BOX_CMD_COLLAPSE, w!("折叠或展开"));
        let circle = current_layout(box_id).is_some_and(|l| l.circular);
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            BOX_SHAPE,
            if circle {
                w!("切换为矩形")
            } else {
                w!("切换为圆形")
            },
        );
        let _ = AppendMenuW(menu, MF_STRING, BOX_RESET_SIZE, w!("恢复默认尺寸"));
        let locked = current_layout(box_id).is_some_and(|layout| layout.locked);
        let label = if locked {
            w!("解锁位置")
        } else {
            w!("锁定位置")
        };
        let _ = AppendMenuW(menu, MF_STRING, BOX_CMD_LOCK, label);
        groups::append(menu, hwnd);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let kind = APP.with_borrow(|s| s.as_ref()?.base.box_by_id(box_id).map(|b| b.kind));
        let mapped = kind == Some(crate::model::Kind::Mapped);
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            BOX_RESTORE,
            if mapped {
                w!("解除本盒全部映射…")
            } else {
                w!("还原本盒…")
            },
        );
        let (nonempty, targets) = APP.with_borrow(|slot| {
            let Some(app) = slot.as_ref() else {
                return (false, Vec::new());
            };
            let nonempty = app
                .base
                .box_by_id(box_id)
                .is_some_and(|b| !b.items.is_empty());
            let targets = app
                .base
                .boxes
                .iter()
                .filter(|b| b.id != box_id && !b.archived && Some(b.kind) == kind)
                .map(|b| (b.id.clone(), b.name.clone()))
                .collect();
            (nonempty, targets)
        });
        let delete_label = if mapped && nonempty {
            w!("解除映射并删除本盒…")
        } else if nonempty {
            w!("还原全部条目并删除本盒…")
        } else {
            w!("删除空盒…")
        };
        let _ = AppendMenuW(menu, MF_STRING, BOX_DELETE, delete_label);
        // 目的盒按稳定 ID 映射，即使同名也可通过菜单序号区分。
        if nonempty {
            for (index, (_, name)) in targets.iter().enumerate() {
                let label: Vec<u16> = format!(
                    "转入 {}「{}」并删除本盒…",
                    index + 1,
                    name.replace('&', "&&")
                )
                .encode_utf16()
                .chain([0])
                .collect();
                let _ = AppendMenuW(
                    menu,
                    MF_STRING,
                    BOX_TRANSFER + index,
                    PCWSTR(label.as_ptr()),
                );
            }
        }
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD
                | TPM_RIGHTBUTTON
                | TPM_NONOTIFY
                | TRACK_POPUP_MENU_FLAGS(TPM_NOACTIVATE_RAW),
            point.x,
            point.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        match picked.0 as usize {
            cmd if groups::COMMANDS.contains(&cmd) => groups::command(hwnd, cmd),
            BOX_RESTORE => run_box_action(Some(box_id), false, None),
            BOX_DELETE => run_box_action(Some(box_id), true, None),
            cmd if cmd >= BOX_TRANSFER => {
                if let Some((dest, _)) = targets.get(cmd - BOX_TRANSFER) {
                    run_box_action(Some(box_id), true, Some(dest));
                }
            }
            BOX_SHAPE | BOX_RESET_SIZE => {
                if let Some(win) = APP.with_borrow(|s| s.as_ref()?.boxes.get(box_id).copied()) {
                    shape_action(hwnd, win, box_id, picked.0 as usize == BOX_SHAPE);
                }
            }
            BOX_CMD_RENAME => open_rename_dialog(box_id),
            BOX_CMD_COLLAPSE => toggle_collapsed(hwnd, box_id),
            BOX_CMD_LOCK => {
                // 明确修改锁定设置，同时同步临时布局。
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut() {
                        let _ = app.session.set_locked(&mut app.base, box_id, !locked);
                    }
                });
                repaint_box(box_id);
                persist();
            }
            _ => {}
        }
    }
}

/// 打开可激活的改名对话框，确认后写回 `Base` 并重绘。
fn open_rename_dialog(box_id: &str) {
    let current = APP.with(|cell| {
        let cell = cell.borrow();
        let app = cell.as_ref()?;
        app.base.box_by_id(box_id).map(|state| state.name.clone())
    });
    let Some(current) = current else { return };
    let id = box_id.to_string();
    RENAME.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(move |name: String| {
            let renamed = APP.with(|cell| {
                let mut cell = cell.borrow_mut();
                let app = cell.as_mut()?;
                app.base.rename(&id, &name).ok()
            });
            if renamed.is_some() {
                repaint_box(&id);
                persist();
            }
        }));
    });
    if let Err(err) = register_rename_class() {
        eprintln!("注册改名对话框失败：{err:#}");
        return;
    }
    // SAFETY: 类已注册，父窗口为空，参数均由本函数给出。
    let dialog = unsafe {
        CreateWindowExW(
            Default::default(),
            RENAME_CLASS,
            w!("重命名收纳盒"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            420,
            320,
            380,
            170,
            None,
            None,
            Some(instance()),
            None,
        )
    };
    match dialog {
        Ok(hwnd) => {
            // SAFETY: 对话框刚创建且有效，只查找它的编辑框并写入原名。
            unsafe {
                if let Ok(edit) = FindWindowExW(Some(hwnd), None, w!("EDIT"), None) {
                    let wide: Vec<u16> = current.encode_utf16().chain([0]).collect();
                    let _ = SetWindowTextW(edit, PCWSTR(wide.as_ptr()));
                }
            }
        }
        Err(err) => {
            eprintln!("创建改名对话框失败：{err:#}");
            RENAME.with(|cell| {
                cell.borrow_mut().take();
            });
        }
    }
}

/// 改名对话框的窗口过程。控件在 `WM_CREATE` 里创建。
unsafe extern "system" fn rename_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| match msg {
        WM_CREATE => {
            // SAFETY: 控件挂在刚创建的对话框上，实例句柄取自当前模块。
            unsafe {
                let _ = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    PCWSTR::null(),
                    WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    16,
                    16,
                    332,
                    28,
                    Some(hwnd),
                    // 子控件的 HMENU 参数只传递整数 ID，不指向内存。
                    Some(HMENU(std::ptr::without_provenance_mut(1))),
                    Some(instance()),
                    None,
                );
                let _ = CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    w!("确定"),
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    180,
                    64,
                    80,
                    30,
                    Some(hwnd),
                    Some(HMENU(std::ptr::without_provenance_mut(2))),
                    Some(instance()),
                    None,
                );
                let _ = CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    w!("取消"),
                    WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    268,
                    64,
                    80,
                    30,
                    Some(hwnd),
                    Some(HMENU(std::ptr::without_provenance_mut(3))),
                    Some(instance()),
                    None,
                );
            }
            Some(LRESULT(0))
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == 2 {
                // 确定：读出编辑框内容交给回调。
                // SAFETY: 编辑框是本对话框的子窗口，缓冲区在栈上有效。
                let name = unsafe {
                    FindWindowExW(Some(hwnd), None, w!("EDIT"), None)
                        .ok()
                        .map(|edit| {
                            let mut buffer = [0u16; 256];
                            let len = GetWindowTextW(edit, &mut buffer);
                            String::from_utf16_lossy(&buffer[..len.max(0) as usize])
                        })
                        .unwrap_or_default()
                };
                RENAME.with(|cell| {
                    if let Some(done) = cell.borrow_mut().take() {
                        done(name);
                    }
                });
                // SAFETY: 对话框由本过程创建，销毁发生在创建它的线程。
                let _ = unsafe { DestroyWindow(hwnd) };
            } else if id == 3 {
                RENAME.with(|cell| {
                    cell.borrow_mut().take();
                });
                // SAFETY: 同上。
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            Some(LRESULT(0))
        }
        WM_CLOSE => {
            RENAME.with(|cell| {
                cell.borrow_mut().take();
            });
            // SAFETY: 同上。
            let _ = unsafe { DestroyWindow(hwnd) };
            Some(LRESULT(0))
        }
        _ => None,
    }));
    match result {
        Ok(Some(value)) => value,
        Ok(None) | Err(_) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 注册改名对话框的窗口类。
fn register_rename_class() -> Result<()> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(rename_proc),
        hInstance: instance(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        hbrBackground: HBRUSH(std::ptr::null_mut()),
        lpszClassName: RENAME_CLASS,
        ..Default::default()
    };
    // SAFETY: 结构体按 WNDCLASSEXW 布局完整填充，类名为静态宽字符串。
    let atom = unsafe { RegisterClassExW(&class) };
    if atom == 0 {
        // SAFETY: 紧跟 RegisterClassExW 读取错误码。
        if unsafe { GetLastError() } != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS {
            bail!("注册改名对话框类失败");
        }
    }
    Ok(())
}

/// 窗口回调。整段包在 `catch_unwind` 里，禁止 panic 跨越 FFI 边界。
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // 系统拖动可能嵌套请求置前，只限制本实例常驻盒，保留快捷键临时前置。
        use windows::Win32::UI::WindowsAndMessaging::{
            MA_NOACTIVATE, WM_MOUSEACTIVATE, WM_WINDOWPOSCHANGING,
        };
        if matches!(msg, WM_WINDOWPOSCHANGING | WM_MOUSEACTIVATE) {
            let window = REGISTRY.with_borrow(|r| r.slots.get(&(hwnd.0 as isize)).map(|s| s.id));
            if let Some(win) = window
                && win != CONTROL
                && APP.with(|cell| {
                    cell.try_borrow().is_ok_and(|s| {
                        s.as_ref().is_some_and(|app| {
                            !app.session.summoning() && app.boxes.values().any(|v| *v == win)
                        })
                    })
                })
            {
                if msg == WM_MOUSEACTIVATE {
                    return Some(LRESULT(MA_NOACTIVATE as isize));
                }
                // 安全：WM_WINDOWPOSCHANGING 提供当前回调可写的 WINDOWPOS。
                unsafe {
                    keep_on_desktop(lparam);
                }
            }
        }
        // 系统关闭窗口时也要在句柄失效前撤销注册。
        if msg == WM_CLOSE || msg == windows::Win32::UI::WindowsAndMessaging::WM_DESTROY {
            drop_target::revoke(hwnd);
        }
        // 窗口真正消失时清掉登记项，保证处理器只释放一次。
        if msg == WM_NCDESTROY {
            REGISTRY.with(|cell| cell.borrow_mut().remove(hwnd));
            return None;
        }
        dispatch(hwnd, msg, wparam, lparam)
    }));
    match result {
        Ok(Some(value)) => value,
        // 未处理或发生 panic 都退回默认窗口过程，避免留下半处理状态。
        Ok(None) | Err(_) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 安全前提：参数来自当前线程的 WM_WINDOWPOSCHANGING，不能保存系统结构指针。
unsafe fn keep_on_desktop(l: LPARAM) {
    use windows::Win32::UI::WindowsAndMessaging::{HWND_BOTTOM, WINDOWPOS};
    // 安全：调用点已确认消息类型，系统结构在回调返回前可写。
    if let Some(pos) = unsafe { (l.0 as *mut WINDOWPOS).as_mut() } {
        pos.flags |= SWP_NOACTIVATE;
        // 只有主动切换层级时才允许解除置顶，普通拖动和显示请求只能置底。
        if pos.hwndInsertAfter != HWND_BOTTOM {
            pos.flags |= SWP_NOZORDER;
        }
    }
}

/// 由数据根派生互斥量名字，同一根只允许一个写进程。
fn lock_name(root: &Path) -> Vec<u16> {
    let mut hasher = Sha256::new();
    hasher.update(root.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut name = String::from("Local\\DeskCaddy-");
    for byte in &digest[..16] {
        name.push_str(&format!("{byte:02x}"));
    }
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 已有实例在跑时，把它的界面唤出来。返回 true 表示已通知，调用方应直接退出。
fn signal_existing(root: &Path, message: u32) -> bool {
    let name = lock_name(root);
    // 安全：同根摘要作为独立窗口类名，查找期间缓冲区有效，不读取其他线程的窗口标题。
    let control = unsafe { FindWindowExW(Some(HWND_MESSAGE), None, PCWSTR(name.as_ptr()), None) };
    match control {
        Ok(hwnd) => {
            // 桌面快捷方式启动的新进程将前台激活权交给同根宿主，便于恢复最小化面板。
            if message == WM_SHOW_PANEL {
                use windows::Win32::UI::WindowsAndMessaging::{
                    AllowSetForegroundWindow, GetWindowThreadProcessId,
                };
                let mut pid = 0;
                // 安全：仅查询刚找到的控制窗所属进程，不向其他进程广播授权。
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid != 0 {
                        let _ = AllowSetForegroundWindow(pid);
                    }
                }
            }
            // SAFETY: 句柄来自查找结果，只投递一条唤起消息。
            unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) }.is_ok()
        }
        Err(_) => false,
    }
}

/// 窗口宿主。字段记录每个组件是否初始化成功，释放时只还原成功的那部分。
pub struct Host {
    /// 仅测试进程会并行创建多个 STA 宿主。原生窗口类与合成资源共用进程，按宿主生命周期隔离。
    #[cfg(test)]
    test_ui: Option<std::sync::MutexGuard<'static, ()>>,
    /// 单实例互斥量，保证同一数据根只有一个写进程。
    lock: Option<HANDLE>,
    /// OLE 是否初始化成功，决定退出时是否调用 OleUninitialize。
    ole: bool,
    /// WinRT 调度队列控制器。
    queue: Option<DispatcherQueueController>,
    /// 窗口类是否注册成功。
    class: bool,
    /// 以数据根摘要命名的控制窗类，独立于所有盒窗。
    control_class: Option<Vec<u16>>,
    /// 隐藏控制窗句柄。
    control: Option<HWND>,
}

impl Host {
    /// 初始化 UI 线程并创建隐藏控制窗，不加载配置。
    ///
    /// 顺序固定：先启用 PerMonitorV2，再初始化 OLE 与 STA 调度队列，
    /// 最后才创建任何 HWND。
    pub fn start(root: &Path) -> Result<Self> {
        let mut host = Self {
            #[cfg(test)]
            test_ui: None,
            lock: None,
            ole: false,
            queue: None,
            class: false,
            control_class: None,
            control: None,
        };

        // 同根只允许一个写进程，第二个实例直接报错退出。
        let name = lock_name(root);
        // SAFETY: 名字是以零结尾的宽字符串，调用期间保持存活。
        let lock = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) }
            .context("创建单实例互斥量失败")?;
        // SAFETY: 紧跟 CreateMutexW 读取线程错误码，不会被中间调用覆盖。
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: 句柄由本函数创建且未被其他线程使用。
            let _ = unsafe { CloseHandle(lock) };
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
                .with_context(|| format!("数据根已被另一个实例占用：{}", root.display()));
        }
        host.lock = Some(lock);

        // 同根互斥检查先执行，重复实例测试仍走真实拒绝路径。文件和模型测试保持并行。
        #[cfg(test)]
        {
            static UI: std::sync::Mutex<()> = std::sync::Mutex::new(());
            host.test_ui = Some(UI.lock().unwrap_or_else(|e| e.into_inner()));
        }

        // 进程级 DPI 只能设置一次。并行创建隔离宿主时须将检查和设置放在同一临界区。
        {
            static DPI_INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = DPI_INIT.lock().unwrap_or_else(|err| err.into_inner());
            // 安全：创建窗口之前读取感知等级，内部上下文句柄不能直接与常量比较。
            let awareness =
                unsafe { GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()) };
            if awareness != DPI_AWARENESS_PER_MONITOR_AWARE {
                // 安全：仅在进程尚未启用按监视器感知时调用，真实失败仍上报。
                unsafe {
                    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                }
                .context("启用 PerMonitorV2 失败")?;
            }
        }

        // UI 线程先初始化 OLE，拖放与 Shell 交互都依赖它。
        // SAFETY: 保留参数为空，调用方保证只在 UI 线程调用一次。
        unsafe { OleInitialize(None) }.context("OleInitialize 失败")?;
        host.ole = true;

        // 再用 STA 初始化 WinRT 调度队列，后续合成与计时都走它。
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        };
        // SAFETY: 选项大小与结构体一致，线程类型为当前线程。
        let queue = unsafe { CreateDispatcherQueueController(options) }
            .context("创建 DispatcherQueue 失败")?;
        host.queue = Some(queue);

        // 合成设备在调度队列之后创建，全部盒窗共享；失败时降级为无合成模式。
        match Device::new() {
            Ok(device) => DEVICE.with(|cell| *cell.borrow_mut() = Some(device)),
            Err(err) => eprintln!("警告：合成设备初始化失败，窗口以无合成模式运行：{err:#}"),
        }

        register_class(CLASS_NAME)?;
        host.class = true;
        let control_class = PCWSTR(name.as_ptr());
        register_class(control_class)?;
        host.control_class = Some(name);

        // 控制窗挂在消息专用父窗口上，只接系统消息，不占桌面。
        let control = create_window(control_class, Some(HWND_MESSAGE), 0, 0, 0, 0, false)
            .context("创建控制窗失败")?;
        host.control = Some(control);
        REGISTRY.with(|cell| {
            cell.borrow_mut().insert(
                control,
                CONTROL,
                Role::Control,
                Box::new(move |_id, msg, wparam, lparam| {
                    // 系统用 MOD_NOREPEAT 过滤长按；过期热键按注册编号忽略。
                    if msg == WM_HOTKEY {
                        on_hotkey(wparam.0 as i32);
                        return Some(LRESULT(0));
                    }
                    if msg == super::gesture::WM_GESTURE {
                        // 忽略旧线程通知，手势只改变内存中的显隐，不写布局。
                        let accepted = APP.with_borrow_mut(|slot| {
                            slot.as_mut().is_some_and(|app| {
                                app.gesture
                                    .as_ref()
                                    .is_some_and(|g| g.generation == wparam.0)
                                    && app.session.desktop_click(&app.base)
                            })
                        });
                        if accepted {
                            update_layers(false);
                        }
                        return Some(LRESULT(0));
                    }
                    if msg == WM_TIMER && wparam.0 == ICON_FRAME_TIMER {
                        // 文件移入期间消息泵仍须运行，但不向 Explorer 正在拖放的窗口反复提交图像。
                        if !drop_target::busy() && flush_paints(false) {
                            // 安全：只停止本控制窗的图标定时器，折叠动画不受影响。
                            let _ = unsafe { KillTimer(Some(control), ICON_FRAME_TIMER) };
                        }
                        return Some(LRESULT(0));
                    }
                    if msg == WM_ICONS {
                        // 收完后台结果再重绘，避免回调重入时持有可变借用。
                        let (dirty, opened) = APP.with_borrow_mut(|slot| {
                            slot.as_mut()
                                .and_then(|app| app.icons.as_mut())
                                .map(|icons| (icons.drain(), icons.take_opened()))
                                .unwrap_or_default()
                        });
                        // 只有匹配的临时会话才恢复布局，常驻启动成功无需改变窗口或焦点。
                        for done in opened {
                            if done.request.token != summon_token() {
                                continue;
                            }
                            let name = done.request.item.name;
                            match (done.request.token, done.result) {
                                (Some(token), Ok(())) => {
                                    on_launch_result(token, Launch::Succeeded, "")
                                }
                                (Some(token), Err(err)) => on_launch_result(
                                    token,
                                    Launch::Failed,
                                    &format!("{name}。{err:#}"),
                                ),
                                (None, Err(err)) => {
                                    notify_user(&format!("无法打开 {name}。{err:#}"))
                                }
                                (None, Ok(())) => {}
                            }
                        }
                        for id in dirty {
                            if id == panel::DETAIL_VIEW {
                                panel::redraw_files();
                                continue;
                            }
                            queue_paint(&id);
                        }
                        return Some(LRESULT(0));
                    }
                    if msg == WM_REBUILD {
                        APP.with_borrow_mut(|slot| {
                            if let Some(icons) = slot.as_mut().and_then(|app| app.icons.as_mut()) {
                                icons.reset();
                            }
                        });
                        // 先释放失效的合成目标，再为同一批窗口重建设备和场景。
                        SCENES.with(|cell| cell.borrow_mut().clear());
                        DEVICE.with(|cell| *cell.borrow_mut() = None);
                        refresh_styles();
                        return Some(LRESULT(0));
                    }
                    if msg == WM_REQUEST_QUIT {
                        // SAFETY: PostQuitMessage 无前置条件，可在任意线程上下文调用。
                        unsafe { PostQuitMessage(0) };
                        return Some(LRESULT(0));
                    }
                    // 托盘：鼠标左键或右键松开时弹出菜单。
                    if msg == WM_TRAY {
                        let mouse = (lparam.0 & 0xFFFF) as u32;
                        if mouse == WM_RBUTTONUP || mouse == WM_LBUTTONUP {
                            popup_tray();
                        }
                        return Some(LRESULT(0));
                    }
                    // 第二个实例请求唤起界面。
                    if msg == WM_SHOW_PANEL {
                        handle_command(Command::Panel);
                        return Some(LRESULT(0));
                    }
                    if msg == WM_SHOW_ALL {
                        handle_command(Command::ShowAll);
                        return Some(LRESULT(0));
                    }
                    // Explorer 重建任务栏后重新添加图标，否则隐藏后没有入口。
                    if msg == TASKBAR_CREATED.with(|cell| cell.get()) && msg != 0 {
                        TRAY.with(|cell| {
                            if let Some(tray) = cell.borrow_mut().as_mut()
                                && let Err(err) = tray.rebuild()
                            {
                                eprintln!("重建托盘图标失败：{err:#}");
                            }
                        });
                        return Some(LRESULT(0));
                    }
                    // 验收用层级切换消息：wParam 是 Layer 序号。
                    if msg == WM_LAYER {
                        if let Some(layer) = Layer::from_index(wparam.0) {
                            set_layer_all(layer);
                        }
                        return Some(LRESULT(0));
                    }
                    None
                }),
            )
        });

        // 托盘图标：失败只降级为无托盘运行，不阻断启动。
        match Tray::add(control) {
            Ok(tray) => TRAY.with(|cell| *cell.borrow_mut() = Some(tray)),
            Err(err) => eprintln!("警告：托盘图标添加失败：{err:#}"),
        }
        // SAFETY: 注册系统广播消息，失败时返回 0，控制窗会忽略它。
        let created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        TASKBAR_CREATED.with(|cell| cell.set(created));

        Ok(host)
    }

    /// 正式启动：读取配置、创建各盒窗口并按会话状态设置层级。
    pub fn launch(paths: &Paths) -> Result<Self> {
        // 恢复日志可能提交索引，先取得单实例所有权，避免第二个进程同时恢复。
        let host = Self::start(paths.root())?;
        let loaded = match store::load(paths) {
            Ok(loaded) => loaded,
            Err(error) => {
                if !crate::ui::recovery::damaged(paths, &error)? {
                    return Err(error);
                }
                store::load(paths)?
            }
        };
        if loaded.damaged {
            eprintln!("警告：配置与备份都不可用，已只读打开并保留现场");
        } else if loaded.read_only {
            eprintln!("警告：配置版本较新，已只读打开");
        }
        let mut hotkeys = Hotkeys::new(host.control().context("缺少快捷键控制窗")?);
        // 首次注册失败仍允许打开设置及通过托盘显示全部。
        let conflict = hotkeys.replace(&loaded.base.hotkey, || Ok(())).err();
        let mut scene_errors = Vec::new();
        if !loaded.read_only {
            for slot in 0..3 {
                if let Err(e) = hotkeys.bind_scene(slot) {
                    scene_errors.push(e.to_string());
                }
            }
        }
        // 图标服务不可用时保留名称和占位图，盒窗仍可正常操作。
        let icons = Icons::start(paths.clone(), host.control().context("缺少图标通知窗口")?)
            .map_err(|err| eprintln!("启动图标读取线程失败：{err:#}"))
            .ok();
        APP.with(|cell| {
            *cell.borrow_mut() = Some(App {
                paths: paths.clone(),
                base: loaded.base,
                preview: None,
                session: Session::new(),
                hotkeys,
                gesture: None,
                read_only: loaded.read_only,
                boxes: BTreeMap::new(),
                grids: BTreeMap::new(),
                icons,
                pending_icons: Default::default(),
                effects_enabled: false,
                auto_hidden: Default::default(),
                folds: BTreeMap::new(),
                preview_grid: None,
                next_id: 0,
            });
        });
        let ids: Vec<String> = APP.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|app| {
                    app.base
                        .boxes
                        .iter()
                        .map(|state| state.id.clone())
                        .collect()
                })
                .unwrap_or_default()
        });
        for id in ids {
            if let Err(err) = open_box_window(&id) {
                eprintln!("创建盒窗失败：{err:#}");
            }
        }
        if !loaded.read_only
            && let Err(e) = panel::widgets::load(paths)
        {
            notify_user(&format!("插件加载失败。{e:#}"));
        }
        refresh_styles();
        refresh_layers();
        if !scene_errors.is_empty() {
            notify_user(&scene_errors.join("、"));
        }
        if let Some(err) = conflict {
            notify_user(&format!("快捷键不可用，请从托盘设置更换。{err}"));
        }
        // 合并提示，批量中断后只打扰用户一次。
        if !loaded.warnings.is_empty() {
            notify_user(&loaded.warnings.join("\n"));
        }
        Ok(host)
    }

    /// 先竞争同根互斥量，只有胜者加载配置和注册热键。并发启动时等待首个实例创建控制窗。
    pub fn launch_or_notify(paths: &Paths) -> Result<Option<Self>> {
        Self::launch_with_message(paths, WM_SHOW_ALL)
    }

    /// 重复双击时只激活同一数据根的面板。
    pub fn launch_panel_or_notify(paths: &Paths) -> Result<Option<Self>> {
        Self::launch_with_message(paths, WM_SHOW_PANEL)
    }

    /// 首次启动等收纳盒和配置加载完成再显示面板。
    pub fn show_panel(&self) -> Result<()> {
        panel::open()
    }

    fn launch_with_message(paths: &Paths, message: u32) -> Result<Option<Self>> {
        match Self::launch(paths) {
            Ok(host) => Ok(Some(host)),
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                for _ in 0..60 {
                    if signal_existing(paths.root(), message) {
                        return Ok(None);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(err.context("已有实例未能接收显示请求"))
            }
            Err(err) => Err(err),
        }
    }

    /// 控制窗句柄。
    pub fn control(&self) -> Option<HWND> {
        self.control
    }

    /// 创建一扇独立无主的收纳盒窗口。
    ///
    /// 盒窗不抢焦点、不进任务栏，也不申请重定向位图。
    /// 合成设备可用时同时建立该窗的圆角场景，右键切换背景。
    pub fn create_box(
        &mut self,
        id: WindowId,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        handler: Handler,
    ) -> Result<HWND> {
        if id == CONTROL {
            bail!("控制窗身份不可用于收纳盒");
        }
        let hwnd = create_window(CLASS_NAME, None, x, y, width, height, true)
            .with_context(|| format!("创建收纳盒窗口 {id:?} 失败"))?;
        let inserted = REGISTRY.with(|cell| cell.borrow_mut().insert(hwnd, id, Role::Box, handler));
        if !inserted {
            // 登记失败说明身份或句柄冲突，立即销毁避免留下孤儿窗口。
            // SAFETY: 句柄由本函数创建，尚未交给其他组件。
            let _ = unsafe { DestroyWindow(hwnd) };
            bail!("窗口身份重复：{id:?}");
        }
        DEVICE.with(|cell| {
            let cell = cell.borrow();
            let Some(device) = cell.as_ref() else { return };
            // SAFETY: hwnd 刚创建且有效，调用发生在创建它的 UI 线程。
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            let title = format!("DeskCaddy · 盒子 {}", id.0);
            match Scene::new(device, hwnd, width, height, dpi, DEFAULT_RADIUS_DIP, &title) {
                Ok(scene) => SCENES.with(|scenes| {
                    scenes.borrow_mut().insert(id, scene);
                }),
                Err(err) => {
                    // 场景失败不阻断窗口本身，记录原因后继续。
                    eprintln!("警告：创建合成场景失败（{id:?}）：{err:#}");
                }
            }
        });
        Ok(hwnd)
    }

    /// 销毁一扇窗口。重复销毁返回 `false`，不会再次释放处理器。
    pub fn destroy(&mut self, id: WindowId) -> bool {
        let Some(hwnd) = REGISTRY.with(|cell| cell.borrow().hwnd(id)) else {
            return false;
        };
        if id == CONTROL {
            // 主动销毁控制窗也要先释放注册，不能依赖宿主稍后析构。
            if summon_token().is_some() {
                handle_command(Command::Dismiss);
            }
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    app.icons.take();
                    app.gesture.take();
                    app.hotkeys.clear();
                }
            });
        } else {
            // 主动销毁单盒时同时撤销该视口的预取任务。
            APP.with_borrow_mut(|slot| {
                let Some(app) = slot.as_mut() else { return };
                if let Some((key, _)) = app.boxes.iter().find(|(_, win)| **win == id) {
                    app.grids.remove(key);
                    if let Some(icons) = app.icons.as_mut() {
                        icons.show(key, &app.paths, &[], 0);
                    }
                }
            });
        }
        drop_target::revoke(hwnd);
        // 先释放场景：DesktopWindowTarget 引用窗口句柄，必须在销毁窗口前断开。
        SCENES.with(|cell| {
            cell.borrow_mut().remove(&id);
        });
        // 先摘掉登记项再销毁，WM_NCDESTROY 里的移除就成为空操作。
        let removed = REGISTRY.with(|cell| cell.borrow_mut().remove(hwnd));
        if removed.is_none() {
            return false;
        }
        // SAFETY: 句柄来自注册表且仍有效，销毁与创建在同一线程。
        let _ = unsafe { DestroyWindow(hwnd) };
        if id == CONTROL {
            self.control = None;
        }
        true
    }

    /// 按身份取句柄，供发送消息与定位使用。
    pub fn hwnd(&self, id: WindowId) -> Option<HWND> {
        REGISTRY.with(|cell| cell.borrow().hwnd(id))
    }

    /// 同步发送一条消息并等待窗口过程返回。
    pub fn send(&self, id: WindowId, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let hwnd = self.hwnd(id)?;
        // SAFETY: 句柄来自注册表，同线程同步调用不会重入消息循环。
        Some(unsafe { SendMessageW(hwnd, msg, Some(wparam), Some(lparam)) })
    }

    /// 阻塞式消息循环。空闲时停在 GetMessage 上，不做轮询。
    pub fn run(&mut self) -> Result<i32> {
        let mut msg = MSG::default();
        loop {
            // SAFETY: 消息结构体在栈上有效，窗口过滤为全部消息。
            let state = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if state.0 == 0 {
                // 收到 WM_QUIT，正常退出。
                return Ok(msg.wParam.0 as i32);
            }
            if state.0 == -1 {
                bail!("GetMessage 失败");
            }
            // 外观窗独立处理 Tab、回车和 Escape。
            if panel::translate(&msg) || appearance::translate(&msg) {
                continue;
            }
            // SAFETY: 消息已由 GetMessage 填充完整。
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // 自动快照失败不回滚已提交业务。离开当前窗口回调后再提示，避免重入借用。
            if let Some(warning) =
                APP.with_borrow(|slot| store::take_warning(&slot.as_ref()?.paths))
            {
                notify_user(&warning);
            }
        }
    }
}

/// 弹出托盘菜单并执行所选命令。
fn popup_tray() {
    let (resident, summoning) = APP.with(|cell| {
        let cell = cell.borrow();
        cell.as_ref()
            .map(|app| (app.base.resident, app.session.summoning()))
            .unwrap_or((true, false))
    });
    let history = APP
        .with_borrow(|s| {
            s.as_ref()
                .filter(|a| {
                    !a.read_only && !summoning && !a.base.layout_locked && !drop_target::busy()
                })
                .map(|a| a.paths.clone())
        })
        .map(|p| crate::db::history::list(&p))
        .transpose()
        .unwrap_or_else(|e| {
            notify_user(&format!("读取布局历史失败。{e:#}"));
            None
        })
        .unwrap_or_default();
    let picked = TRAY.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|tray| tray.popup_with_lock(resident, summoning, layout_locked(), &history))
    });
    if let Some(command) = picked {
        handle_command(command);
    }
}

impl Drop for Host {
    /// 按初始化的相反顺序释放：窗口、窗口类、调度队列、OLE、互斥量。
    fn drop(&mut self) {
        // 互斥量是初始化的首项；没有取得它的第二实例不能清理已运行宿主的资源。
        if self.lock.is_none() {
            return;
        }
        panel::close();
        alignment::clear();
        panel::widgets::shutdown();
        appearance::close();
        finish_all_folds();
        if summon_token().is_some() {
            handle_command(Command::Dismiss);
        }
        persist();
        // 托盘图标必须赶在窗口销毁前移除，否则系统会留下一个失效图标。
        TRAY.with(|cell| {
            cell.borrow_mut().take();
        });
        // 合成场景持有 DesktopWindowTarget，必须先于窗口销毁全部释放。
        SCENES.with(|cell| cell.borrow_mut().clear());
        DEVICE.with(|cell| cell.borrow_mut().take());
        // App 持有的主键及 Esc 在这里统一注销。
        APP.with(|cell| cell.borrow_mut().take());
        // 先销毁盒窗再销毁控制窗，最后注销窗口类。
        let handles = REGISTRY.with(|cell| cell.borrow().handles());
        for (id, hwnd) in handles.into_iter().rev() {
            drop_target::revoke(hwnd);
            let removed = REGISTRY.with(|cell| cell.borrow_mut().remove(hwnd));
            if removed.is_some() {
                // SAFETY: 句柄来自注册表，销毁发生在创建它的线程。
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            if id == CONTROL {
                self.control = None;
            }
        }
        if let Some(name) = self.control_class.take() {
            // 安全：控制窗已销毁，当前实例在注册线程注销自己的类。
            let _ = unsafe { UnregisterClassW(PCWSTR(name.as_ptr()), Some(instance())) };
        }
        if self.class {
            // SAFETY: 类名与注册时一致，实例句柄取自当前模块。
            let _ = unsafe { UnregisterClassW(CLASS_NAME, Some(instance())) };
            self.class = false;
        }
        if let Some(queue) = self.queue.take() {
            // 请求关闭队列即可，异步动作由系统继续完成，这里不阻塞退出。
            let _ = queue.ShutdownQueueAsync();
        }
        if self.ole {
            // SAFETY: 与成功的 OleInitialize 成对调用，且在同一线程。
            unsafe { OleUninitialize() };
            self.ole = false;
        }
        if let Some(lock) = self.lock.take() {
            // SAFETY: 句柄由本结构创建并独占。
            let _ = unsafe { CloseHandle(lock) };
        }
    }
}

/// 当前模块实例句柄，注册窗口类与创建窗口共用。
fn instance() -> windows::Win32::Foundation::HINSTANCE {
    // SAFETY: 传入空模块名返回当前模块句柄，不会失败。
    let module = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    windows::Win32::Foundation::HINSTANCE(module.0)
}

/// 注册窗口类。已注册时视为成功，支持重复启动与测试并行。
fn register_class(class_name: PCWSTR) -> Result<()> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: instance(),
        // 大小图标分别按系统指标选择，窗口类和托盘共用嵌入资源。
        hIcon: super::tray::app_icon(false),
        hIconSm: super::tray::app_icon(true),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        // 背景留空，由合成层绘制。
        hbrBackground: HBRUSH(std::ptr::null_mut()),
        lpszClassName: class_name,
        ..Default::default()
    };
    // 安全：结构体按 WNDCLASSEXW 布局填充，调用方持有零结尾类名直到注销。
    let atom = unsafe { RegisterClassExW(&class) };
    if atom == 0 {
        // SAFETY: 紧跟 RegisterClassExW 读取错误码。
        if unsafe { GetLastError() } != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS {
            bail!("注册窗口类失败");
        }
    }
    Ok(())
}

/// 创建一扇无主弹出窗口。
fn create_window(
    class_name: PCWSTR,
    parent: Option<HWND>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    visible: bool,
) -> Result<HWND> {
    // SAFETY: 类已注册，父窗口为消息窗口或空，参数均由调用方给出。
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            class_name,
            PCWSTR::null(),
            WS_POPUP,
            x,
            y,
            width,
            height,
            parent,
            None,
            Some(instance()),
            None,
        )
    }?;
    if visible {
        // 显示但不抢焦点，盒窗始终不打断当前应用。
        // SAFETY: 句柄刚创建且有效。
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    } else {
        // SAFETY: 句柄刚创建且有效。
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    Ok(hwnd)
}

/// 把窗口移到指定层级位置，不改变尺寸与焦点。
pub fn place(hwnd: HWND, insert_after: Option<HWND>, flags: u32) -> Result<()> {
    // SAFETY: 调用方保证句柄有效，flags 由调用方按语义组合。
    unsafe {
        SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS(flags),
        )
    }
    .context("SetWindowPos 失败")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use tempfile::tempdir;

    /// 探针消息，仅用于验证事件按窗口身份分发。
    const WM_PROBE: u32 = WM_APP + 2;

    /// 处理器被释放时计数，用来验证重复销毁不会重复释放。
    struct DropCount(Rc<Cell<usize>>);

    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    #[ignore = "通过 Shell 启动两个隔离测试链接，单独运行"]
    fn p17_open_native_click_and_restore() -> Result<()> {
        use crate::win::shell;
        use std::{fs, time::Duration};
        let tmp = tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let exe = paths.documents.join("DeskCaddyProbe.exe");
        fs::copy(std::env::current_exe()?, &exe)?;
        let dir = paths.documents.join("工作目录");
        fs::create_dir(&dir)?;
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        for i in 1..=2 {
            base.add_item(&id, &format!("测试 {i}.lnk"))?;
            let path = store::item_path(&paths, base.boxes[0].items.last().unwrap());
            fs::create_dir_all(path.parent().unwrap())?;
            shell::probe_link(&exe, &dir, &path, i)?;
        }
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let win = WindowId(1);
        // 安全：测试窗口由当前宿主持有，按实际 DPI 合成鼠标输入。
        let dpi = unsafe { GetDpiForWindow(host.hwnd(win).unwrap()) };
        for i in 1..=2 {
            if i == 2 {
                APP.with_borrow_mut(|s| {
                    let app = s.as_mut().unwrap();
                    app.session.summon(&app.base);
                });
                refresh_layers();
                assert!(summon_token().is_some());
            }
            let point =
                LPARAM((((60 * dpi / 96) << 16) | ((44 + (i - 1) * 76) * dpi / 96)) as isize);
            host.send(win, WM_LBUTTONDOWN, WPARAM(1), point);
            host.send(win, WM_LBUTTONUP, WPARAM(0), point);
            let end = Instant::now() + Duration::from_secs(12);
            let receipt = dir.join(format!("ok-{i}"));
            while (!receipt.exists() || summon_token().is_some()) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
                host.send(CONTROL, WM_ICONS, WPARAM(0), LPARAM(0));
            }
            assert_eq!(
                fs::read(&receipt).with_context(|| format!("未收到第 {i} 个启动回执"))?,
                b"ok"
            );
            assert!(summon_token().is_none());
            assert!(APP.with_borrow(|s| {
                let app = s.as_ref().unwrap();
                matches!(app.session.shown(&app.base, &id), Some(Shown::Resident))
            }));
            shell::check_icon(
                &store::item_path(&paths, &base.boxes[0].items[i as usize - 1]),
                i as i32,
            )?;
        }
        Ok(())
    }

    #[test]
    fn p16_grid_window_scroll_and_fold() -> Result<()> {
        use std::fs;
        use std::time::Duration;
        let tmp = tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let mut base = Base::default();
        // 本用例固定验证原有 40 DIP 四列布局及缓存容量。
        base.appearance.icon_dip = 40;
        let id = base.boxes[0].id.clone();
        for i in 0..100 {
            base.add_item(&id, &format!("隔离测试长文件名称 {i}.url"))?;
        }
        // 先明确写入样例索引，避免把无配置的遗留实体当成全新安装。
        store::save(&paths, &base)?;
        let link = store::item_path(&paths, &base.boxes[0].items[0]);
        fs::create_dir_all(link.parent().unwrap())?;
        fs::write(&link, b"[InternetShortcut]\r\nURL=about:blank\r\n")?;
        let host = Host::launch(&paths)?;
        let win = WindowId(1);
        let hwnd = host.hwnd(win).unwrap();
        let stats = || APP.with_borrow(|s| s.as_ref().unwrap().icons.as_ref().unwrap().stats(&id));
        let hover = || APP.with_borrow(|s| s.as_ref().unwrap().grids[&id].hovered);
        // 安全：窗口仅由当前测试 STA 持有，按实际 DPI 构造客户区鼠标坐标。
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let point = LPARAM((((60 * dpi / 96) << 16) | (44 * dpi / 96)) as isize);
        let end = Instant::now() + Duration::from_secs(10);
        while stats().1 == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            host.send(CONTROL, WM_ICONS, WPARAM(0), LPARAM(0));
        }
        assert!(stats().1 > 0);
        assert_eq!(stats().0, 16);
        host.send(win, WM_MOUSEMOVE, WPARAM(0), point);
        assert_eq!(hover(), Some(0));
        // 按住图标并在原格移动不应先撤销高亮再整盒重绘，取消捕获避免真正启动链接。
        PAINT_COUNT.set(0);
        host.send(win, WM_LBUTTONDOWN, WPARAM(1), point);
        assert_eq!(hover(), Some(0));
        for _ in 0..20 {
            host.send(win, WM_MOUSEMOVE, WPARAM(1), point);
        }
        assert_eq!(PAINT_COUNT.get(), 0);
        host.send(
            win,
            windows::Win32::UI::WindowsAndMessaging::WM_CANCELMODE,
            WPARAM(0),
            LPARAM(0),
        );
        release_item(hwnd);
        host.send(
            win,
            WM_MOUSEWHEEL,
            WPARAM((-120i16 as u16 as usize) << 16),
            point,
        );
        assert_eq!(hover(), None);
        host.send(win, WM_MOUSEMOVE, WPARAM(0), point);
        assert_eq!(hover(), Some(4));
        // 模拟消息延迟到达，缩放应精确到达终点并释放窗口计时器。
        std::thread::sleep(Duration::from_millis(120));
        host.send(win, WM_TIMER, WPARAM(ZOOM_TIMER), LPARAM(0));
        APP.with_borrow(|slot| {
            let grid = &slot.as_ref().unwrap().grids[&id];
            assert_eq!(grid.zoom.amount(4, Instant::now()), 1.);
        });
        // 安全：只检查当前隔离窗口的悬停计时器。
        assert!(unsafe { KillTimer(Some(hwnd), ZOOM_TIMER) }.is_err());
        host.send(win, WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
        assert_eq!(hover(), None);
        host.send(win, WM_MOUSEWHEEL, WPARAM(120 << 16), point);
        let old = stats().2;
        host.send(CONTROL, WM_REBUILD, WPARAM(0), LPARAM(0));
        assert!(stats().2 > old);
        toggle_collapsed(hwnd, &id);
        finish_all_folds();
        assert_eq!(stats().0, 0);
        toggle_collapsed(hwnd, &id);
        finish_all_folds();
        assert_eq!(stats().0, 16);
        Ok(())
    }

    #[test]
    fn p11_hotkey_windows_and_restore() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            ES_MULTILINE, GW_HWNDPREV, GWL_EXSTYLE, GetWindow, GetWindowLongW, WS_EX_TOPMOST,
        };
        // 一个展开盒、一个折叠盒。双屏时分别摆放，单屏时分开放置。
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        let second = base.create_box("折叠盒")?;
        let screens = monitor::enumerate();
        eprintln!("隔离窗口测试使用 {} 块屏幕", screens.len());
        let primary = screens.iter().find(|m| m.primary).unwrap();
        let layout = &mut base.box_mut(&second).unwrap().layout;
        layout.collapsed = true;
        if let Some(other) = screens.iter().find(|m| !m.primary) {
            layout.screen = other.id.clone();
        } else {
            layout.x += 380;
        }
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let windows = [
            host.hwnd(WindowId(1)).unwrap(),
            host.hwnd(WindowId(2)).unwrap(),
        ];
        let key_id = |action| APP.with(|cell| cell.borrow().as_ref().unwrap().hotkeys.id(action));
        let press = |key: i32| {
            host.send(CONTROL, WM_HOTKEY, WPARAM(key as usize), LPARAM(0));
        };
        let toggle = key_id(HotkeyAction::Toggle).unwrap();
        let frame = |hwnd| {
            let mut rect = RECT::default();
            // 安全：仅读取本测试创建且仍存活的窗口。
            unsafe {
                GetWindowRect(hwnd, &mut rect).unwrap();
            }
            (rect.left, rect.top, rect.right, rect.bottom)
        };
        let before = windows.map(frame);
        if let Some(other) = screens.iter().find(|m| !m.primary) {
            // 必须验证两个真实屏幕的工作区归属，不能仅检查恢复前后矩形相等。
            for (screen, (left, top, right, bottom)) in [primary, other].into_iter().zip(before) {
                assert!(screen.work.contains(&Rect {
                    left,
                    top,
                    right,
                    bottom
                }));
            }
        }
        let check = |visible: bool, top: bool| {
            for hwnd in windows {
                // 安全：只查询隔离盒窗的可见性和置顶标志。
                unsafe {
                    assert_eq!(IsWindowVisible(hwnd).as_bool(), visible);
                    assert_eq!(
                        GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0,
                        top
                    );
                }
            }
            assert_eq!(windows.map(frame), before);
            assert_eq!(key_id(HotkeyAction::Cancel).is_some(), top);
        };
        // 使用无焦点的全屏原生编辑控件模拟遮挡，不打开用户文档。
        let b = primary.bounds;
        // 安全：本线程创建独立编辑窗，无输入文件或外部指针。
        let editor = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("EDIT"),
                w!("DeskCaddy 隔离测试"),
                WS_POPUP | WS_VISIBLE | WINDOW_STYLE(ES_MULTILINE as u32),
                b.left,
                b.top,
                b.width(),
                b.height(),
                None,
                None,
                Some(instance()),
                None,
            )?
        };
        let saved = std::fs::read(paths.database()?)?;
        for mode in 0..3 {
            // 分别模拟常驻开启、常驻关闭、手势隐藏。
            APP.with(|cell| {
                let mut cell = cell.borrow_mut();
                let app = cell.as_mut().unwrap();
                app.base.resident = mode != 1;
                if mode == 2 {
                    app.session.toggle_gesture();
                }
            });
            refresh_layers();
            check(mode == 0, false);
            press(toggle);
            check(true, true);
            // 沿 Z 序确认两个盒窗均排在全屏编辑控件上方。
            let mut above = Vec::new();
            let mut cursor = editor;
            // 安全：只枚举编辑窗上方的窗口句柄，不读取其他窗口内容。
            while let Ok(prev) = unsafe { GetWindow(cursor, GW_HWNDPREV) } {
                if above.contains(&prev) {
                    break;
                }
                above.push(prev);
                cursor = prev;
            }
            assert!(windows.iter().all(|hwnd| above.contains(hwnd)));
            let token = summon_token().unwrap();
            let esc = key_id(HotkeyAction::Cancel).unwrap();
            APP.with(|cell| {
                let mut cell = cell.borrow_mut();
                let app = cell.as_mut().unwrap();
                app.session.move_box(&mut app.base, &id, 15, 24).unwrap();
                app.session
                    .toggle_collapsed(&mut app.base, &second)
                    .unwrap();
            });
            refresh_layers();
            assert_ne!(windows.map(frame), before);
            on_launch_result(token, Launch::Failed, "模拟启动失败");
            assert_eq!(summon_token(), Some(token));
            assert_ne!(windows.map(frame), before);
            on_launch_result(token, Launch::Succeeded, "");
            check(mode == 0, false);
            press(toggle);
            let next = summon_token().unwrap();
            press(esc);
            on_launch_result(token, Launch::Succeeded, "");
            assert_eq!(summon_token(), Some(next));
            press(key_id(HotkeyAction::Cancel).unwrap());
            check(mode == 0, false);
            press(toggle);
            press(toggle);
            check(mode == 0, false);
            press(toggle);
            on_launch_result(summon_token().unwrap(), Launch::Cancelled, "");
            check(mode == 0, false);
            assert_eq!(std::fs::read(paths.database()?)?, saved);
            APP.with(|cell| assert_eq!(cell.borrow().as_ref().unwrap().base.boxes, base.boxes));
        }
        // 安全：仅销毁本测试创建的编辑控件。
        unsafe {
            DestroyWindow(editor)?;
        }
        // Esc 被其他应用占用时，原热键仍能收回；更改主键冲突则保持旧键。
        let mut occupied = Hotkeys::new(HWND::default());
        occupied.escape(true)?;
        occupied.replace("Ctrl+Alt+K", || Ok(()))?;
        press(toggle);
        assert!(summon_token().is_some());
        assert_eq!(key_id(HotkeyAction::Cancel), None);
        press(toggle);
        check(false, false);
        handle_command(Command::Appearance);
        appearance::test_hotkey("Ctrl+Alt+K", false)?;
        assert_eq!(key_id(HotkeyAction::Toggle), Some(toggle));
        assert_eq!(store::load(&paths)?.base.hotkey, "Ctrl+Alt+Space");
        appearance::test_hotkey("Ctrl+Shift+J", true)?;
        assert_eq!(store::load(&paths)?.base.hotkey, "Ctrl+Shift+J");
        press(toggle);
        assert_eq!(summon_token(), None);
        drop(occupied);
        press(key_id(HotkeyAction::Toggle).unwrap());
        check(true, true);
        // 第二个实例被拒绝时不得意外注销第一实例的快捷键。
        assert!(Host::start(paths.root()).is_err());
        check(true, true);
        drop(host);
        // 正在唤出时退出也必须释放主键和取消键。
        let mut probe = Hotkeys::new(HWND::default());
        probe.replace("Ctrl+Shift+J", || Ok(()))?;
        probe.escape(true)?;
        Ok(())
    }

    // 通过真实盒窗宿主提交失败，核对界面持有的常驻模型和重开结果。
    #[test]
    fn db05_host_rollback() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let old = store::load(&paths)?.base;
        let _host = Host::launch(&paths)?;
        let raw = rusqlite::Connection::open(paths.database()?)?;
        raw.execute_batch("BEGIN IMMEDIATE")?;
        APP.with_borrow_mut(|slot| slot.as_mut().unwrap().base.boxes[0].layout.x += 55);
        persist();
        raw.execute_batch("ROLLBACK")?;
        APP.with_borrow(|slot| assert_eq!(slot.as_ref().unwrap().base, old));
        assert_eq!(store::load(&paths)?.base, old);
        // 让真实保存连接耗尽可分配页，再通过延迟外键约束单独模拟提交阶段失败。
        crate::db::delta::LIMIT_NEXT_SAVE.set(true);
        APP.with_borrow_mut(|slot| {
            slot.as_mut().unwrap().base.boxes[0].name = "超出容量".repeat(100_000);
        });
        persist();
        APP.with_borrow(|slot| assert_eq!(slot.as_ref().unwrap().base, old));
        assert_eq!(store::load(&paths)?.base, old);
        raw.execute_batch(
            "CREATE TABLE deferred_failure(id TEXT REFERENCES boxes(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER reject_commit AFTER UPDATE ON boxes
             BEGIN INSERT INTO deferred_failure VALUES('missing'); END",
        )?;
        APP.with_borrow_mut(|slot| slot.as_mut().unwrap().base.boxes[0].layout.y += 55);
        persist();
        APP.with_borrow(|slot| assert_eq!(slot.as_ref().unwrap().base, old));
        assert_eq!(store::load(&paths)?.base, old);
        Ok(())
    }

    // 用隔离窗口验证旧布局兼容性、实际裁剪和两种形状分别记忆尺寸。
    #[test]
    fn shape_resize_roundtrip() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        let layout = &mut base.boxes[0].layout;
        *layout = serde_json::from_str(
            r#"{"screen":"primary","x":20,"y":20,"width":210,"height":390,"locked":false,"collapsed":false}"#,
        )?;
        assert!(!layout.circular);
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let win = WindowId(1);
        let hwnd = host.hwnd(win).unwrap();
        change_size(hwnd, win, &id, |l| l.circular = true);
        // 走窗口消息路径，圆形右侧拖动只改变直径。
        let scale = monitor::scale(unsafe { GetDpiForWindow(hwnd) });
        let px = |d: i32| (d as f64 * scale).round() as i32;
        let send = |msg, x: i32, y: i32| {
            host.send(win, msg, WPARAM(1), LPARAM(((y << 16) | x) as isize));
        };
        send(WM_LBUTTONDOWN, px(320) - 3, px(160));
        send(WM_MOUSEMOVE, px(360) - 3, px(160));
        send(WM_LBUTTONUP, px(360) - 3, px(160));
        let mut r = RECT::default();
        // 安全：读取本测试拥有的窗口客户区。
        unsafe {
            GetClientRect(hwnd, &mut r)?;
        }
        assert_eq!(r.right, r.bottom);
        SCENES.with_borrow(|s| assert_eq!(s[&win].style_snapshot().1, r.right / 2));
        assert!(store::load(&paths)?.base.boxes[0].layout.circular);
        change_size(hwnd, win, &id, |l| l.circular = false);
        let saved = store::load(&paths)?.base.boxes.remove(0).layout;
        assert_eq!((saved.width, saved.height, saved.diameter), (210, 390, 360));
        // 矩形先变窄再拉长，中途取消时还原已提交的几何。
        send(WM_LBUTTONDOWN, px(210) - 3, px(100));
        send(WM_MOUSEMOVE, px(180) - 3, px(100));
        send(WM_LBUTTONUP, px(180) - 3, px(100));
        send(WM_LBUTTONDOWN, px(80), px(390) - 3);
        send(WM_LBUTTONUP, px(80), px(420) - 3);
        send(WM_LBUTTONDOWN, px(180) - 3, px(100));
        send(WM_MOUSEMOVE, px(300) - 3, px(100));
        send(windows::Win32::UI::WindowsAndMessaging::WM_CANCELMODE, 0, 0);
        unsafe {
            GetClientRect(hwnd, &mut r)?;
        }
        assert_eq!((r.right, r.bottom), (px(180), px(420)));
        // 左上角拖动后，松开消息坐标相对已移动的窗口，不能重复累加位移。
        send(WM_LBUTTONDOWN, 4, 4);
        send(WM_MOUSEMOVE, (4 - px(12)) & 0xffff, 4 - px(12));
        send(WM_LBUTTONUP, 4, 4);
        let l = store::load(&paths)?.base.boxes.remove(0).layout;
        assert_eq!((l.x, l.y, l.width, l.height), (8, 8, 192, 432));
        change_size(hwnd, win, &id, |l| {
            l.x = 20;
            l.y = 20;
            l.width = 180;
            l.height = 420;
        });
        drop(host);
        // 原线程的 DispatcherQueue 异步关闭，在新线程模拟重启，只传入隔离路径。
        let size = std::thread::spawn(move || -> Result<_> {
            let restarted = Host::launch(&paths)?;
            let mut rect = RECT::default();
            // 安全：窗口属于重启后的当前线程，输出矩形在调用期间有效。
            unsafe { GetClientRect(restarted.hwnd(win).unwrap(), &mut rect)? };
            Ok((rect.right, rect.bottom))
        })
        .join()
        .unwrap()?;
        assert_eq!(size, (px(180), px(420)));
        Ok(())
    }

    #[test]
    fn wallpaper_change_refreshes_box() -> Result<()> {
        use crate::ui::wallpaper::cached_for_test;
        use windows::Win32::UI::WindowsAndMessaging::*;
        let tmp = tempdir()?;
        let host = Host::launch(&Paths::sandbox(tmp.path())?)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let before = active_style();
        cached_for_test(None);
        // 安全：仅向当前线程的样例盒窗发送通知，不调用系统壁纸设置接口。
        unsafe {
            SendMessageW(
                hwnd,
                WM_SETTINGCHANGE,
                Some(WPARAM(SPI_SETDESKWALLPAPER.0 as usize)),
                None,
            );
        }
        assert!(cached_for_test(None).is_some());
        assert_eq!(before, active_style());
        Ok(())
    }

    #[test]
    fn glass_uses_app_blur_without_system_transparency() -> Result<()> {
        // 使用隔离盒和真实合成场景验证，系统材质策略关闭时仍可主动选择玻璃。
        let tmp = tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let mut base = Base::default();
        base.appearance.theme = crate::model::Theme::Glass;
        base.appearance.frosted = true;
        store::save(&paths, &base)?;
        let _host = Host::launch(&paths)?;
        let mode = || SCENES.with_borrow(|scenes| scenes[&WindowId(1)].mode());
        assert_eq!(mode(), crate::ui::scene::Backdrop::Frosted);
        base.appearance.frosted = false;
        preview_style(Some(base.appearance));
        assert_eq!(mode(), crate::ui::scene::Backdrop::Clear);
        preview_style(None);
        assert_eq!(mode(), crate::ui::scene::Backdrop::Frosted);
        Ok(())
    }

    #[test]
    fn p10_style_preview_cancel_and_restart() -> Result<()> {
        use crate::model::Appearance;
        // 两个隔离盒共用偏好，只有实际裁剪半径受折叠高度影响。
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        let second = base.create_box("折叠盒")?;
        base.box_mut(&second).unwrap().layout.collapsed = true;
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        // 安全：测试期间窗口由宿主持有，仅读取缩放比例。
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let style = Appearance {
            // 高级设置只调整材质，沿用面板当前主题。
            theme: base.appearance.theme,
            icon_dip: base.appearance.icon_dip,
            follow: false,
            border_opacity: base.appearance.border_opacity,
            tile_opacity: base.appearance.tile_opacity,
            opacity: 0,
            radius_dip: 40.0,
            frosted: false,
        };
        preview_style(Some(style.clone()));
        SCENES.with(|scenes| {
            let scenes = scenes.borrow();
            assert_eq!(scenes.len(), 2);
            // 125% 下标题栏高 45 个物理像素，半径上限向下取整为 22。
            let scale = monitor::scale(dpi);
            let expanded = (40.0 * scale).round() as i32;
            let folded = (36.0 * scale).round() as i32 / 2;
            for (index, radius) in [(1, expanded), (2, folded)] {
                let (alpha, corner, foreground) = scenes[&WindowId(index)].style_snapshot();
                assert_eq!(alpha, 0);
                assert_eq!(corner, radius);
                assert_eq!(foreground, 1.0);
            }
        });
        // 透明背景上的内容区仍由盒窗接收点击，不修改全窗透明度。
        let mut rect = RECT::default();
        // 安全：宿主持有隔离窗口，仅读取屏幕坐标并发送命中查询。
        unsafe {
            GetWindowRect(hwnd, &mut rect)?;
        }
        let x = (rect.left + rect.right) / 2;
        let y = (rect.top + rect.bottom) / 2;
        let point = LPARAM((x as u16 as isize) | ((y as u16 as isize) << 16));
        let hit = host.send(
            WindowId(1),
            windows::Win32::UI::WindowsAndMessaging::WM_NCHITTEST,
            WPARAM(0),
            point,
        );
        assert_eq!(
            hit,
            Some(LRESULT(
                windows::Win32::UI::WindowsAndMessaging::HTCLIENT as isize
            ))
        );
        // 设置窗使用真正的 Win32 轨道条和按钮，单实例再次激活保留滑块位置。
        preview_style(None);
        handle_command(Command::Appearance);
        appearance::test_dialog(&style)?;
        assert_eq!(active_style().unwrap(), Appearance::default());
        // 模拟设备重建，未提交的预览和两个原有窗口应保留。
        preview_style(Some(style.clone()));
        host.send(CONTROL, WM_REBUILD, WPARAM(0), LPARAM(0));
        SCENES.with(|scenes| {
            assert_eq!(scenes.borrow().len(), 2);
            assert_eq!(scenes.borrow()[&WindowId(1)].style_snapshot().0, 0);
        });
        // 预览中即使其他操作触发保存，也不能把草稿写进配置。
        persist();
        assert_eq!(store::load(&paths)?.base.appearance, Appearance::default());
        preview_style(None);
        SCENES.with(|scenes| {
            let (alpha, _, foreground) = scenes.borrow()[&WindowId(1)].style_snapshot();
            assert_eq!((alpha, foreground), (140, 1.0));
        });
        let full = Appearance {
            opacity: 100,
            frosted: true,
            ..style
        };
        appearance::test_apply(&full)?;
        SCENES.with(|scenes| {
            let (alpha, _, foreground) = scenes.borrow()[&WindowId(1)].style_snapshot();
            assert_eq!((alpha, foreground), (255, 1.0));
        });
        // 启用或禁用透明效果均可测试未挂载的效果画刷，不能据此判定真机虚化。
        DEVICE.with(|cell| Scene::test_blur_brush(cell.borrow().as_ref().unwrap()))?;
        drop(host);
        assert_eq!(store::load(&paths)?.base.appearance, full);
        // 在新 UI 线程按原隔离根重启，验证实际场景也恢复了配置。
        std::thread::spawn(move || -> Result<()> {
            let _host = Host::launch(&paths)?;
            assert_eq!(active_style(), Some(full));
            SCENES.with(|scenes| {
                let scenes = scenes.borrow();
                let (alpha, radius, foreground) = scenes[&WindowId(1)].style_snapshot();
                assert_eq!((alpha, foreground), (255, 1.0));
                assert_eq!(radius, (40.0 * monitor::scale(dpi)).round() as i32);
                if !appearance::effects_enabled() {
                    assert_eq!(
                        scenes[&WindowId(1)].mode(),
                        crate::ui::scene::Backdrop::Clear
                    );
                }
            });
            Ok(())
        })
        .join()
        .unwrap()?;
        Ok(())
    }

    #[test]
    fn p09_fold_window_and_session() -> Result<()> {
        use std::time::Duration;
        use windows::Win32::Graphics::Gdi::GetWindowRgnBox;
        use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW};

        // 仅给本次隔离实例投递消息，不向桌面发送真实鼠标输入。
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let base = Base::default();
        let id = base.boxes[0].id.clone();
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let window = WindowId(1);
        let hwnd = host.hwnd(window).context("缺少测试盒窗")?;
        let click = || {
            let point = LPARAM((12 << 16) | 70);
            host.send(window, WM_LBUTTONDOWN, WPARAM(1), point);
            host.send(window, WM_LBUTTONUP, WPARAM(0), point);
        };
        let wait = || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while APP.with(|cell| !cell.borrow().as_ref().unwrap().folds.is_empty()) {
                assert!(Instant::now() < deadline, "动画未停止");
                let mut msg = MSG::default();
                // 安全：从当前线程只取本窗口的定时消息，缓冲区在分发期间有效。
                unsafe {
                    if PeekMessageW(&mut msg, Some(hwnd), WM_TIMER, WM_TIMER, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let height = || {
            let mut r = RECT::default();
            // 安全：测试宿主持有窗口，矩形输出地址可写。
            unsafe { GetWindowRect(hwnd, &mut r).unwrap() };
            r.bottom - r.top
        };
        let expanded = height();
        // 空白区也要响应离开，悬停复原且不写入常驻布局。
        let pointer = |msg| host.send(window, msg, WPARAM(0), LPARAM((12 << 16) | 70));
        let expire = || {
            host.send(window, WM_TIMER, WPARAM(AUTO_TIMER), LPARAM(0));
            wait();
        };
        pointer(WM_MOUSEMOVE);
        pointer(WM_MOUSELEAVE);
        pointer(WM_MOUSEMOVE);
        expire();
        assert_eq!(height(), expanded);
        // 按住标题时即便收到离开通知也不能打断拖动。
        host.send(window, WM_LBUTTONDOWN, WPARAM(1), LPARAM((12 << 16) | 70));
        pointer(WM_MOUSELEAVE);
        expire();
        assert_eq!(height(), expanded);
        host.send(window, WM_LBUTTONUP, WPARAM(0), LPARAM((12 << 16) | 170));
        expire();
        assert!(height() < expanded);
        let hidden_height = height();
        // 唤出使用原始展开高度，退出后恢复自动收起的视图。
        APP.with_borrow_mut(|s| {
            let app = s.as_mut().unwrap();
            app.session.summon(&app.base);
        });
        update_layers(false);
        assert_eq!(height(), expanded);
        pointer(WM_MOUSEMOVE);
        pointer(WM_MOUSELEAVE);
        expire();
        assert_eq!(height(), expanded);
        handle_command(Command::Dismiss);
        assert_eq!(height(), hidden_height);
        assert!(!store::load(&paths)?.base.boxes[0].layout.collapsed);
        pointer(WM_MOUSEMOVE);
        expire();
        assert_eq!(height(), expanded);
        // 模拟一次只有按下与松开消息的快速拖动，不能触发折叠。
        host.send(window, WM_LBUTTONDOWN, WPARAM(1), LPARAM((12 << 16) | 70));
        host.send(window, WM_LBUTTONUP, WPARAM(0), LPARAM((12 << 16) | 170));
        wait();
        assert_eq!(height(), expanded);
        for _ in 0..10 {
            click();
        }
        wait();
        assert_eq!(height(), expanded);
        click();
        // 有动画时，尚未到达终点前不写入折叠状态。
        if APP.with(|cell| cell.borrow().as_ref().unwrap().folds.contains_key(&id)) {
            assert!(!box_view(&id).unwrap().collapsed);
            assert!(!current_layout(&id).unwrap().collapsed);
            assert!(!store::load(&paths)?.base.boxes[0].layout.collapsed);
        }
        wait();
        // 安全：只读取隔离窗口的实际 DPI 和系统命中区域。
        let mut region = RECT::default();
        let dpi = unsafe {
            let _ = GetWindowRgnBox(hwnd, &mut region);
            GetDpiForWindow(hwnd)
        };
        let title = (36.0 * monitor::scale(dpi)).round() as i32;
        assert!(expanded > title);
        assert_eq!(height(), title);
        assert_eq!(region.bottom, title);
        // 安全：隔离窗口仍存活；已停止的定时器不能被再次移除。
        assert!(unsafe { KillTimer(Some(hwnd), FOLD_TIMER) }.is_err());
        assert!(store::load(&paths)?.base.boxes[0].layout.collapsed);

        // 临时展开不应保存，收回后立即恢复标题栏，迟到的定时消息无效。
        APP.with(|cell| {
            let mut cell = cell.borrow_mut();
            let app = cell.as_mut().unwrap();
            app.session.summon(&app.base);
        });
        refresh_layers();
        click();
        wait();
        assert!(!current_layout(&id).unwrap().collapsed);
        assert_eq!(height(), expanded);
        assert!(store::load(&paths)?.base.boxes[0].layout.collapsed);
        handle_command(Command::Dismiss);
        host.send(window, WM_TIMER, WPARAM(FOLD_TIMER), LPARAM(0));
        assert_eq!(height(), title);
        assert!(current_layout(&id).unwrap().collapsed);
        Ok(())
    }

    #[test]
    fn p02_host() {
        let root = tempdir().unwrap();
        let mut host = Host::start(root.path()).unwrap();

        // 两个盒窗各自记录收到的身份与消息。
        let seen: Rc<RefCell<Vec<(WindowId, u32)>>> = Rc::new(RefCell::new(Vec::new()));
        let dropped = Rc::new(Cell::new(0usize));

        let log_a = Rc::clone(&seen);
        let guard_a = DropCount(Rc::clone(&dropped));
        let a = host
            .create_box(
                WindowId(1),
                0,
                0,
                320,
                200,
                Box::new(move |id, msg, _w, _l| {
                    // 守卫随处理器一起释放，用来统计释放次数。
                    let _keep = &guard_a;
                    // 只记录探针消息：创建窗口与合成场景会带来系统消息，与本用例无关。
                    if msg == WM_PROBE {
                        log_a.borrow_mut().push((id, msg));
                    }
                    Some(LRESULT(0))
                }),
            )
            .unwrap();

        let log_b = Rc::clone(&seen);
        let guard_b = DropCount(Rc::clone(&dropped));
        let b = host
            .create_box(
                WindowId(2),
                400,
                0,
                320,
                200,
                Box::new(move |id, msg, _w, _l| {
                    let _keep = &guard_b;
                    if msg == WM_PROBE {
                        log_b.borrow_mut().push((id, msg));
                    }
                    Some(LRESULT(0))
                }),
            )
            .unwrap();
        assert_ne!(a, b);

        // 同一消息发给两扇窗，必须分发到各自的身份。
        host.send(WindowId(1), WM_PROBE, WPARAM(0), LPARAM(0));
        host.send(WindowId(2), WM_PROBE, WPARAM(0), LPARAM(0));
        assert_eq!(
            *seen.borrow(),
            vec![(WindowId(1), WM_PROBE), (WindowId(2), WM_PROBE)]
        );

        // 移除 A 之后，B 仍然能接收事件。
        assert!(host.destroy(WindowId(1)));
        seen.borrow_mut().clear();
        host.send(WindowId(2), WM_PROBE, WPARAM(0), LPARAM(0));
        assert_eq!(*seen.borrow(), vec![(WindowId(2), WM_PROBE)]);
        assert!(host.hwnd(WindowId(1)).is_none());

        // 重复销毁 A 不重复释放，处理器只被释放一次。
        assert!(!host.destroy(WindowId(1)));
        assert_eq!(dropped.get(), 1);

        // 控制窗仍是有效的消息入口。
        assert!(host.control().is_some());
        assert!(host.hwnd(CONTROL).is_some());

        // 通过控制窗请求退出，消息循环随即结束。
        host.send(CONTROL, WM_REQUEST_QUIT, WPARAM(0), LPARAM(0));
        assert_eq!(host.run().unwrap(), 0);
    }

    #[test]
    fn r14_panel_controls() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let h = panel::window().unwrap();
        // 安全：仅同步驱动本测试隔离窗口。
        let cmd = |n| unsafe { SendMessageW(h, WM_COMMAND, Some(WPARAM(n)), None) };
        for (id, r) in [(210, 0.), (211, 8.), (212, 18.), (213, 32.)] {
            cmd(id);
            assert_eq!(store::load(&paths)?.base.appearance.radius_dip, r);
        }
        cmd(103 | (1 << 16));
        cmd(197);
        let dims = || {
            let l = store::load(&paths).unwrap().base.boxes[0].layout.clone();
            (l.width, l.height)
        };
        let (w, h0) = dims();
        assert_eq!((w, h0), (304, 124));
        // 安全：验证可见按钮实际接收原生单击。
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::SendDlgItemMessageW(
                h,
                203,
                windows::Win32::UI::WindowsAndMessaging::BM_CLICK,
                WPARAM(0),
                LPARAM(0),
            );
        }
        assert_eq!(dims(), (w + 36, h0));
        cmd(205);
        assert_eq!(dims(), (w + 36, h0 + 36));
        cmd(202);
        cmd(204);
        assert_eq!(dims(), (w, h0));
        // 固定模式沿右边拖动一列，再通过面板减回原列数。
        let win = WindowId(1);
        // 安全：只查询测试盒窗的 DPI。
        let scale = monitor::scale(unsafe { GetDpiForWindow(host.hwnd(win).unwrap()) });
        for (msg, width) in [(WM_LBUTTONDOWN, w), (WM_LBUTTONUP, w + 36)] {
            let x = (width as f64 * scale).round() as isize - 3;
            host.send(win, msg, WPARAM(0), LPARAM((75 << 16) | x));
        }
        assert_eq!(dims(), (w + 36, h0));
        cmd(202);
        assert_eq!(dims(), (w, h0));
        // 安全：对当前 STA 中的浮层模拟编辑和实际按钮点击。
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::*;
            cmd(200);
            let popup = panel::popup::handle().unwrap();
            SetDlgItemTextW(popup, 226, w!("工具箱"))?;
            SendDlgItemMessageW(popup, 227, BM_CLICK, WPARAM(0), LPARAM(0));
            assert_eq!(store::load(&paths)?.base.boxes[0].name, "工具箱");
            for i in [221, 222, 223, 224, 220] {
                cmd(201);
                let popup = panel::popup::handle().unwrap();
                SendDlgItemMessageW(popup, i, BM_CLICK, WPARAM(0), LPARAM(0));
            }
            let b = store::load(&paths)?.base;
            assert!(b.boxes[0].layout.locked && b.boxes[0].hidden && b.boxes[0].hide_title);
            assert_eq!(b.boxes[0].filenames, Some(true));
            assert_eq!(b.boxes[0].layout.width, 16 + 8 * 56);
            // 重新显示后，右上角叉号只隐藏本盒，不应触发删除。
            let id = &b.boxes[0].id;
            panel::box_option(id, 220, None)?;
            let win = WindowId(1);
            let hwnd = host.hwnd(win).unwrap();
            let mut r = RECT::default();
            GetClientRect(hwnd, &mut r)?;
            let point = LPARAM(((15 << 16) | (r.right - 20)) as isize);
            host.send(win, WM_MOUSEMOVE, WPARAM(0), point);
            assert!(!box_view(id).unwrap().header_hot);
            host.send(win, WM_LBUTTONDOWN, WPARAM(1), point);
            host.send(win, WM_LBUTTONUP, WPARAM(0), point);
            assert!(!store::load(&paths)?.base.boxes[0].hidden);
            assert_eq!(dims().1, 16 + 2 * 58);
            panel::box_option(id, 223, None)?;
            host.send(win, WM_MOUSEMOVE, WPARAM(0), point);
            assert!(box_view(id).unwrap().header_hot);
            host.send(win, WM_MOUSELEAVE, WPARAM(0), point);
            assert!(!box_view(id).unwrap().header_hot);
            host.send(win, WM_LBUTTONDOWN, WPARAM(1), point);
            host.send(win, WM_LBUTTONUP, WPARAM(0), point);
            assert!(store::load(&paths)?.base.boxes[0].hidden);
        }
        Ok(())
    }

    #[test]
    fn r12_box_detail() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut b = Base::default();
        b.create_box("另一盒")?;
        store::save(&paths, &b)?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let h = panel::window().unwrap();
        // 安全：只给隔离面板发送选中与按钮点击消息。
        let command =
            |id| unsafe { SendMessageW(h, WM_COMMAND, Some(WPARAM(id)), Some(LPARAM(0))) };
        command(103 | (1 << 16));
        let shown = |id| unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(h), id)
                .is_ok_and(|w| IsWindowVisible(w).as_bool())
        };
        assert!(shown(190) && shown(191) && !shown(130));
        command(197);
        command(192);
        command(198);
        let saved = store::load(&paths)?.base;
        let json = serde_json::to_value(&saved)?;
        assert_eq!(json["boxes"][0]["icon_dip"], 56);
        assert_eq!(json["boxes"][0]["classic"], true);
        assert_eq!(json["boxes"][0]["fixed_grid"], true);
        assert_eq!(saved.boxes[1], b.boxes[1]);
        assert_eq!(saved.appearance, b.appearance);
        command(171);
        assert!(shown(130) && !shown(191));
        Ok(())
    }

    #[test]
    fn polish_plugin_tabs() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let host = Host::launch(&Paths::sandbox(root.path())?)?;
        host.show_panel()?;
        let h = panel::window().unwrap();
        // 安全：仅操作隔离面板的原生子控件，消息同步完成。
        unsafe {
            let click = |id| {
                SendDlgItemMessageW(h, id, BM_CLICK, WPARAM(0), LPARAM(0));
            };
            let shown = |id| GetDlgItem(Some(h), id).is_ok_and(|b| IsWindowVisible(b).as_bool());
            click(230);
            click(235);
            assert!(shown(236) && !shown(231) && !shown(232));
            click(236);
            assert!(shown(231) && shown(232) && !shown(236));
            click(232);
            click(235);
            assert!(!shown(231) && shown(232));
            let mut r = RECT::default();
            GetWindowRect(GetDlgItem(Some(h), 232)?, &mut r)?;
            click(234);
            let mut first = RECT::default();
            GetWindowRect(GetDlgItem(Some(h), 231)?, &mut first)?;
            assert_eq!(r.top, first.top);
            click(235);
            click(232);
            assert!(shown(236) && !shown(232));
        }
        Ok(())
    }

    #[test]
    fn layout_history_native() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let original = store::load(&paths)?.base;
        let mut rect = RECT::default();
        // 安全：测试线程只对自己的沙盒盒窗发送同步移动消息。
        unsafe {
            GetWindowRect(hwnd, &mut rect)?;
            host.send(WindowId(1), WM_MOVING, WPARAM(0), LPARAM(0));
            SetWindowPos(
                hwnd,
                None,
                rect.left + 48,
                rect.top + 32,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
            )?;
            host.send(WindowId(1), WM_EXITSIZEMOVE, WPARAM(0), LPARAM(0));
        }
        assert_ne!(
            store::load(&paths)?.base.boxes[0].layout,
            original.boxes[0].layout
        );
        handle_command(Command::NewBox);
        let history = crate::db::history::list(&paths)?;
        assert_eq!(history.len(), 2);
        handle_command(Command::LayoutHistory(history[0].0));
        assert_eq!(APP.with_borrow(|s| s.as_ref().unwrap().boxes.len()), 1);
        drop(host);
        let host = Host::launch(&paths)?;
        handle_command(Command::LayoutHistory(history[1].0));
        assert_eq!(store::load(&paths)?.base, original);
        let mut after = RECT::default();
        // 安全：重新启动后使用新宿主的窗口句柄。
        unsafe {
            GetWindowRect(host.hwnd(WindowId(1)).unwrap(), &mut after)?;
        }
        assert_eq!(rect, after);
        Ok(())
    }

    #[test]
    fn global_layout_lock_native() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        let h = host.hwnd(WindowId(1)).unwrap();
        // 安全：面板与组件均属于本测试线程，移动消息只同步使用栈上矩形。
        unsafe {
            let click = |id| SendDlgItemMessageW(panel, id, BM_CLICK, WPARAM(0), LPARAM(0));
            click(171);
            click(237);
            let saved = store::load(&paths)?.base;
            assert_eq!(serde_json::to_value(&saved)?["layout_locked"], true);
            let id = &saved.boxes[0].id;
            assert!(!saved.boxes[0].layout.locked);
            assert!(box_view(id).unwrap().locked);
            assert!(SizeDrag::begin(h, id, LPARAM(0), false).is_none());
            let mut r = RECT {
                left: 1,
                top: 1,
                right: 201,
                bottom: 101,
            };
            let before = r;
            SendMessageW(h, WM_MOVING, None, Some(LPARAM((&raw mut r) as isize)));
            assert_eq!(r, before);
            assert_eq!(alignment::visible_count(), 0);
            click(230);
            click(231);
            click(232);
            let widgets: Vec<_> = panel::widgets::handles().collect();
            assert_eq!(widgets.len(), 2);
            for &widget in &widgets {
                assert_eq!(
                    SendMessageW(widget, WM_NCHITTEST, None, None).0,
                    HTCLIENT as isize
                );
            }
            click(171);
            // 模拟托盘命令解锁，设置页也应同步取消勾选。
            assert_eq!(
                SendDlgItemMessageW(panel, 237, BM_GETCHECK, WPARAM(0), LPARAM(0)).0,
                1
            );
            handle_command(Command::ToggleLayoutLock);
            assert_eq!(
                SendDlgItemMessageW(panel, 237, BM_GETCHECK, WPARAM(0), LPARAM(0)).0,
                0
            );
            assert!(!store::load(&paths)?.base.layout_locked);
            assert!(!box_view(id).unwrap().locked);
            for widget in widgets {
                assert_eq!(
                    SendMessageW(widget, WM_NCHITTEST, None, None).0,
                    HTCAPTION as isize
                );
            }
        }
        Ok(())
    }

    #[test]
    fn polish_drag_alignment() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        // 安全：只模拟本 STA 的移动消息，矩形只在同步调用期间可写。
        unsafe {
            let panel = panel::window().unwrap();
            SendDlgItemMessageW(panel, 230, BM_CLICK, WPARAM(0), LPARAM(0));
            SendDlgItemMessageW(panel, 231, BM_CLICK, WPARAM(0), LPARAM(0));
            let r = panel::widgets::occupied()[0];
            let gap = (GetDpiForWindow(hwnd) as f32 / 96. * 8.).round() as i32;
            let mut proposed = RECT {
                left: r.left + 3,
                top: r.bottom + gap - 2,
                right: r.left + 203,
                bottom: r.bottom + gap + 98,
            };
            SendMessageW(
                hwnd,
                WM_MOVING,
                None,
                Some(LPARAM((&raw mut proposed) as isize)),
            );
            assert_eq!(alignment::visible_count(), 2);
            assert_eq!((proposed.left, proposed.top), (r.left, r.bottom + gap));
            assert!(alignment::label_visible());
            SendMessageW(hwnd, WM_CANCELMODE, None, None);
            assert_eq!(alignment::visible_count(), 0);
            assert!(KillTimer(Some(hwnd), alignment::GUIDE_TIMER).is_err());
            assert!(!alignment::label_visible());
            SendMessageW(
                hwnd,
                WM_MOVING,
                None,
                Some(LPARAM((&raw mut proposed) as isize)),
            );
            assert!(alignment::label_visible());
            assert_eq!(
                (
                    proposed.right - proposed.left,
                    proposed.bottom - proposed.top
                ),
                (200, 100)
            );
            SendMessageW(hwnd, WM_EXITSIZEMOVE, None, None);
            assert_eq!(alignment::visible_count(), 0);
            assert!(KillTimer(Some(hwnd), alignment::GUIDE_TIMER).is_err());
            assert!(!alignment::label_visible());
        }
        Ok(())
    }

    #[test]
    fn polish_center_guides_across_windows() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let host = Host::launch(&Paths::sandbox(root.path())?)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        let h = host.hwnd(WindowId(1)).unwrap();
        // 安全：在本 STA 创建样例盒与两个插件，移动消息只同步借用栈上的矩形。
        unsafe {
            SendMessageW(panel, WM_COMMAND, Some(WPARAM(176)), None);
            let other = host.hwnd(WindowId(2)).unwrap();
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(other, SW_SHOWNOACTIVATE);
            for id in [230, 231, 232] {
                SendDlgItemMessageW(panel, id, BM_CLICK, WPARAM(0), LPARAM(0));
            }
            assert_eq!(panel::widgets::handles().count(), 2);
            for target in std::iter::once(other).chain(panel::widgets::handles()) {
                let mut t = RECT::default();
                GetWindowRect(target, &mut t)?;
                let x = t.left + (t.right - t.left) / 2;
                let y = t.top + (t.bottom - t.top) / 2;
                let mut r = RECT {
                    left: x - 60,
                    right: x + 62,
                    top: y - 40,
                    bottom: y + 38,
                };
                SendMessageW(h, WM_MOVING, None, Some(LPARAM((&raw mut r) as isize)));
                assert_eq!(
                    (r.left, r.top, r.right, r.bottom),
                    (x - 61, y - 39, x + 61, y + 39)
                );
                assert_eq!(alignment::visible_count(), 2);
                SendMessageW(h, WM_CANCELMODE, None, None);
                assert_eq!(alignment::visible_count(), 0);
            }
            SendMessageW(h, WM_EXITSIZEMOVE, None, None);
        }
        Ok(())
    }

    #[test]
    fn polish_widget_proportions() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：在本线程原生面板启用两个组件，验证参考图的宽高比例。
        for id in [230, 231, 232] {
            unsafe {
                SendDlgItemMessageW(panel, id, BM_CLICK, WPARAM(0), LPARAM(0));
            }
        }
        let r = panel::widgets::occupied();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].width(), r[1].width());
        for (rect, ratio) in r.iter().zip([1.96, 1.4]) {
            assert!((rect.width() as f32 / rect.height() as f32 - ratio).abs() < 0.04);
        }
        Ok(())
    }

    #[test]
    fn polish_exact_fit_and_full_desktop() -> Result<()> {
        // 工作区刚好容纳一盒时允许贴边，第二盒绝不能挤到第一盒上。
        let screens = monitor::enumerate();
        let m = screens.iter().find(|s| s.primary).unwrap();
        let mut base = Base::default();
        base.boxes.clear();
        let id = base.create_box("占满")?;
        let layout = &mut base.box_mut(&id).unwrap().layout;
        layout.width = (m.work.width() as f64 / monitor::scale(m.dpi)).floor() as i32;
        layout.height = (m.work.height() as f64 / monitor::scale(m.dpi)).floor() as i32;
        place_new_box(&mut base, &id)?;
        if screens.len() == 1 {
            let next = base.create_box("无空位")?;
            assert!(place_new_box(&mut base, &next).is_err());
        }
        Ok(())
    }

    #[test]
    fn polish_resident_rejects_implicit_raise() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        // 撤销置顶同样可能把普通窗口提升到应用前。层级管理器自行跳过此消息。
        let mut pos = WINDOWPOS {
            hwndInsertAfter: HWND_NOTOPMOST,
            ..Default::default()
        };
        // 安全：测试结构在本次同步调用期间独占且可写。
        unsafe { keep_on_desktop(LPARAM((&raw mut pos) as isize)) };
        assert!(pos.flags.contains(SWP_NOZORDER | SWP_NOACTIVATE));
    }

    #[test]
    fn polish_resident_stays_below_panel() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        // 安全：仅向本次隔离宿主发出普通置前请求，再沿实际 Z 序查找控制面板。
        unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )?;
            let mut cursor = hwnd;
            while let Ok(prev) = GetWindow(cursor, GW_HWNDPREV) {
                if prev == panel {
                    return Ok(());
                }
                cursor = prev;
            }
        }
        bail!("常驻盒盖住了普通窗口")
    }

    #[test]
    fn disk_entry() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：只同步操作本线程测试窗口。
        unsafe {
            let click = |h, id| -> Result<()> {
                let b = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(b).as_bool());
                SendMessageW(b, BM_CLICK, None, None);
                Ok(())
            };
            click(panel, 230)?;
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((608 << 16) | 4)), None);
            let mut bounds = windows::Win32::Foundation::RECT::default();
            GetWindowRect(panel, &mut bounds)?;
            for id in [285, 281, 282, 283, 284] {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(GetDlgItem(Some(panel), id)?, &mut r)?;
                assert!(r.top >= bounds.top && r.bottom <= bounds.bottom);
                click(panel, id)?;
            }

            let widget = panel::widgets::slots()[9].context("磁盘监控未启用")?;
            use panel::widgets::disk::snapshot;
            let old = snapshot().context("未启动采样")?;
            SendMessageW(
                widget,
                WM_POWERBROADCAST,
                Some(WPARAM(PBT_APMRESUMEAUTOMATIC as usize)),
                None,
            );
            let fresh = snapshot().context("未恢复采样")?;
            assert!(!std::sync::Arc::ptr_eq(&old, &fresh));
            for _ in 0..100 {
                if fresh.lock().unwrap().is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert!(fresh.lock().unwrap().is_some());
            SendMessageW(widget, WM_TIMER, Some(WPARAM(1)), None);
            let conn = crate::db::Database::reader(&paths)?;
            let saved: String = conn.query_row(
                "SELECT value FROM settings WHERE key='plugin_disk_style'",
                [],
                |row| row.get(0),
            )?;
            let style: serde_json::Value = serde_json::from_str(&saved)?;
            for key in ["size", "theme", "opacity", "corner"] {
                assert_eq!(style[key], 1);
            }
            drop(conn);
            click(panel, 285)?;
            assert!(panel::widgets::slots()[9].is_none());
            assert!(snapshot().is_none());
        }
        Ok(())
    }
    #[test]
    fn battery_entry() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：只同步操作本线程测试窗口。
        unsafe {
            let click = |h, id| -> Result<()> {
                let b = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(b).as_bool());
                SendMessageW(b, BM_CLICK, None, None);
                Ok(())
            };
            click(panel, 230)?;
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((608 << 16) | 4)), None);
            let mut bounds = windows::Win32::Foundation::RECT::default();
            GetWindowRect(panel, &mut bounds)?;
            for id in [280, 276, 277, 278, 279] {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(GetDlgItem(Some(panel), id)?, &mut r)?;
                assert!(r.top >= bounds.top && r.bottom <= bounds.bottom);
                click(panel, id)?;
            }

            let widget = panel::widgets::slots()[8].context("电池监控未启用")?;
            // 模拟恢复与电源切换，确保每次通知都实际触发系统查询。
            use panel::widgets::READS;
            for event in [PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMPOWERSTATUSCHANGE] {
                let before = READS.get();
                SendMessageW(widget, WM_POWERBROADCAST, Some(WPARAM(event as usize)), None);
                assert_eq!(READS.get(), before + 1);
            }
            let before = READS.get();
            SendMessageW(widget, WM_TIMER, Some(WPARAM(1)), None);
            assert_eq!(READS.get(), before + 1);
            let conn = crate::db::Database::reader(&paths)?;
            let saved: String = conn.query_row(
                "SELECT value FROM settings WHERE key='plugin_battery_style'",
                [],
                |row| row.get(0),
            )?;
            let style: serde_json::Value = serde_json::from_str(&saved)?;
            for key in ["size", "theme", "opacity", "corner"] {
                assert_eq!(style[key], 1);
            }
            drop(conn);
            click(panel, 280)?;
            assert!(panel::widgets::slots()[8].is_none());
        }
        Ok(())
    }
    #[test]
    fn network_entry() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：只同步操作本线程测试窗口。
        unsafe {
            let click = |h, id| -> Result<()> {
                let b = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(b).as_bool());
                SendMessageW(b, BM_CLICK, None, None);
                Ok(())
            };
            click(panel, 230)?;
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((532 << 16) | 4)), None);
            let mut bounds = windows::Win32::Foundation::RECT::default();
            GetWindowRect(panel, &mut bounds)?;
            for id in [275, 271, 272, 273, 274] {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(GetDlgItem(Some(panel), id)?, &mut r)?;
                assert!(r.top >= bounds.top && r.bottom <= bounds.bottom);
                click(panel, id)?;
            }

            let h = panel::widgets::slots()[7].context("网速监控未启用")?;
            SendMessageW(h, WM_TIMER, Some(WPARAM(1)), None);
            let conn = crate::db::Database::reader(&paths)?;
            let saved: String = conn.query_row(
                "SELECT value FROM settings WHERE key='plugin_network_style'",
                [],
                |row| row.get(0),
            )?;
            let style: serde_json::Value = serde_json::from_str(&saved)?;
            for key in ["size", "theme", "opacity", "corner"] {
                assert_eq!(style[key], 1);
            }
            drop(conn);
            click(panel, 275)?;
            assert!(panel::widgets::slots()[7].is_none());
        }
        Ok(())
    }
    // 天气插件入口和独立设置均使用隔离库，换线程模拟重启。
    #[test]
    fn weather_restart() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        fn tap(h: HWND, x: i32, y: i32) {
            // 安全：测试仅向本线程创建的插件窗口同步发送客户区点击。
            unsafe {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(h, &mut r).unwrap();
                let scale = |v: i32| v * (r.right - r.left) / 320;
                SendMessageW(
                    h,
                    WM_LBUTTONUP,
                    None,
                    Some(LPARAM(((scale(y) << 16) | scale(x)) as isize)),
                );
            }
        }
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：只同步操作本线程测试窗口。
        unsafe {
            let click = |h, id| -> Result<()> {
                let b = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(b).as_bool());
                SendMessageW(b, BM_CLICK, None, None);
                Ok(())
            };
            click(panel, 230)?;
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((456 << 16) | 4)), None);
            let mut bounds = windows::Win32::Foundation::RECT::default();
            GetWindowRect(panel, &mut bounds)?;
            for id in [270, 266, 267, 268, 269] {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(GetDlgItem(Some(panel), id)?, &mut r)?;
                assert!(r.top >= bounds.top && r.bottom <= bounds.bottom);
                click(panel, id)?;
            }

            let h = panel::widgets::handles().next().context("天气")?;
            use panel::widgets::{mock_weather, weather_lines};
            assert_eq!(weather_lines()[1], "请先选城");
            tap(h, 230, 190);
            assert_eq!(weather_lines()[4], "请先选城");
            tap(h, 90, 190);
            assert!(weather_lines()[0].contains("北京"));
            assert!(weather_lines()[4].contains("离线"));
            for ok in [false, true, false] {
                mock_weather(ok);
                tap(h, 230, 190);
                assert_eq!(weather_lines()[4].split_whitespace().next(), Some("刷新中"));
                SendMessageW(h, WM_TIMER, Some(WPARAM(1)), None);
                if !ok {
                    assert!(weather_lines()[4].contains("刷新失败"));
                }
            }
            assert!(weather_lines()[1].contains("22.5"));
            assert!(weather_lines()[3].contains("雨"));
        }
        drop(host);
        std::thread::spawn(move || -> Result<()> {
            let _host = Host::launch(&paths)?;
            let h = panel::widgets::slots()[6].unwrap();
            let lines = panel::widgets::weather_lines();
            assert!(
                lines[0].contains("北京") && lines[1].contains("22.5") && lines[4].contains("缓存")
            );
            tap(h, 90, 190);
            assert!(panel::widgets::weather_lines()[0].contains("上海"));
            assert_eq!(panel::widgets::weather_lines()[1], "暂无数据");

            let json: String = crate::db::Database::reader(&paths)?.query_row(
                "SELECT value FROM settings WHERE key='plugin_weather_style'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json)?,
                serde_json::json!({"size":1,"theme":1,"opacity":1,"corner":1})
            );
            Ok(())
        })
        .join()
        .unwrap()
    }

    // 番茄钟插件入口和独立设置均使用隔离库，换线程模拟重启。
    #[test]
    fn pomodoro_restart() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        fn tap(h: HWND, x: i32, y: i32) {
            // 安全：测试仅向本线程创建的插件窗口同步发送客户区点击。
            unsafe {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(h, &mut r).unwrap();
                let scale = |v: i32| v * (r.right - r.left) / 320;
                SendMessageW(
                    h,
                    WM_LBUTTONUP,
                    None,
                    Some(LPARAM(((scale(y) << 16) | scale(x)) as isize)),
                );
            }
        }
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：只同步操作本线程测试窗口。
        unsafe {
            let click = |h, id| -> Result<()> {
                let b = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(b).as_bool());
                SendMessageW(b, BM_CLICK, None, None);
                Ok(())
            };
            click(panel, 230)?;
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((380 << 16) | 4)), None);
            let mut bounds = windows::Win32::Foundation::RECT::default();
            GetWindowRect(panel, &mut bounds)?;
            for id in [265, 261, 262, 263, 264] {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(GetDlgItem(Some(panel), id)?, &mut r)?;
                assert!(r.top >= bounds.top && r.bottom <= bounds.bottom);
                click(panel, id)?;
            }

            let h = panel::widgets::handles().next().context("未启用番茄钟")?;
            assert_eq!(panel::widgets::pomodoro_action(), "开始专注");
            tap(h, 90, 190);
            assert_eq!(panel::widgets::pomodoro_action(), "暂停");
            tap(h, 90, 190);
            assert_eq!(panel::widgets::pomodoro_action(), "继续");
            tap(h, 90, 190);
            panel::widgets::expire_pomodoro();
            SendMessageW(h, WM_TIMER, Some(WPARAM(1)), None);
            assert_eq!(panel::widgets::pomodoro_action(), "开始休息");
            tap(h, 90, 190);
            panel::widgets::expire_pomodoro();
            SendMessageW(h, WM_TIMER, Some(WPARAM(1)), None);
            assert_eq!(panel::widgets::pomodoro_action(), "开始专注");
            tap(h, 90, 190);
            tap(h, 220, 190);
            assert_eq!(panel::widgets::pomodoro_action(), "开始专注");
            // 存档后停用，再通过场景恢复番茄钟与样式。
            panel::scene(0, true)?;
            click(panel, 265)?;
            assert!(panel::widgets::slots()[5].is_none());
            click(panel, 261)?;
            panel::scene(0, false)?;
            tap(panel::widgets::slots()[5].unwrap(), 90, 190);
            assert_eq!(panel::widgets::pomodoro_action(), "暂停");
        }
        drop(host);
        std::thread::spawn(move || -> Result<()> {
            let _host = Host::launch(&paths)?;
            assert!(panel::widgets::slots()[5].is_some());
            assert_eq!(panel::widgets::pomodoro_action(), "开始专注");
            let json: String = crate::db::Database::reader(&paths)?.query_row(
                "SELECT value FROM settings WHERE key='plugin_pomodoro_style'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json)?,
                serde_json::json!({"size":1,"theme":1,"opacity":1,"corner":1})
            );
            Ok(())
        })
        .join()
        .unwrap()
    }

    // 日历插件入口和独立设置均使用隔离库，换线程模拟重启。
    #[test]
    fn calendar_restart() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        fn tap(h: HWND, x: i32, y: i32) {
            // 安全：测试仅向本线程创建的插件窗口同步发送客户区点击。
            unsafe {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(h, &mut r).unwrap();
                let scale = |v: i32| v * (r.right - r.left) / 320;
                SendMessageW(
                    h,
                    WM_LBUTTONUP,
                    None,
                    Some(LPARAM(((scale(y) << 16) | scale(x)) as isize)),
                );
            }
        }
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        // 测试日历场景与重启时归档空样例盒，避免与 400×430 的大日历争用小屏空间。
        let mut base = Base::default();
        base.boxes[0].archived = true;
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：只同步操作本线程测试窗口。
        unsafe {
            let click = |h, id| -> Result<()> {
                let b = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(b).as_bool());
                SendMessageW(b, BM_CLICK, None, None);
                Ok(())
            };
            click(panel, 230)?;
            // 天气加入后原卡片不再位于页尾，滚动到目标行。
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((304 << 16) | 4)), None);
            let mut bounds = windows::Win32::Foundation::RECT::default();
            GetWindowRect(panel, &mut bounds)?;
            for id in [260, 256, 257, 258, 259] {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(GetDlgItem(Some(panel), id)?, &mut r)?;
                assert!(r.top >= bounds.top && r.bottom <= bounds.bottom);
                click(panel, id)?;
            }

            let h = panel::widgets::handles().next().context("未启用日历")?;
            tap(h, 280, 320);
            tap(h, 160, 320);
            // 存档后停用，再通过场景恢复日历与样式。
            panel::scene(0, true)?;
            click(panel, 260)?;
            assert!(panel::widgets::slots()[4].is_none());
            click(panel, 256)?;
            panel::scene(0, false)?;
            assert!(panel::widgets::slots()[4].is_some());
        }
        drop(host);
        std::thread::spawn(move || -> Result<()> {
            let _host = Host::launch(&paths)?;
            assert!(panel::widgets::handles().next().is_some());
            let json: String = crate::db::Database::reader(&paths)?.query_row(
                "SELECT value FROM settings WHERE key='plugin_calendar_style'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json)?,
                serde_json::json!({"size":1,"theme":1,"opacity":1,"corner":1})
            );
            Ok(())
        })
        .join()
        .unwrap()
    }

    // 真实插件按钮、编辑器和复选区均使用隔离库，换线程模拟重启。
    #[test]
    fn todo_restart() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        fn tap(h: HWND, x: i32, y: i32) {
            // 安全：测试仅向本线程创建的插件窗口同步发送客户区点击。
            unsafe {
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(h, &mut r).unwrap();
                let scale = |v: i32| v * (r.right - r.left) / 320;
                SendMessageW(
                    h,
                    WM_LBUTTONUP,
                    None,
                    Some(LPARAM(((scale(y) << 16) | scale(x)) as isize)),
                );
            }
        }
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：只同步操作本线程测试窗口。
        unsafe {
            let click = |h, id| -> Result<()> {
                let b = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(b).as_bool());
                SendMessageW(b, BM_CLICK, None, None);
                Ok(())
            };
            click(panel, 230)?;
            // 天气加入后原卡片不再位于页尾，滚动到目标行。
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((228 << 16) | 4)), None);
            for id in [239, 252, 253, 254, 255] {
                click(panel, id)?;
            }
            let h = panel::widgets::handles().next().context("未启用待办")?;
            tap(h, 45, 205);
            let d = GetWindow(h, GW_ENABLEDPOPUP).context("获取编辑器")?;
            anyhow::ensure!(d != h, "待办编辑器未打开");
            SetDlgItemTextW(d, 311, windows::core::w!("报告")).context("填写事项")?;
            SetDlgItemTextW(d, 312, windows::core::w!("2024-02-29")).context("填写日期")?;
            click(d, 1)?;
            tap(h, 28, 63);
        }
        drop(host);
        std::thread::spawn(move || -> Result<()> {
            let _host = Host::launch(&paths)?;
            let json: String = crate::db::Database::reader(&paths)?.query_row(
                "SELECT value FROM settings WHERE key='plugin_todo_items'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json)?,
                serde_json::json!([{"title":"报告","due":"2024-02-29","done":true}])
            );
            let h = panel::widgets::slots()[3].context("重启后未恢复待办")?;
            tap(h, 100, 63);
            // 安全：同步读取隔离窗口的两个编辑框，关闭后验证反向勾选。
            unsafe {
                let d = GetWindow(h, GW_ENABLEDPOPUP)?;
                for (id, expected) in [(311, "报告"), (312, "2024-02-29")] {
                    let mut buf = [0; 32];
                    let n = GetWindowTextW(GetDlgItem(Some(d), id)?, &mut buf);
                    assert_eq!(String::from_utf16(&buf[..n as usize])?, expected);
                }
                SendMessageW(d, WM_CLOSE, None, None);
            }
            tap(h, 28, 63);
            let raw: String = crate::db::Database::reader(&paths)?.query_row(
                "SELECT value FROM settings WHERE key='plugin_todo_items'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&raw)?[0]["done"],
                false
            );
            Ok(())
        })
        .join()
        .unwrap()
    }

    // 通过插件中心启用，在桌面编辑多行内容，退出后用同一隔离库重新打开。
    #[test]
    fn sticky_note_restart() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        let open = || -> Result<HWND> {
            let note = panel::widgets::handles().next().context("未启用便签")?;
            // 安全：仅向本线程的隔离便签发送点击消息。
            unsafe {
                SendMessageW(note, WM_LBUTTONUP, None, Some(LPARAM(100 << 16)));
                Ok(GetDlgItem(Some(GetWindow(note, GW_ENABLEDPOPUP)?), 301)?)
            }
        };
        let sample = windows::core::w!("明天 & 今天\r\n第二行 📝");
        // 安全：控件与字符串在同步调用期间有效。
        unsafe {
            SendMessageW(GetDlgItem(Some(panel), 230)?, BM_CLICK, None, None);
            // 定位第三张便签卡片，后续新增插件不影响其可见位置。
            SendMessageW(panel, WM_VSCROLL, Some(WPARAM((152 << 16) | 4)), None);
            let mut bounds = windows::Win32::Foundation::RECT::default();
            GetWindowRect(panel, &mut bounds)?;
            for id in [238, 248, 249, 250, 251] {
                let button = GetDlgItem(Some(panel), id)?;
                let mut r = windows::Win32::Foundation::RECT::default();
                GetWindowRect(button, &mut r)?;
                assert!(
                    IsWindowVisible(button).as_bool()
                        && r.top >= bounds.top
                        && r.bottom <= bounds.bottom
                );
                SendMessageW(GetDlgItem(Some(panel), id)?, BM_CLICK, None, None);
            }
            let editor = open()?;
            SendMessageW(editor, WM_CHAR, Some(WPARAM(65)), None);
            // 等待系统实际投递防抖消息，在编辑框仍打开时核对数据库。
            let dialog = GetParent(editor)?;
            let mut msg = MSG::default();
            let start = std::time::Instant::now();
            while !PeekMessageW(&mut msg, Some(dialog), WM_TIMER, WM_TIMER, PM_REMOVE).as_bool() {
                assert!(start.elapsed().as_secs() < 3);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            DispatchMessageW(&msg);
            let saved: String = crate::db::Database::reader(&paths)?.query_row(
                "SELECT value FROM settings WHERE key='plugin_note_text'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(saved, "A");
            SendMessageW(
                editor,
                windows::Win32::UI::Controls::EM_SETSEL,
                Some(WPARAM(0)),
                Some(LPARAM(-1)),
            );
            SendMessageW(
                editor,
                windows::Win32::UI::Controls::EM_REPLACESEL,
                None,
                Some(LPARAM(sample.0 as isize)),
            );
        }
        drop(host);
        std::thread::spawn(move || -> Result<()> {
            let _host = Host::launch(&paths)?;
            let mut buf = [0; 128];
            // 安全：缓冲区仅用于同步读取本线程编辑框。
            let n = unsafe { GetWindowTextW(open()?, &mut buf) };
            assert_eq!(
                String::from_utf16_lossy(&buf[..n as usize]),
                "明天 & 今天\r\n第二行 📝"
            );
            Ok(())
        })
        .join()
        .unwrap()
    }

    #[test]
    fn polish_plugin_center() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        // 在宿主写入完成后短暂查询，避免额外连接锁住隔离目录的数据库文件。
        let count = |paths: &Paths, enabled: bool| -> Result<i32> {
            let conn = rusqlite::Connection::open(paths.database()?)?;
            Ok(conn.query_row(
                "SELECT count(*) FROM settings WHERE key IN ('plugin_clock','plugin_meter') AND value=?",
                [enabled], |r| r.get(0),
            )?)
        };
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let hwnd = panel::window().unwrap();
        // 安全：只点击此 STA 拥有的原生按钮，核对切页、启停和配置。
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::*;
            // 未启用时先改时钟外观，启用后单独切换监控的全部尺寸。
            for id in [230, 241, 242, 243, 231, 232, 244, 244, 244, 244] {
                let button = GetDlgItem(Some(hwnd), id)?;
                assert!(IsWindowVisible(button).as_bool());
                SendMessageW(button, BM_CLICK, None, None);
                if id == 243 {
                    assert!(panel::widgets::occupied().is_empty());
                    // 安全：向隔离面板同步请求背景，仅读取测试位图并在释放前恢复 DC。
                    use windows::Win32::Graphics::Gdi::*;
                    let mut r = windows::Win32::Foundation::RECT::default();
                    GetClientRect(hwnd, &mut r)?;
                    let dc = CreateCompatibleDC(None);
                    let bitmap = CreateBitmap(r.right, r.bottom, 1, 32, None);
                    let old = SelectObject(dc, bitmap.into());
                    SendMessageW(hwnd, WM_ERASEBKGND, Some(WPARAM(dc.0 as usize)), None);
                    // 两张卡片的预览中心都应区别于卡片底色。
                    let samples = [118, 194].map(|y| {
                        let mut pos = windows::Win32::Foundation::RECT {
                            left: 168,
                            top: y,
                            right: 129,
                            bottom: y,
                        };
                        let _ = MapDialogRect(hwnd, &mut pos);
                        (
                            GetPixel(dc, pos.left, pos.top),
                            GetPixel(dc, pos.right, pos.bottom),
                        )
                    });
                    SelectObject(dc, old);
                    let _ = DeleteObject(bitmap.into());
                    let _ = DeleteDC(dc);
                    for (preview, card) in samples {
                        assert_ne!(preview, card);
                    }
                }
            }
            assert_eq!(count(&paths, true)?, 2);
            let sizes = panel::widgets::occupied();
            assert!(sizes[1].width() > sizes[0].width());
            // 使用相同隔离目录重启，检查实际窗口恢复和桌面避让。
            drop(host);
            assert!(panel::widgets::occupied().is_empty());
        }
        // 原 STA 的调度队列异步退出，以新线程模拟下一次进程启动，只传入路径。
        std::thread::spawn(move || -> Result<()> {
            use windows::Win32::UI::WindowsAndMessaging::*;
            // 安全：仅向重启后本线程创建的面板发送同步消息。
            unsafe {
                let restarted = Host::launch(&paths)?;
                let rects = panel::widgets::occupied();
                assert_eq!(rects.len(), 2);
                assert!(rects[1].width() > rects[0].width());
                assert_eq!(rects[0].overlap(&rects[1]), 0);
                restarted.show_panel()?;
                let hwnd = panel::window().unwrap();
                SendDlgItemMessageW(hwnd, 230, BM_CLICK, WPARAM(0), LPARAM(0));
                SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(176)), Some(LPARAM(0)));
                let base = store::load(&paths)?.base;
                assert_eq!(base.boxes.len(), 2);
                for b in &base.boxes {
                    let bounds = box_bounds(&b.layout).unwrap().0;
                    assert!(rects.iter().all(|r| r.overlap(&bounds) == 0));
                }
                SendDlgItemMessageW(hwnd, 230, BM_CLICK, WPARAM(0), LPARAM(0));
                for (id, expected) in [
                    (241, "浅色"),
                    (242, "40%"),
                    (243, "32"),
                    (244, "大"),
                    (245, "跟随"),
                ] {
                    let mut text = [0u16; 64];
                    let n = GetWindowTextW(GetDlgItem(Some(hwnd), id)?, &mut text);
                    assert!(String::from_utf16_lossy(&text[..n as usize]).ends_with(expected));
                }
                // 我的插件筛选后仅监控保留设置按钮。
                for id in [235, 231] {
                    SendDlgItemMessageW(hwnd, id, BM_CLICK, WPARAM(0), LPARAM(0));
                }
                assert!(!IsWindowVisible(GetDlgItem(Some(hwnd), 240)?).as_bool());
                assert!(IsWindowVisible(GetDlgItem(Some(hwnd), 244)?).as_bool());
                SendDlgItemMessageW(hwnd, 232, BM_CLICK, WPARAM(0), LPARAM(0));
                assert_eq!(count(&paths, false)?, 2);
            }
            Ok(())
        })
        .join()
        .unwrap()?;
        Ok(())
    }

    #[test]
    fn polish_new_boxes_do_not_overlap() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let panel = panel::window().unwrap();
        // 安全：仅对当前测试 STA 的控制面板发送新建命令。
        unsafe {
            SendMessageW(panel, WM_COMMAND, Some(WPARAM(176)), Some(LPARAM(0)));
        }
        let b = store::load(&paths)?.base;
        assert_eq!(b.boxes.len(), 2);
        let first = box_bounds(&b.boxes[0].layout).unwrap().0;
        let second = box_bounds(&b.boxes[1].layout).unwrap().0;
        assert_eq!(first.overlap(&second), 0);
        Ok(())
    }

    #[test]
    fn desktop_scene_native() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let h = panel::window().unwrap();
        // 安全：仅向当前线程的沙盒设置窗发送按钮命令。
        let click = |id| unsafe { SendMessageW(h, WM_COMMAND, Some(WPARAM(id)), Some(LPARAM(0))) };
        click(231);
        click(240);
        click(242);
        click(160);
        let original = store::load(&paths)?.base;
        click(231);
        click(240);
        click(242);
        APP.with_borrow_mut(|s| {
            let b = &mut s.as_mut().unwrap().base;
            b.appearance.opacity = 17;
            b.appearance.border_opacity = 11;
            b.appearance.tile_opacity = 23;
            b.resident = false;
            b.boxes[0].hidden = true;
        });
        click(161);
        click(163);
        let restored = store::load(&paths)?.base;
        assert_eq!(restored.appearance, original.appearance);
        assert_eq!(restored.resident, original.resident);
        assert_eq!(restored.boxes, original.boxes);
        assert_eq!(panel::widgets::handles().count(), 1);
        drop(host);
        // 每次启动使用独立窗口线程，复用沙盒数据库。
        let dir = root.path().to_owned();
        std::thread::spawn(move || -> Result<()> {
            let paths = Paths::sandbox(&dir)?;
            // 重启后不打开设置，经控制窗派发场景快捷键。
            let host = Host::launch(&paths)?;
            let press = |slot| {
                let id = APP.with_borrow(|s| {
                    s.as_ref()
                        .unwrap()
                        .hotkeys
                        .id(HotkeyAction::Scene(slot))
                        .unwrap()
                });
                host.send(CONTROL, WM_HOTKEY, WPARAM(id as usize), LPARAM(0));
            };
            assert_eq!(panel::widgets::handles().count(), 1);
            // 再记录到第三档，核对重启后组件的实际尺寸与透明度。
            panel::scene(2, true)?;
            let third = store::load(&paths)?.base;
            assert_eq!(third.scenes[2], restored.scenes[0]);
            press(1);
            assert_eq!(panel::widgets::handles().count(), 0);
            let second = store::load(&paths)?.base;
            assert!(second.boxes[0].hidden);
            assert_eq!(second.appearance.opacity, 17);
            assert!(!second.resident);
            press(2);
            assert_eq!(store::load(&paths)?.base, third);
            press(0);
            assert_eq!(store::load(&paths)?.base, third);
            assert_eq!(panel::widgets::handles().count(), 1);
            drop(host);
            Ok(())
        })
        .join()
        .unwrap()?;
        let dir = root.path().to_owned();
        std::thread::spawn(move || -> Result<()> {
            let paths = Paths::sandbox(&dir)?;
            // 模拟只有布局映射、无场景扩展键的旧数据库。
            crate::db::delta::write(&paths, |tx| {
                tx.execute("DELETE FROM settings WHERE key='desktop_scenes'", [])?;
                Ok(())
            })?;
            let mut legacy = store::load(&paths)?.base;
            assert!(legacy.scenes.iter().all(Option::is_none));
            legacy.boxes[0].layout.x += 42;
            store::save(&paths, &legacy)?;
            let _host = Host::launch(&paths)?;
            panel::scene(1, false)?;
            let old = store::load(&paths)?.base;
            assert_eq!(old.boxes, original.boxes);
            assert_eq!(old.appearance, original.appearance);
            assert_eq!(panel::widgets::handles().count(), 1);
            Ok(())
        })
        .join()
        .unwrap()
    }

    #[test]
    fn r11_panel_pages() -> Result<()> {
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let first = panel::window().unwrap();
        // 安全：仅给本测试 STA 的临时面板发送按钮命令。
        let command =
            |cmd| unsafe { SendMessageW(first, WM_COMMAND, Some(WPARAM(cmd)), Some(LPARAM(0))) };
        // 修订 11 在原生面板验证存档、切页、归档及两种新盒的导入行为。
        command(136);
        assert_eq!(
            serde_json::to_value(store::load(&paths)?.base)?["appearance"]["follow"],
            true
        );
        command(136);
        command(137);
        command(160);
        command(161);
        command(162);
        let saved = store::load(&paths)?.base;
        assert!(serde_json::to_value(&saved)?["layouts"][0].is_object());
        let original = saved.boxes[0].layout.clone();
        APP.with_borrow_mut(|app| app.as_mut().unwrap().base.boxes[0].layout.x += 70);
        command(163);
        assert_eq!(store::load(&paths)?.base.boxes[0].layout, original);
        command(185);
        // 安全：检查独立搜索页真实的输入框。
        unsafe {
            assert!(
                IsWindowVisible(windows::Win32::UI::WindowsAndMessaging::GetDlgItem(
                    Some(first),
                    186
                )?)
                .as_bool()
            );
        }
        command(172);
        // 安全：测试只核对当前对话框子控件可见性。
        let visible = |id| unsafe {
            IsWindowVisible(
                windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(first), id).unwrap(),
            )
            .as_bool()
        };
        assert!(visible(181) && !visible(130));
        command(171);
        assert!(visible(130) && !visible(181));
        command(174);
        let mapped = store::load(&paths)?.base;
        let map_id = mapped.boxes.last().unwrap().id.clone();
        assert_eq!(serde_json::to_value(&mapped.boxes[1])?["kind"], "Mapped");
        command(175);
        assert_eq!(
            serde_json::to_value(store::load(&paths)?.base)?["boxes"][1]["archived"],
            true
        );
        command(170);
        command(177);
        assert_eq!(
            serde_json::to_value(store::load(&paths)?.base)?["boxes"][1]["archived"],
            false
        );
        assert_eq!(map_id, store::load(&paths)?.base.boxes[1].id);
        command(173);
        assert!(visible(176) && visible(174));
        command(176);
        assert_eq!(
            store::load(&paths)?.base.boxes[2].kind,
            crate::model::Kind::Managed
        );
        command(189);
        assert!(store::load(&paths)?.base.search_on_summon);
        command(171);
        Ok(())
    }

    #[test]
    fn panel_launch_and_move_preview() -> Result<()> {
        // 隔离根模拟快捷方式二次启动，确保复用面板且不唤起临时会话。
        let root = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let first = panel::window().unwrap();
        assert!(Host::launch_panel_or_notify(&paths)?.is_none());
        let mut msg = MSG::default();
        // 安全：只分发隔离控制窗收到的面板消息。
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW};
            assert!(
                PeekMessageW(
                    &mut msg,
                    host.control(),
                    WM_SHOW_PANEL,
                    WM_SHOW_PANEL,
                    PM_REMOVE
                )
                .as_bool()
            );
            DispatchMessageW(&msg);
            assert!(IsWindowVisible(first).as_bool());
        }
        assert_eq!(panel::window(), Some(first));
        // 新盒自动选中，修改只作用于选中盒，原盒保持不变。
        let command =
            |cmd| unsafe { SendMessageW(first, WM_COMMAND, Some(WPARAM(cmd)), Some(LPARAM(0))) };
        // 三种主题立即生效并存盘，切换不应改动原有的圆角或盒子。
        for (cmd, mode) in [(121, "Light"), (122, "Glass"), (120, "Dark")] {
            command(cmd);
            let style = store::load(&paths)?.base.appearance;
            assert_eq!(serde_json::to_value(&style)?["theme"], mode);
            assert_eq!(style.frosted, cmd == 122);
            assert_eq!(style.radius_dip, 18.);
        }
        // 面板滑杆松开后写入配置，三个值互不覆盖。
        for (id, value) in [(130, 64), (131, 24), (132, 28), (133, 39), (134, 72)] {
            unsafe {
                let slider = windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(first), id)?;
                SendMessageW(
                    slider,
                    windows::Win32::UI::Controls::TBM_SETPOS,
                    Some(WPARAM(1)),
                    Some(LPARAM(value)),
                );
                SendMessageW(
                    first,
                    windows::Win32::UI::WindowsAndMessaging::WM_HSCROLL,
                    Some(WPARAM(8)),
                    Some(LPARAM(slider.0 as isize)),
                );
            }
        }
        let adjusted = store::load(&paths)?.base.appearance;
        assert_eq!((adjusted.opacity, adjusted.radius_dip), (64, 24.));
        assert_eq!(serde_json::to_value(&adjusted)?["icon_dip"], 28);
        let json = serde_json::to_value(&adjusted)?;
        assert_eq!(json["border_opacity"], 39);
        assert_eq!(json["tile_opacity"], 72);
        // 滚动只移动内容区，快捷键和备份编辑框与滑块属于同一面板。
        unsafe {
            let bounds = |id| -> Result<RECT> {
                let mut r = RECT::default();
                GetWindowRect(
                    windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(first), id)?,
                    &mut r,
                )?;
                Ok(r)
            };
            let sidebar = bounds(103)?;
            let backup = bounds(19)?;
            SendMessageW(
                first,
                WM_MOUSEWHEEL,
                Some(WPARAM(((-120i32) << 16) as usize)),
                None,
            );
            assert!(bounds(19)?.top < backup.top);
            assert_eq!(bounds(103)?, sidebar);
            command(118);
            assert!(bounds(16)?.top < backup.top);
            // 同一页面提交隔离目录，并检查高级设置不会重置独立透明度。
            let backup_dir = paths.documents.join("玻璃样例备份");
            std::fs::create_dir_all(&backup_dir)?;
            windows::Win32::UI::WindowsAndMessaging::SetDlgItemTextW(
                first,
                19,
                &windows::core::HSTRING::from(backup_dir.as_os_str()),
            )?;
            command(151);
            let persisted = store::load(&paths)?.base;
            assert_eq!(persisted.backup.as_deref(), Some(backup_dir.as_path()));
            assert_eq!(persisted.appearance, adjusted);
        }
        command(110);
        command(112);
        let saved = store::load(&paths)?.base;
        assert_eq!(saved.boxes.len(), 2);
        assert!(!saved.boxes[0].layout.circular);
        assert!(saved.boxes[1].layout.circular);
        command(116);
        assert!(!store::load(&paths)?.base.resident);
        command(116);
        assert!(summon_token().is_none());
        let win = WindowId(1);
        host.send(win, WM_MOVING, WPARAM(0), LPARAM(0));
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().preview_grid.is_some()));
        host.send(win, WM_EXITSIZEMOVE, WPARAM(0), LPARAM(0));
        assert!(APP.with_borrow(|s| s.as_ref().unwrap().preview_grid.is_none()));
        command(2);
        assert!(panel::window().is_none());
        host.show_panel()?;
        assert!(panel::window().is_some());
        Ok(())
    }

    #[test]
    fn p23_startup_same_root_only() -> Result<()> {
        let root = tempdir()?;
        let other = tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let base = Base {
            resident: false,
            ..Base::default()
        };
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        // 安全：只读取当前测试宿主拥有的隔离盒窗。
        assert!(!unsafe { IsWindowVisible(host.hwnd(WindowId(1)).unwrap()) }.as_bool());
        assert!(!signal_existing(other.path(), WM_SHOW_ALL));
        assert!(Host::launch_or_notify(&paths)?.is_none());
        assert!(summon_token().is_none());
        let mut msg = MSG::default();
        // 安全：只分发本次测试窗口收到的同根唤起消息。
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{PM_REMOVE, PeekMessageW};
            assert!(
                PeekMessageW(
                    &mut msg,
                    host.control(),
                    WM_SHOW_ALL,
                    WM_SHOW_ALL,
                    PM_REMOVE
                )
                .as_bool()
            );
            DispatchMessageW(&msg);
        }
        assert!(summon_token().is_some());
        assert!(!store::load(&paths)?.base.resident);
        Ok(())
    }

    #[test]
    fn p02_host_rejects_duplicate_and_second_instance() {
        let root = tempdir().unwrap();
        let mut host = Host::start(root.path()).unwrap();

        // 同一身份只能登记一次。
        host.create_box(WindowId(1), 0, 0, 100, 100, Box::new(|_, _, _, _| None))
            .unwrap();
        assert!(
            host.create_box(WindowId(1), 0, 0, 100, 100, Box::new(|_, _, _, _| None))
                .is_err()
        );
        // 控制窗身份不能用于收纳盒。
        assert!(
            host.create_box(CONTROL, 0, 0, 100, 100, Box::new(|_, _, _, _| None))
                .is_err()
        );

        // 同一数据根不允许第二个写进程。
        assert!(Host::start(root.path()).is_err());
    }
}
