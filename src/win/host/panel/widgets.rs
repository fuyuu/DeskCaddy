//! 内置小组件仅在启用时创建非激活窗口。计时器与绘制均留在窗口线程。
use super::*;
use anyhow::Context;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub at: Instant,
    pub cpu: Option<u32>,
    pub memory: Option<(u32, f64, f64)>,
}
use windows::Win32::{
    Foundation::FILETIME,
    Graphics::Gdi::*,
    System::{
        SystemInformation::{GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};

mod calendar;
mod clipboard;
mod countdown;
const CLIP: usize = 10;
const COUNT: usize = 11;
mod battery;
pub(in crate::win::host) mod disk;
#[cfg(test)]
pub(in crate::win::host) use battery::READS;
mod network;
mod pomodoro;
const DISK: usize = 9;
const BATTERY: usize = 8;
pub(super) const TOTAL: usize = KEYS.len();
const NETWORK: usize = 7;
mod weather;
#[cfg(test)]
pub(in crate::win::host) use weather::{mock_weather, weather_lines};
const WEATHER: usize = 6;

#[cfg(test)]
pub(in crate::win::host) use pomodoro::expire as expire_pomodoro;

#[cfg(test)]
pub(in crate::win::host) fn pomodoro_action() -> &'static str {
    pomodoro::view().action
}
const POMODORO: usize = 5;
mod note;
mod todo;
const CALENDAR: usize = 4;
const TODO: usize = 3;
const NOTE: usize = 2;
const KEYS: [&str; 12] = [
    "plugin_clock",
    "plugin_meter",
    "plugin_note",
    "plugin_todo",
    "plugin_calendar",
    "plugin_pomodoro",
    "plugin_weather",
    "plugin_network",
    "plugin_battery",
    "plugin_disk",
    "plugin_clipboard",
    "plugin_countdown",
];
// 233 已分配给还原按钮，便签使用独立控件号。
const BUTTONS: [i32; 12] = [231, 232, 238, 239, 260, 265, 270, 275, 280, 285, 290, 295];
pub(super) fn index(id: i32) -> usize {
    if id == 295 {
        COUNT
    } else if id == 290 {
        CLIP
    } else if id == 285 {
        DISK
    } else if id == 280 {
        BATTERY
    } else if id == 275 {
        NETWORK
    } else if id == 270 {
        WEATHER
    } else if id == 265 {
        POMODORO
    } else if id == 260 {
        CALENDAR
    } else if id == 239 {
        TODO
    } else if id == 238 {
        NOTE
    } else {
        (id - 231) as usize
    }
}
/// 旧配置沿用中号、跟随面板、原始背景与圆角。每项按钮循环选择。
#[derive(Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) struct Style {
    size: usize,
    theme: usize,
    opacity: usize,
    corner: usize,
}
impl Style {
    pub(super) fn dimensions(self, i: usize) -> (i32, i32) {
        let width = [320, 400, 240][self.size];
        (
            width,
            width * [164, 228, 228, 228, 344, 228, 228, 164, 164, 164, 164, 164][i] / 320,
        )
    }
    pub(super) fn theme(self) -> Theme {
        [MODE.get(), Theme::Light, Theme::Dark][self.theme]
    }
    pub(super) fn alpha(self, dark: bool) -> u32 {
        [if dark { 190 } else { 158 }, 102, 204, 255][self.opacity]
    }
    pub(super) fn radius(self) -> i32 {
        [18, 32, 0, 8][self.corner]
    }
    fn captions(self) -> [String; 4] {
        [
            format!("尺寸 · {}", ["中", "大", "小"][self.size]),
            format!("主题 · {}", ["跟随", "浅色", "深色"][self.theme]),
            format!("背景 · {}", ["默认", "40%", "80%", "100%"][self.opacity]),
            format!("圆角 · {}", self.radius()),
        ]
    }
    fn decode(s: &str) -> Self {
        serde_json::from_str::<Self>(s)
            .ok()
            .filter(|v| v.size < 3 && v.theme < 3 && v.opacity < 4 && v.corner < 4)
            .unwrap_or_default()
    }
}
pub(super) fn style(i: usize) -> Style {
    STYLES.get()[i]
}

thread_local! {
    static STYLES:Cell<[Style; 12]>=Cell::new([Style::default(); 12]);
    // 筛选只在当前面板生效，不写入常驻配置。
    pub(super) static MINE:Cell<bool>=const{Cell::new(false)};
    static HISTORY:RefCell<VecDeque<Sample>>=const{RefCell::new(VecDeque::new())};
    static WINDOWS:Cell<[Option<HWND>; 12]>=const{Cell::new([None; 12])};
    static LAST:Cell<Option<(u64,u64)>>=const{Cell::new(None)};
    static CPU:Cell<Option<u64>>=const{Cell::new(None)};
}

/// 用固定槽位关联插件身份，停用其中一个不会改变另一个的编号。
pub(in crate::win::host) fn slots() -> [Option<HWND>; 12] {
    WINDOWS.get()
}

pub(super) fn enabled(i: usize) -> bool {
    WINDOWS.get()[i].is_some()
}

pub(super) fn count() -> usize {
    handles().count()
}

/// 同一行号决定卡片和对应按钮的位置，筛选后自动补齐空行。
pub(super) fn row(i: usize) -> Option<i32> {
    if MINE.get() && !enabled(i) {
        return None;
    }
    let before = (0..i).filter(|&j| !MINE.get() || enabled(j)).count();
    Some(84 + 76 * before as i32)
}

pub(super) fn labels(h: HWND) {
    // 安全：面板同步复制标题，计数也可由辅助功能读取。
    unsafe {
        let _ = SetDlgItemTextW(h, 235, &HSTRING::from(format!("我的插件   {}", count())));
    }
    for (i, button) in BUTTONS.into_iter().enumerate() {
        let label = if enabled(i) { "停用" } else { "启用" };
        // 安全：子控件归本面板所有，文本同步复制。
        unsafe {
            for (j, text) in style(i).captions().iter().enumerate() {
                let _ = SetDlgItemTextW(
                    h,
                    240 + i32::from(i >= POMODORO)
                        + i32::from(i >= WEATHER)
                        + i32::from(i >= NETWORK)
                        + i32::from(i >= BATTERY)
                        + i32::from(i >= DISK)
                        + i32::from(i >= CLIP)
                        + i32::from(i >= COUNT)
                        + (i * 4 + j) as i32,
                    &HSTRING::from(text),
                );
            }
            let _ = SetDlgItemTextW(h, button, &HSTRING::from(label));
        }
    }
}

pub(in crate::win::host) fn load(p: &crate::session::Paths) -> Result<()> {
    // 未打开控制面板时也沿用用户保存的主题。
    APP.with_borrow(|slot| {
        if let Some(app) = slot {
            MODE.set(app.base.appearance.theme)
        }
    });
    let conn = crate::db::Database::reader(p)?;
    weather::load(&conn)?;
    // 独立设置沿用插件键前缀，保持启用标记兼容。
    use rusqlite::OptionalExtension;
    for (i, key) in KEYS.iter().enumerate() {
        let saved = conn
            .query_row(
                "SELECT value FROM settings WHERE key=? AND value_type=0",
                [format!("{key}_style")],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        let mut styles = STYLES.get();
        styles[i] = Style::decode(saved.as_deref().unwrap_or_default());
        STYLES.set(styles);
    }
    for (i, key) in KEYS.iter().enumerate() {
        if conn
            .prepare("SELECT 1 FROM settings WHERE key=? AND value_type=1 AND value=1")?
            .exists([key])?
        {
            show(i)?;
        }
    }
    Ok(())
}

/// 保存成功后重绘现有窗口，不重启采样，也不修改另一个插件的位置。
pub(super) fn configure(index: usize) -> Result<()> {
    let p = APP
        .with_borrow(|s| s.as_ref().filter(|a| !a.read_only).map(|a| a.paths.clone()))
        .context("数据只读")?;
    let i = index / 4;
    let mut styles = STYLES.get();
    let v = &mut styles[i];
    match index % 4 {
        0 => v.size = (v.size + 1) % 3,
        1 => v.theme = (v.theme + 1) % 3,
        2 => v.opacity = (v.opacity + 1) % 4,
        _ => v.corner = (v.corner + 1) % 4,
    }
    crate::db::delta::write(&p, |tx| {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES(?,?,0,CAST(unixepoch('subsec')*1000 AS INTEGER))
        ON CONFLICT(key) DO UPDATE SET value=excluded.value,value_type=0,updated_at=excluded.updated_at",rusqlite::params![format!("{}_style",KEYS[i]),serde_json::to_string(v)?])?;
        Ok(())
    })?;
    STYLES.set(styles);
    if let Some(h) = slots()[i] {
        if index % 4 == 0 {
            use crate::win::monitor;
            let mut r = windows::Win32::Foundation::RECT::default();
            // 安全：只移动当前 STA 持有的插件窗口，限制在当前工作区。
            unsafe {
                GetWindowRect(h, &mut r)?;
                let old = monitor::Rect {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                };
                let screens = monitor::enumerate();
                let m = screens
                    .iter()
                    .max_by_key(|m| m.work.overlap(&old))
                    .context("没有可用屏幕")?;
                let (w, t) = style(i).dimensions(i);
                let (w, t) = monitor::size_px(m, w, t);
                let x = r.left.min(m.work.right - w).max(m.work.left);
                let y = r.top.min(m.work.bottom - t).max(m.work.top);
                SetWindowPos(
                    h,
                    None,
                    x,
                    y,
                    w,
                    t,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING,
                )?;
            }
        }
        paint::widget(h, None, values(i))?;
    }
    Ok(())
}

/// 仅恢复场景拥有的尺寸和透明度，保留当前主题及圆角。
pub(super) fn scene_styles(items: &[crate::model::WidgetScene; 12]) -> Result<[Style; 12]> {
    let mut styles = STYLES.get();
    for (s, item) in styles.iter_mut().zip(items) {
        anyhow::ensure!(item.size < 3 && item.opacity < 4, "组件场景参数无效");
        s.size = item.size;
        s.opacity = item.opacity;
    }
    Ok(styles)
}

pub(super) fn capture(i: usize) -> crate::model::WidgetScene {
    crate::model::WidgetScene {
        enabled: enabled(i),
        size: style(i).size,
        opacity: style(i).opacity,
    }
}

/// 与盒子共用一次事务，避免只恢复部分组件。
pub(super) fn persist_scene(
    tx: &rusqlite::Transaction<'_>,
    items: &[crate::model::WidgetScene; 12],
) -> Result<()> {
    for (i, s) in scene_styles(items)?.iter().enumerate() {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES(?,?,1,CAST(unixepoch('subsec')*1000 AS INTEGER)),(?,?,0,CAST(unixepoch('subsec')*1000 AS INTEGER))
        ON CONFLICT(key) DO UPDATE SET value=excluded.value,value_type=excluded.value_type,updated_at=excluded.updated_at",
        rusqlite::params![KEYS[i],items[i].enabled,format!("{}_style",KEYS[i]),serde_json::to_string(s)?])?;
    }
    Ok(())
}

/// 提交后才更新原生窗口，仍启用的监控保留采样。
pub(super) fn apply_scene(items: &[crate::model::WidgetScene; 12]) -> Result<()> {
    note::finish();
    STYLES.set(scene_styles(items)?);
    for (i, item) in items.iter().enumerate() {
        if item.enabled {
            show(i)?;
        } else {
            close(i);
        }
    }
    restore_positions([true; 12])?;
    for (i, h) in slots().into_iter().enumerate() {
        if let Some(h) = h {
            paint::widget(h, None, values(i))?;
        }
    }
    Ok(())
}

pub(super) fn flush_note() -> Result<()> {
    note::flush()
}

pub(super) fn toggle(i: usize) -> Result<()> {
    if i == NOTE {
        flush_note()?;
    }
    let p = APP
        .with_borrow(|s| s.as_ref().filter(|a| !a.read_only).map(|a| a.paths.clone()))
        .context("数据只读")?;
    let on = !enabled(i);
    if on {
        show(i)?;
    }
    let result = crate::db::delta::write(&p, |tx| {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES(?,?,1,CAST(unixepoch('subsec')*1000 AS INTEGER))
            ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",rusqlite::params![KEYS[i],on])?;
        Ok(())
    });
    // 启用写入失败时撤回新窗口；停用需要在提交成功后再关闭。
    if (on && result.is_err()) || (!on && result.is_ok()) {
        close(i);
    }
    result
}

fn close(i: usize) {
    if i == CLIP {
        clipboard::reset();
    }
    if i == DISK {
        disk::stop();
    }
    if i == NETWORK {
        network::reset();
    }
    if i == WEATHER {
        weather::stop();
    }
    if i == POMODORO {
        pomodoro::reset();
    }
    if i == CALENDAR {
        calendar::reset();
    }
    if i == NOTE {
        note::finish();
    }
    let mut windows = WINDOWS.get();
    if let Some(hwnd) = windows[i].take() {
        WINDOWS.set(windows);
        // 安全：窗口仅由当前 STA 创建与销毁，销毁同时释放窗口计时器。
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    if i == 1 {
        HISTORY.with_borrow_mut(|v| v.clear());
        LAST.set(None);
        CPU.set(None);
    }
}
pub(in crate::win::host) fn shutdown() {
    close(0);
    close(1);
    close(NOTE);
    close(TODO);
    close(CALENDAR);
    close(POMODORO);
    close(WEATHER);
    close(CLIP);
    close(COUNT);
    close(DISK);
    close(BATTERY);
    close(NETWORK);
}

/// 新盒与桌面组件共享避让区域，实际窗口位置随用户拖动更新。
pub(in crate::win::host) fn handles() -> impl Iterator<Item = HWND> {
    WINDOWS.get().into_iter().flatten()
}

pub(in crate::win::host) fn occupied() -> Vec<crate::win::monitor::Rect> {
    WINDOWS
        .get()
        .into_iter()
        .flatten()
        .filter_map(|h| {
            let mut r = windows::Win32::Foundation::RECT::default();
            // 安全：仅查询本线程的小组件窗口。
            unsafe {
                GetWindowRect(h, &mut r).ok()?;
            }
            Some(crate::win::monitor::Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            })
        })
        .collect()
}

/// 保持插件开关、样式和计时器，仅按恢复后的屏幕坐标重新定位。
pub(in crate::win::host) fn restore_positions(moved: [bool; 12]) -> Result<()> {
    for (i, h) in slots().into_iter().enumerate() {
        if let Some(h) = h {
            if !moved[i] {
                continue;
            }
            if i == COUNT {
                countdown::load()?;
            }
            let r = widget_bounds(i)?;
            // 安全：只定位当前消息线程上已启用的组件，不触发用户拖动。
            unsafe {
                SetWindowPos(
                    h,
                    Some(HWND_BOTTOM),
                    r.left,
                    r.top,
                    r.width(),
                    r.height(),
                    SWP_NOACTIVATE | SWP_NOSENDCHANGING,
                )?;
            }
        }
    }
    Ok(())
}

fn widget_bounds(i: usize) -> Result<crate::win::monitor::Rect> {
    let mut base = APP
        .with_borrow(|s| s.as_ref().map(|a| a.base.clone()))
        .context("未启动")?;
    let id = base.create_box("小组件")?;
    let saved = base.magnets.positions[i].clone();
    let l = &mut base.box_mut(&id).unwrap().layout;
    (l.width, l.height) = style(i).dimensions(i);
    // 首次启用自动避让，重启后复用上次保存的工作区相对坐标。
    if let Some((screen, x, y)) = saved {
        l.screen = screen;
        l.x = x;
        l.y = y;
    } else {
        super::super::place_new_box(&mut base, &id)?;
    }
    let l = &base.box_by_id(&id).unwrap().layout;
    let r = crate::win::monitor::resolve(&crate::win::monitor::enumerate(), l)
        .context("没有可用屏幕")?
        .rect;
    Ok(r)
}

fn show(i: usize) -> Result<()> {
    if enabled(i) {
        return Ok(());
    }
    if i == NOTE {
        note::load()?;
    } else if i == TODO {
        todo::load()?;
    }
    if i == COUNT {
        countdown::load()?;
    }
    let r = widget_bounds(i)?;
    // 安全：资源 106 创建在当前 STA，传入小组件编号而非借用指针。始终置底且不激活。
    unsafe {
        let h = CreateDialogParamW(
            Some(instance()),
            PCWSTR(106usize as _),
            None,
            Some(proc),
            LPARAM(i as isize),
        )?;
        let mut windows = WINDOWS.get();
        windows[i] = Some(h);
        WINDOWS.set(windows);
        if let Err(e) = SetWindowPos(
            h,
            Some(HWND_BOTTOM),
            r.left,
            r.top,
            r.width(),
            r.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOSENDCHANGING,
        ) {
            close(i);
            return Err(e.into());
        }
        if let Err(e) = paint::widget(h, None, values(i)) {
            close(i);
            return Err(e);
        }
        if i != NOTE
            && i != CLIP
            && i != POMODORO
            && i != WEATHER
            && SetTimer(
                Some(h),
                1,
                if i == 0 || i == NETWORK || i == DISK {
                    1000
                } else if i == TODO || i == CALENDAR || i == BATTERY || i == COUNT {
                    60000
                } else {
                    2000
                },
                None,
            ) == 0
        {
            close(i);
            anyhow::bail!("不能启动刷新计时器");
        }
        Ok(())
    }
}

/// CPU 利用率按两次采样间的忙碌时间计算。系统计数回退时从下一次采样重新开始。
fn sample() {
    let mut times = [FILETIME::default(); 3];
    let [idle, kernel, user] = &mut times;
    // 安全：三个输出参数独立可写，调用结束前始终有效。
    if unsafe { GetSystemTimes(Some(idle), Some(kernel), Some(user)) }.is_err() {
        LAST.set(None);
        CPU.set(None);
        return;
    }
    let [idle, kernel, user] =
        times.map(|t| ((t.dwHighDateTime as u64) << 32) | u64::from(t.dwLowDateTime));
    let total = kernel + user;
    CPU.set(LAST.replace(Some((idle, total))).and_then(|(old, last)| {
        let interval = total.checked_sub(last)?;
        let busy = interval.checked_sub(idle.checked_sub(old)?)?;
        (interval > 0).then(|| (busy as f64 * 100. / interval as f64).round() as u64)
    }));
}

#[cfg(test)]
#[test]
fn polish_counter_reset() {
    // 模拟空闲计数器回退，不应显示虚假的满载。
    LAST.set(Some((u64::MAX, 0)));
    sample();
    assert_eq!(CPU.get(), None);
}

/// 每次定时采样只记录一次，按真实时间淘汰过期数据，重绘不补造历史。
fn record() {
    sample();
    let mut m = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // 安全：长度与结构类型匹配，输出仅在调用成功后读取。
    let memory = unsafe { GlobalMemoryStatusEx(&mut m) }.ok().map(|_| {
        let gib = 1073741824.;
        (
            m.dwMemoryLoad,
            m.ullTotalPhys.saturating_sub(m.ullAvailPhys) as f64 / gib,
            m.ullTotalPhys as f64 / gib,
        )
    });
    let at = Instant::now();
    HISTORY.with_borrow_mut(|v| {
        while v
            .front()
            .is_some_and(|old| at.duration_since(old.at).as_secs_f32() > 60.)
        {
            v.pop_front();
        }
        v.push_back(Sample {
            at,
            cpu: CPU.get().map(|v| v as u32),
            memory,
        });
    });
}

/// 时钟取本地时间，监控界面的数值、曲线与圆环共用相同快照。
pub(super) enum Reading {
    Clock(windows::Win32::Foundation::SYSTEMTIME),
    Meter(VecDeque<Sample>),
    Note(String),
    Todo(todo::View),
    Calendar(calendar::View),
    Pomodoro(pomodoro::View),
    Network([String; 2]),
    Battery([String; 2]),
    Disk([String; 4]),
    Clipboard([String; 3]),
    Countdown([String; 3]),
    Weather([String; 5]),
}
/// 预览不启动后台计时器，也不污染真实监控历史。
pub(super) fn preview(i: usize) -> Reading {
    if i == CLIP {
        return Reading::Clipboard(["剪贴板".into(), "记录已关闭".into(), "仅本机内存".into()]);
    }
    if i == COUNT {
        return Reading::Countdown(["考试".into(), "还有 15 天".into(), "点击编辑".into()]);
    }
    if i == DISK {
        return Reading::Disk(disk::preview());
    }
    if i == BATTERY {
        return Reading::Battery(["78%".into(), "充电中".into()]);
    }
    if i == NETWORK {
        return Reading::Network(["2.4 MiB/s".into(), "128 KiB/s".into()]);
    }
    if i == WEATHER {
        return Reading::Weather(weather::preview());
    }
    if i == POMODORO {
        return Reading::Pomodoro(pomodoro::view());
    }
    if i == CALENDAR {
        return Reading::Calendar(calendar::view());
    }
    if i == TODO {
        return Reading::Todo(todo::preview());
    }
    if i == NOTE {
        return Reading::Note("今天的灵感\n整理项目笔记".into());
    }
    if i == 0 {
        return values(i);
    }
    let now = Instant::now();
    Reading::Meter(
        [20, 45, 30, 65, 38]
            .into_iter()
            .enumerate()
            .map(|(j, v)| Sample {
                at: now - std::time::Duration::from_secs(60 - j as u64 * 15),
                cpu: Some(v),
                memory: Some((54, 8.6, 16.)),
            })
            .collect(),
    )
}
fn values(i: usize) -> Reading {
    if i == CLIP {
        return Reading::Clipboard(clipboard::view());
    }
    if i == COUNT {
        return Reading::Countdown(countdown::view());
    }
    if i == DISK {
        return Reading::Disk(disk::view());
    }
    if i == BATTERY {
        return Reading::Battery(battery::view());
    }
    if i == NETWORK {
        return Reading::Network(network::view());
    }
    if i == WEATHER {
        return Reading::Weather(weather::view());
    }
    if i == POMODORO {
        return Reading::Pomodoro(pomodoro::view());
    }
    if i == CALENDAR {
        return Reading::Calendar(calendar::view());
    }
    if i == TODO {
        return Reading::Todo(todo::view());
    }
    if i == NOTE {
        return Reading::Note(note::text());
    }
    if i == 0 {
        // 安全：系统直接返回本地时间，不涉及外借指针。
        Reading::Clock(unsafe { GetLocalTime() })
    } else {
        Reading::Meter(HISTORY.with_borrow(Clone::clone))
    }
}

unsafe extern "system" fn proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    // 安全：仅使用系统回调期间有效的窗口和绘制 DC，窗口私有数据只存插件编号。
    unsafe {
        match msg {
            WM_INITDIALOG => {
                SetWindowLongPtrW(h, GWLP_USERDATA, l.0 as _);
                let _ = SetWindowTextW(
                    h,
                    if l.0 == CLIP as isize {
                        w!("DeskCaddy · 剪贴板")
                    } else if l.0 == COUNT as isize {
                        w!("DeskCaddy · 倒计时")
                    } else if l.0 == DISK as isize {
                        disk::start();
                        w!("DeskCaddy · 磁盘监控")
                    } else if l.0 == BATTERY as isize {
                        w!("DeskCaddy · 电池监控")
                    } else if l.0 == NETWORK as isize {
                        network::sample();
                        w!("DeskCaddy · 网速监控")
                    } else if l.0 == WEATHER as isize {
                        w!("DeskCaddy · 天气")
                    } else if l.0 == POMODORO as isize {
                        w!("DeskCaddy · 番茄钟")
                    } else if l.0 == CALENDAR as isize {
                        w!("DeskCaddy · 桌面日历")
                    } else if l.0 == TODO as isize {
                        w!("DeskCaddy · 待办清单")
                    } else if l.0 == NOTE as isize {
                        w!("DeskCaddy · 桌面便签")
                    } else if l.0 == 0 {
                        w!("DeskCaddy · 桌面时钟")
                    } else {
                        record();
                        w!("DeskCaddy · 性能监控")
                    },
                );
                1
            }
            // 不启动系统移动循环，也不为已锁定的组件生成辅助线。
            _ if super::super::blocked_layout_message(msg, w) => {
                SetWindowLongPtrW(h, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 0);
                1
            }
            WM_MOVING if l.0 != 0 => {
                // 安全：仅在移动回调中读写系统建议的位置，不保存指针。
                super::super::groups::moving(
                    h,
                    &mut *(l.0 as *mut windows::Win32::Foundation::RECT),
                );
                1
            }
            WM_EXITSIZEMOVE | WM_CANCELMODE | WM_CAPTURECHANGED | WM_DESTROY => {
                super::super::alignment::clear();
                if msg == WM_EXITSIZEMOVE {
                    super::super::groups::finish(h);
                } else if msg == WM_CANCELMODE || msg == WM_DESTROY {
                    super::super::groups::cancel(h);
                }
                0
            }
            WM_NCRBUTTONUP | WM_RBUTTONUP => {
                super::super::groups::widget_menu(h);
                1
            }
            WM_WINDOWPOSCHANGING => {
                super::super::keep_on_desktop(l);
                0
            }
            WM_MOUSEACTIVATE => {
                SetWindowLongPtrW(
                    h,
                    WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32),
                    MA_NOACTIVATE as _,
                );
                1
            }
            WM_DPICHANGED if l.0 != 0 => {
                // 安全：只在系统 DPI 回调期间读取建议矩形，不保存其地址。
                let rect = *(l.0 as *const windows::Win32::Foundation::RECT);
                let _ = SetWindowPos(
                    h,
                    Some(HWND_BOTTOM),
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOACTIVATE | SWP_NOSENDCHANGING,
                );
                let _ = paint::widget(
                    h,
                    None,
                    values(GetWindowLongPtrW(h, GWLP_USERDATA) as usize),
                );
                1
            }
            // 标题保留拖动与组合，正文即使锁定布局也能编辑。
            // x86 的窗口数据绑定返回 i32，统一按有符号指针宽度比较组件编号。
            WM_LBUTTONUP if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == WEATHER as isize => {
                let mut r = windows::Win32::Foundation::RECT::default();
                if GetClientRect(h, &mut r).is_ok() {
                    weather::click(h, l, r.right);
                }
                1
            }
            WM_LBUTTONUP if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == POMODORO as isize => {
                let mut r = windows::Win32::Foundation::RECT::default();
                if GetClientRect(h, &mut r).is_ok() {
                    pomodoro::click(h, l, r.right);
                }
                1
            }
            WM_LBUTTONUP if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == CALENDAR as isize => {
                let mut r = windows::Win32::Foundation::RECT::default();
                if GetClientRect(h, &mut r).is_ok()
                    && calendar::click(l.0 as i16 as i32, (l.0 >> 16) as i16 as i32, r.right)
                {
                    let _ = paint::widget(h, None, values(CALENDAR));
                }
                1
            }
            WM_LBUTTONUP if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == TODO as isize => {
                if let Err(e) = todo::click(h, l) {
                    MessageBoxW(
                        Some(h),
                        &HSTRING::from(format!("待办操作失败。{e:#}")),
                        w!("DeskCaddy"),
                        MB_ICONERROR,
                    );
                }
                1
            }
            WM_LBUTTONUP if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == NOTE as isize => {
                if let Err(e) = note::open(h) {
                    MessageBoxW(
                        Some(h),
                        &HSTRING::from(format!("便签打开失败。{e:#}")),
                        w!("DeskCaddy"),
                        MB_ICONERROR,
                    );
                }
                1
            }
            WM_CLIPBOARDUPDATE if slots()[CLIP] == Some(h) => {
                clipboard::update(h);
                1
            }
            WM_LBUTTONUP if slots()[CLIP] == Some(h) || slots()[COUNT] == Some(h) => {
                let result = if slots()[CLIP] == Some(h) {
                    clipboard::open(h)
                } else {
                    countdown::open(h)
                };
                if let Err(e) = result {
                    message(h, &format!("无法打开插件。{e:#}"));
                }
                1
            }
            WM_NCHITTEST => {
                let body = GetWindowLongPtrW(h, GWLP_USERDATA) as isize >= NOTE as isize
                    && note::body(h).is_ok_and(|r| ((l.0 >> 16) as i16 as i32) >= r.top);
                SetWindowLongPtrW(
                    h,
                    WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32),
                    if body || super::super::layout_locked() {
                        HTCLIENT
                    } else {
                        HTCAPTION
                    } as _,
                );
                1
            }
            WM_TIMER if w.0 == super::super::alignment::GUIDE_TIMER => {
                super::super::alignment::tick(h);
                1
            }
            WM_TIMER if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == WEATHER as isize => {
                weather::poll(h);
                1
            }
            WM_TIMER if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == POMODORO as isize => {
                pomodoro::update(h, None);
                1
            }
            // 恢复后丢弃睡眠前的速度基线，旧线程的迟到结果不能覆盖新快照。
            WM_POWERBROADCAST
                if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == DISK as isize
                    && matches!(
                        w.0 as u32,
                        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL
                    ) =>
            {
                disk::start();
                let _ = paint::widget(h, None, values(DISK));
                SetWindowLongPtrW(h, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 1);
                1
            }
            // 电源变化和睡眠恢复立即重读，分钟定时器兜底处理漏发的通知。
            WM_POWERBROADCAST
                if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == BATTERY as isize
                    && matches!(
                        w.0 as u32,
                        PBT_APMPOWERSTATUSCHANGE
                            | PBT_APMRESUMEAUTOMATIC
                            | PBT_APMRESUMESUSPEND
                            | PBT_APMRESUMECRITICAL
                    ) =>
            {
                let _ = paint::widget(h, None, values(BATTERY));
                SetWindowLongPtrW(h, WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32), 1);
                1
            }
            WM_TIMER => {
                if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == NETWORK as isize {
                    network::sample();
                }
                if GetWindowLongPtrW(h, GWLP_USERDATA) as isize == 1 {
                    record();
                }
                let _ = paint::widget(
                    h,
                    None,
                    values(GetWindowLongPtrW(h, GWLP_USERDATA) as usize),
                );
                1
            }
            // 分层窗口由系统保留上次提交的完整位图，打印使用同一绘制路径。
            WM_ERASEBKGND => 1,
            WM_PRINT | WM_PRINTCLIENT => {
                let _ = paint::widget(
                    h,
                    Some(HDC(w.0 as _)),
                    values(GetWindowLongPtrW(h, GWLP_USERDATA) as usize),
                );
                1
            }
            WM_CLOSE => 1,
            _ => 0,
        }
    }
}

#[test]
fn p2_registration() {
    assert!(KEYS.contains(&"plugin_clipboard"));
    assert!(KEYS.contains(&"plugin_countdown"));
}

// 点击真实插件中心和管理窗口，隔离路径只注入合成文本。
#[test]
fn p2_entry() -> Result<()> {
    use crate::{session::Paths, win::host::Host};
    let root = tempfile::tempdir()?;
    let paths = Paths::sandbox(root.path())?;
    let host = Host::launch(&paths)?;
    host.show_panel()?;
    let panel = super::window().unwrap();
    // 安全：所有窗口由当前线程创建，消息同步发送，不使用系统剪贴板。
    unsafe {
        let click = |h, id| -> Result<()> {
            let button = GetDlgItem(Some(h), id)?;
            assert!(IsWindowVisible(button).as_bool(), "{id}");
            SendMessageW(button, BM_CLICK, None, None);
            Ok(())
        };
        let open = |i: usize| {
            SendMessageW(
                slots()[i].unwrap(),
                WM_LBUTTONUP,
                None,
                Some(LPARAM((90 << 16) | 120)),
            );
        };
        click(panel, 230)?;
        SendMessageW(panel, WM_VSCROLL, Some(WPARAM(7)), None);
        assert!(!enabled(CLIP) && !enabled(COUNT));
        let mut bounds = windows::Win32::Foundation::RECT::default();
        GetWindowRect(panel, &mut bounds)?;
        for id in [290, 286, 287, 288, 289, 295, 291, 292, 293, 294] {
            let mut r = windows::Win32::Foundation::RECT::default();
            GetWindowRect(GetDlgItem(Some(panel), id)?, &mut r)?;
            assert!(r.top >= bounds.top && r.bottom <= bounds.bottom);
            click(panel, id)?;
        }
        open(CLIP);
        let d = clipboard::EDIT.get().context("历史窗口")?;
        let content = || -> Result<String> {
            let mut buf = [0; 64];
            let n = GetWindowTextW(GetDlgItem(Some(d), 321)?, &mut buf);
            Ok(String::from_utf16(&buf[..n as usize])?)
        };
        clipboard::synthetic("关闭时");
        assert_eq!(content()?, "");
        click(d, 325)?;
        clipboard::synthetic("合成甲");
        clipboard::synthetic("合成乙");
        assert_eq!(content()?, "合成乙");
        click(d, 324)?;
        assert_eq!(content()?, "合成甲");
        click(d, 322)?;
        click(d, 325)?;
        clipboard::synthetic("暂停时");
        assert_eq!(content()?, "合成乙");
        click(d, 326)?;
        assert_eq!(content()?, "");
        click(d, 325)?;
        clipboard::synthetic("合成丙");
        assert_eq!(content()?, "合成丙");
        // 场景保存组件状态，恢复窗口不能替用户同意采集。
        super::scene(0, true)?;
        click(panel, 290)?;
        assert!(!enabled(CLIP));
        super::scene(0, false)?;
        assert!(enabled(CLIP));
        assert_eq!(clipboard::view()[1], "记录已关闭");
        open(CLIP);
        let d = clipboard::EDIT.get().unwrap();
        assert_eq!(GetWindowTextLengthW(GetDlgItem(Some(d), 321)?), 0);
        click(d, 325)?;
        clipboard::synthetic("重启清空样本");
        click(d, 2)?;
        for (name, date) in [("考试", "2028-02-29"), ("生日纪念日", "2030-01-01")] {
            open(COUNT);
            let d = countdown::EDIT.get().context("倒计时编辑器")?;
            SetDlgItemTextW(d, 331, &HSTRING::from(name))?;
            SetDlgItemTextW(d, 332, &HSTRING::from(date))?;
            click(d, 1)?;
            assert_eq!(countdown::view()[0], name);
            assert!(countdown::view()[2].contains(date));
        }
        drop(host);
        // 新线程重新初始化 STA 和调度队列，避免沿用旧的线程局部事件。
        std::thread::spawn(move || -> Result<()> {
            let _restart = Host::launch(&paths)?;
            assert!(enabled(CLIP) && enabled(COUNT));
            assert_eq!(clipboard::view()[1], "记录已关闭");
            open(CLIP);
            let d = clipboard::EDIT.get().unwrap();
            assert_eq!(GetWindowTextLengthW(GetDlgItem(Some(d), 321)?), 0);
            assert_eq!(countdown::view()[0], "生日纪念日");
            assert!(countdown::view()[2].contains("2030-01-01"));
            let conn = crate::db::Database::reader(&paths)?;
            assert!(
                !conn
                    .prepare("SELECT 1 FROM settings WHERE value LIKE '%重启清空样本%'")?
                    .exists([])?
            );
            Ok(())
        })
        .join()
        .unwrap()?;
    }
    Ok(())
}
