//! 控制面板是单实例非模态对话框，关闭时保留托盘与收纳盒。
mod detail;
pub(super) mod popup;
pub(super) use popup::box_option;
const RADII: [u8; 4] = [0, 8, 18, 32];
thread_local! {static KEY_FOCUS:Cell<bool>=const{Cell::new(false)};}
mod page;
mod paint;
pub(super) mod widgets;
pub(super) const DETAIL_VIEW: &str = ":panel-files";
pub(super) fn redraw_files() {
    if TAB.get() == 190
        && let Some(h) = window()
    {
        paint::invalidate(h);
    }
}
use super::{
    APP, REGISTRY, handle_command, instance, open_rename_dialog, shape_action, toggle_collapsed,
};
use crate::model::Theme;
use crate::win::tray::{Command, app_icon};
use anyhow::Result;
use std::cell::{Cell, RefCell};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::{self as ctl, TBM_SETPOS, TBM_SETRANGEMAX};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

thread_local! {
    static RESULTS:RefCell<Vec<String>>=const{RefCell::new(Vec::new())};
    static TEMP_SEARCH:Cell<bool>=const{Cell::new(false)};
    static TAB:Cell<i32>=const{Cell::new(171)};
    static FOLLOW:Cell<bool>=const{Cell::new(false)};
    static SLOTS:Cell<[Option<usize>;3]>=const{Cell::new([None;3])};
    static CONFLICT:Cell<bool>=const{Cell::new(false)};
    static ABOUT:About=About::load();
    // 绘制回调只读取 UI 快照，避免在同步窗口消息中重入应用状态。
    static MODE:Cell<Theme>=const {Cell::new(Theme::Dark)};
    // 背景绘制不借用宿主，滑动期间只更新显示值。
    static VALUES:Cell<[i32;5]>=const{Cell::new([55,18,20,45,25])};
    static STARTUP:Cell<Option<bool>>=const{Cell::new(None)};
    // 滑动预览仅覆盖渲染快照，不写到常驻配置。
    static TRACK:Cell<Option<(i32,u8)>>=const{Cell::new(None)};
    static BLUR_NOTICE:Cell<&'static str>=const{Cell::new("")};
    static FROST:Cell<bool>=const{Cell::new(false)};
    static NOTICE:RefCell<String>=const{RefCell::new(String::new())};

    static PANEL:Cell<Option<HWND>>=const { Cell::new(None) };
    // 同名盒子也按稳定 ID 操作，刷新时保持选中项。
    // 归档列表独立维护稳定 ID，切页不改变侧栏的操作对象。
    static ARCHIVE:RefCell<Vec<String>>=const {RefCell::new(Vec::new())};
    static IDS:RefCell<Vec<String>>=const {RefCell::new(Vec::new())};
}
const TBM_GETPOS: u32 = WM_USER;
const LIST: i32 = 103;

/// 只在合成状态变化时重绘，绘制时不查询注册表或借用宿主状态。
pub(super) fn blur_status(msg: &'static str) {
    if BLUR_NOTICE.replace(msg) != msg
        && let Some(h) = window()
    {
        paint::invalidate(h);
    }
}
pub(super) fn window() -> Option<HWND> {
    PANEL.get()
}

/// 再次打开时恢复最小化窗口，不创建重复面板。
pub(super) fn open() -> Result<()> {
    // 安全：资源 102 随可执行文件链接，对话框和消息处理器都在宿主线程。
    unsafe {
        // 资源中的滑杆需要先注册公共控件类。
        ctl::InitCommonControlsEx(&ctl::INITCOMMONCONTROLSEX {
            dwSize: size_of::<ctl::INITCOMMONCONTROLSEX>() as u32,
            dwICC: ctl::ICC_BAR_CLASSES,
        })
        .ok()?;
        let fresh = window().is_none();
        let hwnd = match window() {
            Some(h) => h,
            None => CreateDialogParamW(
                Some(instance()),
                PCWSTR(102usize as *const u16),
                None,
                Some(dialog),
                LPARAM(0),
            )?,
        };
        refresh();
        // 预览直接展示可投放区域，避免把设置页误认为文件接收区。
        if fresh
            && APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.paths.is_preview()))
            && selected(hwnd).is_some()
        {
            navigate(hwnd, 190);
        }
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

/// 只处理本面板的 Tab、回车及 Esc，不截获收纳盒快捷键。
pub(super) fn translate(msg: &MSG) -> bool {
    if popup::translate(msg) {
        return true;
    }
    window().is_some_and(|h| unsafe {
        if msg.message == WM_LBUTTONDOWN {
            KEY_FOCUS.set(false);
        }
        if msg.message == WM_KEYDOWN && msg.wParam.0 == 9 {
            KEY_FOCUS.set(true);
        }
        if h != msg.hwnd && !IsChild(h, msg.hwnd).as_bool() {
            return false;
        }
        // 滚轮在滑块上也只翻页，避免意外修改透明度。
        if msg.message == WM_KEYDOWN
            && msg.wParam.0 == 13
            && TAB.get() == 185
            && matches!(GetDlgCtrlID(msg.hwnd), 186 | 187)
        {
            action(h, 188);
            return true;
        }
        if TAB.get() == 190 && GetDlgCtrlID(msg.hwnd) == 190 {
            if msg.message == WM_KEYDOWN && matches!(msg.wParam.0, 13 | 46) {
                if let Err(e) = detail::file(h, msg.wParam.0 == 46) {
                    message(h, &e.to_string());
                }
                return true;
            }
            if matches!(msg.message, WM_LBUTTONUP | WM_KEYDOWN) {
                let _ = PostMessageW(Some(h), WM_APP + 84, WPARAM(0), LPARAM(0));
            }
        }
        // 已选中的第一行再次单击时，系统未必发送选择变化通知。
        if msg.message == WM_LBUTTONDOWN && GetDlgCtrlID(msg.hwnd) == LIST && TAB.get() != 190 {
            let _ = PostMessageW(Some(h), WM_APP + 85, WPARAM(0), LPARAM(0));
        }
        if msg.message == WM_MOUSEWHEEL && !matches!(GetDlgCtrlID(msg.hwnd), LIST | 179 | 187) {
            page::wheel(h, msg.wParam);
            return true;
        }
        let handled = IsDialogMessageW(h, msg).as_bool();
        if handled && msg.message == WM_KEYDOWN && msg.wParam.0 == 9 {
            page::reveal(h);
        }
        handled
    })
}

pub(super) fn close() {
    if let Some(h) = window() {
        // 安全：销毁当前线程持有的非模态窗，WM_NCDESTROY 同步释放引用。
        let _ = unsafe { DestroyWindow(h) };
    }
}

/// 行号只在当前列表内有效，不跨越数据变更直接索引 Base。
fn selected(h: HWND) -> Option<String> {
    let row = unsafe { SendDlgItemMessageW(h, LIST, LB_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
    IDS.with_borrow(|ids| ids.get(row as usize).cloned())
}

fn archived_selection(h: HWND) -> Option<String> {
    // 安全：只读取同线程归档列表的选中索引，空选映射为 None。
    let row = unsafe { SendDlgItemMessageW(h, 179, LB_GETCURSEL, WPARAM(0), LPARAM(0)) }.0;
    ARCHIVE.with_borrow(|ids| ids.get(row as usize).cloned())
}

/// 两个列表都按实际插入顺序记录 ID，同名收纳盒也能正确恢复。
fn fill_list(
    h: HWND,
    control: i32,
    rows: Vec<(String, String)>,
    prior: Option<&String>,
) -> Vec<String> {
    // 安全：同步列表消息在字符串释放前复制文本。
    unsafe {
        let mut ids = Vec::new();
        let send = |msg, w, l| SendDlgItemMessageW(h, control, msg, WPARAM(w), LPARAM(l)).0;
        // 列表固定显示五行，更多条目沿用原生滚动条。
        let mut r = windows::Win32::Foundation::RECT::default();
        if let Ok(list) = GetDlgItem(Some(h), control)
            && GetClientRect(list, &mut r).is_ok()
        {
            send(LB_SETITEMHEIGHT, 0, (r.bottom / 5).max(1) as isize);
        }
        send(LB_RESETCONTENT, 0, 0);
        for (id, text) in rows {
            let text = HSTRING::from(text);
            let row = send(LB_ADDSTRING, 0, text.as_ptr() as isize);
            if row >= 0 {
                ids.insert(row as usize, id);
            }
        }
        let row = ids.iter().position(|id| Some(id) == prior).unwrap_or(0);
        send(LB_SETCURSEL, row, 0);
        ids
    }
}

/// 先生成只读快照，避免控件同步回调重入应用状态。
pub(super) fn refresh() {
    let Some(h) = window() else { return };
    let Some((rows, archived, resident, total)) = APP.with_borrow(|s| {
        let a = s.as_ref()?;
        SLOTS.set(std::array::from_fn(|i| {
            a.base.layouts[i].as_ref().map(|v| v.len())
        }));
        CONFLICT.set(a.hotkeys.id(super::HotkeyAction::Toggle).is_none());
        let rows = a
            .base
            .boxes
            .iter()
            .filter(|b| !b.archived)
            .map(|b| {
                let detail = match b.kind {
                    _ if a.paths.is_preview() => "外部文件仅记录路径",
                    crate::model::Kind::Managed => "拖入后移动到收纳盒",
                    crate::model::Kind::Mapped => "只记录原路径",
                    crate::model::Kind::Legacy => "文件和目录仅创建链接",
                };
                (
                    b.id.clone(),
                    format!("{}\t{}", b.name.replace('\t', " "), detail),
                )
            })
            .collect::<Vec<_>>();
        Some((
            rows,
            a.base
                .boxes
                .iter()
                .filter(|b| b.archived)
                .map(|b| {
                    (
                        b.id.clone(),
                        format!("{}\t{} 项", b.name.replace('\t', " "), b.items.len()),
                    )
                })
                .collect::<Vec<_>>(),
            a.base.resident,
            a.base
                .boxes
                .iter()
                .filter(|b| !b.archived)
                .map(|b| b.items.len())
                .sum::<usize>(),
        ))
    }) else {
        return;
    };
    let style = APP.with_borrow(|s| s.as_ref().unwrap().base.appearance.clone());
    let theme = style.theme;

    FOLLOW.set(style.follow);
    follow(h, style.opacity as i32);
    FROST.set(style.frosted);
    VALUES.set([
        style.opacity as i32,
        style.radius_dip.round() as i32,
        style.icon_dip as i32,
        style.border_opacity as i32,
        style.tile_opacity as i32,
    ]);
    // 范围与模型校验保持一致，程序回填不会发出滚动消息。
    unsafe {
        for (i, value) in VALUES.get().into_iter().enumerate() {
            let id = 130 + i as i32;
            // 限制图标尺寸，避免过小难以点击或超出窄盒。
            if id == 132 {
                SendDlgItemMessageW(h, id, ctl::TBM_SETRANGEMIN, WPARAM(0), LPARAM(16));
            }
            SendDlgItemMessageW(
                h,
                id,
                TBM_SETRANGEMAX,
                WPARAM(0),
                LPARAM([100, 40, 56, 100, 100][i]),
            );
            SendDlgItemMessageW(h, id, TBM_SETPOS, WPARAM(1), LPARAM(value as isize));
        }
    }
    MODE.set(theme);
    paint::backdrop(h, theme);
    let prior = selected(h);
    // 安全：同步发送控件消息，字符串在调用结束前有效。
    unsafe {
        let search = APP.with_borrow(|s| s.as_ref().is_some_and(|a| a.base.search_on_summon));
        SendDlgItemMessageW(h, 189, BM_SETCHECK, WPARAM(search as usize), LPARAM(0));
        // 托盘与设置页读取同一全局状态，保存失败后也按实际值恢复勾选。
        SendDlgItemMessageW(
            h,
            237,
            BM_SETCHECK,
            WPARAM(super::layout_locked() as usize),
            LPARAM(0),
        );
        let _ = SetDlgItemTextW(h, 118, &HSTRING::from(super::configured_hotkey()));
        for id in [163, 164, 165, 180, 181, 182, 183, 214, 215, 216, 175, 177] {
            let enabled = match id {
                163..=165 => SLOTS.get()[id - 163].is_some(),
                175 => !rows.is_empty(),
                177 => !archived.is_empty(),
                _ => ABOUT.with(|a| a.url(id).is_some()),
            };
            if let Ok(child) = GetDlgItem(Some(h), id as i32) {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(child, enabled);
            }
        }
        let title = APP.with_borrow(|s| match s.as_ref() {
            Some(a) if a.paths.is_preview() => format!("预览 · 外部拖入只建映射，共 {total} 项"),
            Some(a) if a.paths.is_sandbox() => "严格隔离 · 仅接受测试目录内的文件".into(),
            _ => format!("{} 个收纳盒    ·    {} 个项目", rows.len(), total),
        });
        let _ = SetDlgItemTextW(h, 101, &HSTRING::from(title));
        let _ = SetDlgItemTextW(
            h,
            116,
            if resident {
                w!("关闭桌面常驻")
            } else {
                w!("开启桌面常驻")
            },
        );
        let archive_prior = archived_selection(h);
        let empty = archived.is_empty();
        ARCHIVE.replace(fill_list(h, 179, archived, archive_prior.as_ref()));
        IDS.replace(fill_list(h, LIST, rows, prior.as_ref()));
        // 空归档由面板绘制，隐藏列表与恢复按钮以免截获键盘焦点。
        for id in [177, 179] {
            if let Ok(child) = GetDlgItem(Some(h), id) {
                let _ = ShowWindow(
                    child,
                    if TAB.get() == 170 && !empty {
                        SW_SHOWNA
                    } else {
                        SW_HIDE
                    },
                );
            }
        }
        for button in 111..=114 {
            if let Ok(child) = GetDlgItem(Some(h), button) {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                    child,
                    !IDS.with_borrow(Vec::is_empty),
                );
            }
        }
    }
    detail::sync(h);
    if TAB.get() == 185 {
        search(h);
    }
    paint::invalidate(h);
}

/// 先保存再显示，写盘失败时保留当前外观。圆角、热键和尺寸独立于主题。
fn save_style(apply: impl Fn(&mut crate::model::Appearance)) -> anyhow::Result<()> {
    if crate::win::drop_target::busy() {
        anyhow::bail!("正在移入，请稍后再调整外观");
    }
    let style = APP.with_borrow_mut(|s| -> anyhow::Result<_> {
        let a = s
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("应用尚未初始化"))?;
        if a.read_only {
            anyhow::bail!("配置只读");
        }
        let mut next = a.base.clone();
        apply(&mut next.appearance);
        crate::store::save(&a.paths, &next)?;
        a.base = next;
        if let Some(p) = a.preview.as_mut() {
            apply(p);
        }
        Ok(a.preview.as_ref().unwrap_or(&a.base.appearance).clone())
    })?;
    crate::ui::appearance::sync_theme(&style);
    super::refresh_styles();
    super::repaint_all_boxes();
    refresh();
    Ok(())
}

/// 主题预设仅改变材质与不透明度。
fn switch_theme(theme: Theme) -> Result<()> {
    save_style(|style: &mut crate::model::Appearance| {
        style.theme = theme;
        style.frosted = theme == Theme::Glass;
        style.opacity = match theme {
            Theme::Dark => 86,
            Theme::Light => 55,
            Theme::Glass => 50,
        };
    })
}

fn adjust(s: &mut crate::model::Appearance, id: i32, value: u8) {
    match id {
        130 => s.opacity = value,
        131 => s.radius_dip = value as f32,
        132 => s.icon_dip = value,
        133 => s.border_opacity = value,
        134 => s.tile_opacity = value,
        _ => {}
    }
}
pub(super) fn preview(s: &mut crate::model::Appearance) {
    if let Some((id, value)) = TRACK.get() {
        adjust(s, id, value);
    }
}
/// 三层不透明度实时预览，松手后才持久化，保存失败还原原值。
fn scroll(h: HWND, child: HWND, code: u32) {
    let id = unsafe { GetDlgCtrlID(child) };
    if !(130..=134).contains(&id) {
        return;
    }
    let value = unsafe { SendMessageW(child, TBM_GETPOS, None, None).0 as i32 };
    if id == 132 && TAB.get() == 190 {
        if code == ctl::TB_ENDTRACK
            && let Err(e) = detail::edit(h, 132, Some(value as u8))
        {
            message(h, &e.to_string());
        }
        return;
    }
    let mut values = VALUES.get();
    values[(id - 130) as usize] = value;
    VALUES.set(values);
    if id == 130 {
        follow(h, value);
    }
    paint::invalidate_values(h);
    if code == ctl::TB_ENDTRACK {
        TRACK.set(None);
        if let Err(e) = save_style(|style| adjust(style, id, value as u8)) {
            super::refresh_styles();
            super::repaint_all_boxes();
            refresh();
            super::notify_user(&format!("外观未保存。{e:#}"));
        }
    } else if matches!(id, 130 | 133 | 134) {
        TRACK.set(Some((id, value as u8)));
        if id == 130 {
            super::refresh_styles();
        }
        super::repaint_all_boxes();
    }
}

/// 所有修改复用盒窗及托盘已有的保存流程，目标消失时忽略过期操作。
fn action(h: HWND, cmd: usize) {
    // 嵌套消息期间允许关闭面板，不接受会覆盖当前还原结果的第二次操作。
    if super::restore_busy() && !matches!(cmd, 2 | 140 | 141) {
        return;
    }
    match cmd {
        2 | 141 => close(),
        // 安全：当前消息线程只最小化本面板，托盘和收纳盒继续运行。
        140 => unsafe {
            let _ = ShowWindow(h, SW_MINIMIZE);
        },
        120..=122 => {
            let theme = [Theme::Dark, Theme::Light, Theme::Glass][cmd - 120];
            if MODE.get() != theme
                && let Err(e) = switch_theme(theme)
            {
                message(h, &format!("主题未保存。{e:#}"));
            } else {
                message(
                    h,
                    match theme {
                        Theme::Light => "已切换到 清透雅致 风格",
                        Theme::Dark => "已切换到 暗黑曜石 风格",
                        Theme::Glass => "已切换到 全透水晶 风格",
                    },
                );
            }
        }
        185 => {
            navigate(h, 185);
            // 安全：输入焦点只交给当前面板的搜索框。
            unsafe {
                if let Ok(edit) = GetDlgItem(Some(h), 186) {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(edit));
                }
            }
        }
        188 => {
            if let Err(e) = launch_result(h) {
                message(h, &e.to_string());
            }
        }
        237 => super::handle_command(super::Command::ToggleLayoutLock),
        189 => {
            if let Err(e) = change(h, cmd) {
                refresh();
                message(h, &e.to_string());
            }
        }
        210..=213 => {
            if let Err(e) = save_style(|style| style.radius_dip = RADII[cmd - 210] as f32) {
                message(h, &e.to_string());
            }
        }
        192..=205 => {
            if let Err(e) = detail::edit(h, cmd, None) {
                message(h, &e.to_string());
            }
        }
        170..=173 | 230 => navigate(h, cmd as i32),
        // 空状态按钮直接返回大厅，不改变已启用的组件。
        234..=236 => {
            widgets::MINE.set(cmd == 235);
            page::go(h, 0);
        }
        // 每张卡片的四个按钮只更新对应插件，停用时也可预设。
        240..=259 | 261..=264 | 266..=269 | 271..=274 | 276..=279 | 281..=284 | 286..=289 | 291..=294 => {
            if let Err(e) = widgets::configure(
                cmd - 240
                    - usize::from(cmd > 260)
                    - usize::from(cmd > 265)
                    - usize::from(cmd > 270)
                    - usize::from(cmd > 275)
                    - usize::from(cmd > 280)
                    - usize::from(cmd > 285)
                    - usize::from(cmd > 290),
            ) {
                message(h, &format!("插件设置失败。{e:#}"));
            }
            widgets::labels(h);
            paint::invalidate(h);
        }
        231 | 232 | 238 | 239 | 260 | 265 | 270 | 275 | 280 | 285 | 290 | 295 => {
            if let Err(e) = widgets::toggle(widgets::index(cmd as i32)) {
                message(h, &format!("插件设置失败。{e:#}"));
            }
            widgets::labels(h);
            page::go(h, page::OFFSET.get());
        }
        233 => {
            if let Some(id) = selected(h) {
                super::run_box_action(Some(&id), false, None);
            }
        }
        110 | 160..=165 | 174..=177 => {
            if (160..=162).contains(&cmd)
                && SLOTS.get()[cmd - 160].is_some()
                && !crate::ui::boxes::confirm_action("该档位已有布局，是否用当前常驻布局覆盖？")
            {
                return;
            }
            if let Err(e) = change(h, cmd) {
                message(h, &e.to_string());
            }
        }
        178 => handle_command(Command::Recover),
        180..=183 | 214..=216 => {
            if let Some(url) = ABOUT.with(|a| a.url(cmd)) {
                // 安全：显式点击后只交给 Shell 打开对应卡片的网址或邮件地址。
                unsafe {
                    if windows::Win32::UI::Shell::ShellExecuteW(
                        Some(h),
                        w!("open"),
                        &HSTRING::from(url),
                        None,
                        None,
                        SW_SHOWNORMAL,
                    )
                    .0 as isize
                        <= 32
                    {
                        message(h, "无法打开链接，请检查默认应用");
                    }
                }
            }
        }
        136 | 137 => {
            let r = save_style(|s| {
                if cmd == 136 {
                    s.follow = !FOLLOW.get()
                } else {
                    // 恢复当前皮肤的三项不透明度，不改变图标大小和圆角。
                    [s.opacity, s.border_opacity, s.tile_opacity] = match s.theme {
                        Theme::Light => [55, 45, 25],
                        Theme::Glass => [50, 55, 67],
                        Theme::Dark => [86, 35, 25],
                    };
                }
            });
            if let Err(e) = r {
                message(h, &e.to_string());
            } else if cmd == 137 {
                message(h, "已恢复当前主题的三项默认值");
            }
        }
        111..=114 => {
            let Some(id) = selected(h) else { return };
            let Some(win) = APP.with_borrow(|s| s.as_ref()?.boxes.get(&id).copied()) else {
                return;
            };
            let Some(hwnd) = REGISTRY.with_borrow(|r| r.hwnd(win)) else {
                return;
            };
            match cmd {
                111 => open_rename_dialog(&id),
                113 => toggle_collapsed(hwnd, &id),
                _ => shape_action(hwnd, win, &id, cmd == 112),
            }
        }
        115 => handle_command(Command::ShowAll),
        116 => handle_command(Command::ToggleResident),
        117 => handle_command(Command::Recover),
        206 => {
            if let Err(e) = super::manual_snapshot() {
                super::notify_user(&format!("快照未生成。{e:#}"));
            }
        }
        207 => handle_command(Command::RestoreAll),
        209 => {
            if let Err(e) = import_witchdrawer() {
                super::notify_user(&format!("WitchDrawer 导入停止，已提交的项目会保留。{e:#}"));
            }
        }
        208 => {
            if let Err(e) = detail::file(h, true) {
                message(h, &format!("{e:#}"));
            }
        }
        118 => {
            navigate(h, 171);
            page::go(h, 99);
        }
        135 => {
            if let Err(err) = save_style(|s| s.frosted = !FROST.get()) {
                super::notify_user(&err.to_string());
            }
        }
        151 | 152 | 184 => {
            // 只有显式保存才提交热键、路径、手势和登录项，撤销仅回填草稿。
            let result = (|| -> Result<()> {
                if cmd != 152 {
                    // 提交已保存外观，避免写入另一窗口正在预览的草稿。
                    let style = APP
                        .with_borrow(|s| s.as_ref().map(|a| a.base.appearance.clone()))
                        .ok_or_else(|| anyhow::anyhow!("外观不可用"))?;
                    crate::ui::appearance::apply_options(h, &style, STARTUP.get())?;
                }
                STARTUP.set(crate::ui::appearance::load_options(h)?);
                Ok(())
            })();
            match result {
                Ok(()) => {
                    NOTICE.replace(
                        if cmd != 152 {
                            "设置已保存"
                        } else {
                            "已恢复上次保存的设置"
                        }
                        .into(),
                    );
                    message(
                        h,
                        if cmd == 152 {
                            "已撤销修改"
                        } else {
                            "设置已保存"
                        },
                    );
                }
                Err(e) => message(h, &format!("未保存 · {e}")),
            }
        }
        _ => {}
    }
}

/// 防止 Rust 异常越过系统回调边界。
unsafe extern "system" fn dialog(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    std::panic::catch_unwind(|| match msg {
        WM_INITDIALOG => {
            TAB.set(171);
            PANEL.set(Some(h));
            NOTICE.replace(String::new());
            page::init(h);
            match crate::ui::appearance::load_options(h) {
                Ok(before) => STARTUP.set(before),
                Err(e) => {
                    STARTUP.set(None);
                    super::notify_user(&e.to_string());
                }
            }
            // 安全：系统共享程序图标随模块存活。
            unsafe {
                let _ = SetWindowTextW(h, w!("DeskCaddy · 控制面板"));
                SendMessageW(
                    h,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(app_icon(true).0 as isize)),
                );
            }
            1
        }
        WM_NCHITTEST => {
            // 安全：仅将页头非按钮区域交给系统拖动，屏幕坐标支持副屏负值。
            unsafe {
                let mut pt = windows::Win32::Foundation::POINT {
                    x: l.0 as i16 as i32,
                    y: (l.0 >> 16) as i16 as i32,
                };
                let mut r = windows::Win32::Foundation::RECT {
                    right: 335,
                    bottom: 30,
                    ..Default::default()
                };
                if windows::Win32::Graphics::Gdi::ScreenToClient(h, &mut pt).as_bool()
                    && MapDialogRect(h, &mut r).is_ok()
                    && (0..r.right).contains(&pt.x)
                    && (0..r.bottom).contains(&pt.y)
                {
                    // 安全：当前对话框的消息结果按目标平台的 LONG_PTR 宽度写入。
                    SetWindowLongPtrW(
                        h,
                        WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32),
                        HTCAPTION as _,
                    );
                    return 1;
                }
            }
            0
        }
        WM_ERASEBKGND => {
            paint::background(h, w);
            1
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE | WM_CAPTURECHANGED => {
            page::pointer(h, msg, l) as isize
        }
        WM_MOUSEWHEEL => {
            page::wheel(h, w);
            1
        }
        WM_VSCROLL => {
            page::bar(h, w);
            1
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            paint::field(w, unsafe { GetDlgCtrlID(HWND(l.0 as _)) == 16 })
        }
        WM_HSCROLL if l.0 != 0 => {
            scroll(h, HWND(l.0 as _), w.0 as u32 & 0xffff);
            1
        }
        WM_NOTIFY if l.0 != 0 => unsafe {
            // 仅在滑杆预绘制阶段接管画面，命中和键盘行为仍交由系统。
            let hdr = &*(l.0 as *const ctl::NMHDR);
            if hdr.code == ctl::NM_CUSTOMDRAW && (130..=134).contains(&hdr.idFrom) {
                let info = &*(l.0 as *const ctl::NMCUSTOMDRAW);
                if info.dwDrawStage == ctl::CDDS_PREPAINT {
                    paint::slider(info);
                    // 安全：当前对话框的消息结果按目标平台的 LONG_PTR 宽度写入。
                    SetWindowLongPtrW(
                        h,
                        WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32),
                        ctl::CDRF_SKIPDEFAULT as _,
                    );
                    return 1;
                }
            }
            0
        },
        WM_CTLCOLORDLG | WM_CTLCOLORLISTBOX => {
            paint::brush(w, (msg == WM_CTLCOLORLISTBOX).then_some(HWND(l.0 as _)))
        }
        WM_DRAWITEM if l.0 != 0 => {
            // 安全：系统只在消息期间提供有效的绘制结构，不保存其中的句柄。
            unsafe {
                paint::draw(&*(l.0 as *const windows::Win32::UI::Controls::DRAWITEMSTRUCT));
            }
            1
        }
        WM_COMMAND => {
            let (id, code) = (w.0 & 0xffff, w.0 >> 16);
            if id == 186 && code == EN_CHANGE as usize {
                search(h);
            }
            if id == 187 && code == LBN_DBLCLK as usize {
                action(h, 188);
            }
            if id == 190
                && code == LBN_DBLCLK as usize
                && let Err(e) = detail::file(h, false)
            {
                message(h, &e.to_string());
            }
            // 选中项改变时同步更新底部操作区标题。
            if w.0 & 0xffff == LIST as usize && w.0 >> 16 == LBN_SELCHANGE as usize {
                navigate(h, 190);
            }
            // 自绘按钮的焦点通知不能当成点击，否则键盘导航会误切换主题。
            if w.0 >> 16 == BN_CLICKED as usize {
                action(h, w.0 & 0xffff);
            }
            1
        }
        WM_SETTINGCHANGE | WM_DPICHANGED => {
            // 系统透明开关变化后更新背景，默认过程继续处理 DPI 布局。
            paint::backdrop(h, MODE.get());
            if msg == WM_DPICHANGED {
                unsafe {
                    let _ = PostMessageW(Some(h), WM_APP + 83, WPARAM(0), LPARAM(0));
                }
            }
            paint::invalidate(h);
            0
        }
        m if m == WM_APP + 83 => {
            page::go(h, page::OFFSET.get());
            detail::sync(h);
            1
        }
        m if m == WM_APP + 84 => {
            detail::request_icons(h);
            detail::invalidate_thumb(h);
            1
        }
        m if m == WM_APP + 85 => {
            if TAB.get() != 190 && selected(h).is_some() {
                navigate(h, 190);
            }
            1
        }
        WM_DESTROY => {
            detail::detach();
            0
        }
        WM_CLOSE => {
            close();
            1
        }
        WM_NCDESTROY => {
            if TRACK.take().is_some() {
                super::refresh_styles();
                super::repaint_all_boxes();
            }
            paint::release();
            TEMP_SEARCH.set(false);
            PANEL.set(None);
            IDS.with_borrow_mut(Vec::clear);
            0
        }
        _ => 0,
    })
    .unwrap_or(0)
}

// 原项目署名来自用户提供的关于页，独立于 DeskCaddy 的本地开发者配置。
const SOURCE_EMAIL: &str = "witchscottishfoldcat@gmail.com";
const SOURCE_SITE: &str = "https://www.witchcat.cn";
const SOURCE_REPO: &str = "https://github.com/witchscottishfoldcat/WitchDrawer";

/// 本项目优先读取可执行文件旁的本地配置，未配置的网址不跳转。
#[derive(serde::Deserialize, Default, Clone)]
#[serde(default)]
struct About {
    author: String,
    email: String,
    website: String,
    license: String,
    repository: String,
    sponsor: String,
    note: String,
}
impl About {
    fn load() -> Self {
        std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::read(p.with_file_name("about.json")).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| {
                serde_json::from_str(include_str!("../../../assets/about.json")).unwrap_or_default()
            })
    }
    fn url(&self, id: usize) -> Option<String> {
        let text = match id {
            180 if self.email.contains('@') => return Some(format!("mailto:{}", self.email)),
            181 => &self.repository,
            182 => &self.sponsor,
            183 => &self.website,
            214 => return Some(format!("mailto:{SOURCE_EMAIL}")),
            215 => return Some(SOURCE_SITE.to_owned()),
            216 => return Some(SOURCE_REPO.to_owned()),
            _ => return None,
        };
        text.starts_with("https://").then(|| text.clone())
    }
}
/// 与还原操作互斥。弹窗期间释放应用借用，部分成功也同步已提交的盒子。
fn import_witchdrawer() -> Result<()> {
    use anyhow::Context;
    let _guard = super::actions::Guard::enter()?;
    let (paths, mut base) = APP.with_borrow(|slot| {
        let app = slot.as_ref().filter(|a| !a.read_only && !a.paths.is_preview())?;
        Some((app.paths.clone(), app.base.clone()))
    }).context("只读或预览模式无法导入")?;
    let plan = crate::witchdrawer::scan(&paths, &base)?;
    if !crate::ui::boxes::confirm_action(&plan.preview()) {
        return Ok(());
    }
    let old = base.boxes.len();
    let result = plan.apply(&paths, &mut base, super::place_new_box, crate::ui::appearance::backup_decision);
    let new_ids: Vec<_> = base.boxes[old..].iter().map(|b| b.id.clone()).collect();
    let changed = APP.with_borrow_mut(|slot| -> Result<Vec<String>> {
        let app = slot.as_mut().context("应用已退出")?;
        let mut changed = Vec::new();
        for state in base.boxes {
            if let Some(current) = app.base.box_mut(&state.id) {
                if current.items != state.items {
                    current.items = state.items;
                    changed.push(state.id);
                }
            } else {
                app.base.boxes.push(state);
            }
        }
        Ok(changed)
    })?;
    let mut warnings = Vec::new();
    for id in new_ids {
        if let Err(e) = super::open_box_window(&id) {
            warnings.push(format!("盒子已保存，打开窗口失败：{e:#}"));
        }
    }
    for id in changed {
        super::queue_paint(&id);
    }
    super::refresh_styles();
    super::update_layers(false);
    refresh();
    let (summary, mut rows) = result?;
    rows.extend(warnings);
    crate::ui::recovery::report("WitchDrawer 导入结果", summary, rows)
}

fn message(h: HWND, text: &str) {
    // 安全：同步设置当前面板的页头状态，系统复制文本。
    unsafe {
        let _ = SetDlgItemTextW(h, 101, &HSTRING::from(text));
    }
    paint::invalidate(h);
}
fn navigate(h: HWND, tab: i32) {
    // 切页只更新当前页数据。侧栏、滑杆和背景材质沿用上一次业务刷新结果。
    TAB.set(tab);
    if tab == 230 {
        widgets::MINE.set(false);
        widgets::labels(h);
    }
    detail::sync(h);
    if tab == 185 {
        search(h);
    }
    // 先准备好详情和搜索数据，再统一布局并重绘，避免显示旧盒的内容。
    page::go(h, 0);
}
/// 面板和全局快捷键共用同一提交入口，不改变文件索引、归档和磁吸组合。
pub(super) fn scene(slot: usize, record: bool) -> Result<()> {
    use anyhow::{Context, ensure};
    ensure!(
        !crate::win::drop_target::busy() && TRACK.get().is_none(),
        "正在操作，请稍后切换"
    );
    widgets::flush_note()?;
    super::finish_all_folds();
    let items = APP.with_borrow_mut(|s| -> Result<_> {
        let a = s.as_mut().context("应用不可用")?;
        ensure!(!a.read_only, "配置只读");
        ensure!(!a.session.summoning(), "请先结束临时唤出");
        let mut next = a.base.clone();
        let mut items = None;
        let style = &mut next.appearance;
        if record {
            let boxes = next.boxes.iter().filter(|b| !b.archived);
            next.layouts[slot] = Some(
                boxes
                    .clone()
                    .map(|b| (b.id.clone(), b.layout.clone()))
                    .collect(),
            );
            next.scenes[slot] = Some(crate::model::DesktopScene {
                opacity: [style.opacity, style.border_opacity, style.tile_opacity],
                hidden: boxes.map(|b| (b.id.clone(), b.hidden)).collect(),
                resident: next.resident,
                positions: next.magnets.positions.clone(),
                widgets: std::array::from_fn(widgets::capture),
            });
        } else {
            let saved = next.layouts[slot].as_ref().context("该档位尚未记录")?;
            let extra = next.scenes[slot].as_ref();
            for b in next.boxes.iter_mut().filter(|b| !b.archived) {
                if let Some(l) = saved.get(&b.id) {
                    b.layout = l.clone();
                    if let Some(hidden) = extra.and_then(|x| x.hidden.get(&b.id)) {
                        b.hidden = *hidden;
                    }
                }
            }
            if let Some(x) = extra {
                ensure!(x.opacity.iter().all(|v| *v <= 100), "场景透明度无效");
                [style.opacity, style.border_opacity, style.tile_opacity] = x.opacity;
                next.resident = x.resident;
                next.magnets.positions = x.positions.clone();
                items = Some(x.widgets.clone());
            }
        }
        crate::store::save_with_records(&a.paths, &a.base, &next, |tx| {
            if let Some(v) = &items {
                widgets::persist_scene(tx, v)?;
            }
            Ok(())
        })?;
        if !record {
            a.auto_hidden.clear();
            if let Some(p) = a.preview.as_mut() {
                p.opacity = next.appearance.opacity;
                p.border_opacity = next.appearance.border_opacity;
                p.tile_opacity = next.appearance.tile_opacity;
            }
        }
        a.base = next;
        Ok(items)
    })?;
    if !record {
        super::refresh_styles();
        super::update_layers(true);
        if let Some(v) = items {
            widgets::apply_scene(&v).context("场景已保存，组件刷新失败")?;
        }
    }
    refresh();
    if let Some(h) = window() {
        widgets::labels(h);
    }
    Ok(())
}

/// 布局、归档与新建都先写入配置副本，保存失败不发布改动。
fn change(h: HWND, cmd: usize) -> Result<()> {
    use crate::model::Kind;
    use anyhow::{Context, ensure};
    ensure!(!crate::win::drop_target::busy(), "正在移入，请稍后操作");
    if (160..=165).contains(&cmd) {
        let slot = (cmd - 160) % 3;
        let record = cmd < 163;
        scene(slot, record)?;
        message(
            h,
            &format!(
                "已{}场景 {}",
                if record { "记录" } else { "切换到" },
                slot + 1
            ),
        );
        return Ok(());
    }
    let selection = if cmd == 177 {
        archived_selection(h)
    } else {
        selected(h)
    };
    super::finish_all_folds();
    let mut created = None;
    let mut text = String::new();
    APP.with_borrow_mut(|s| -> Result<()> {
        let a = s.as_mut().context("应用不可用")?;
        ensure!(!a.read_only, "配置只读");
        let mut next = a.base.clone();
        match cmd {
            110 | 174 | 176 => {
                let (kind, name) = match cmd {
                    174 => (Kind::Mapped, "映射收纳盒"),
                    176 => (Kind::Managed, "普通收纳盒"),
                    _ => (Kind::Legacy, "快捷方式盒"),
                };
                let mut title = name.to_owned();
                let mut n = 1;
                while next.boxes.iter().any(|b| b.name == title) {
                    n += 1;
                    title = format!("{name} {n}");
                }
                let id = next.create_box(&title)?;
                let size = next.appearance.icon_dip;
                let b = next.box_mut(&id).unwrap();
                b.kind = kind;
                // 新盒初始布局统一为两行八列，不重置已有盒子。
                b.fixed_grid = true;
                detail::resize_grid(b, size, 8, 2);
                super::place_new_box(&mut next, &id)?;
                created = Some(id);
                text = format!("已新建 {title}");
            }
            189 => {
                next.search_on_summon = !next.search_on_summon;
                text = "已更新热键唤出方式".into();
            }
            175 | 177 => {
                let b = next
                    .box_mut(selection.as_deref().context("请先选择收纳盒")?)
                    .context("收纳盒不存在")?;
                ensure!(b.archived == (cmd == 177), "收纳盒状态已变化，请重新选择");
                b.archived = cmd == 175;
                text = format!(
                    "{} {}",
                    if b.archived { "已归档" } else { "已恢复" },
                    b.name
                );
            }
            _ => return Ok(()),
        }
        crate::store::save(&a.paths, &next)?;
        a.base = next;
        Ok(())
    })?;
    if let Some(id) = created.as_ref() {
        super::open_box_window(id)?;
        super::refresh_styles();
    }
    super::update_layers(false);
    refresh();
    if created.is_some() || cmd == 177 {
        let id = created.or(selection);
        if let Some(row) = IDS.with_borrow(|v| v.iter().position(|s| Some(s) == id.as_ref())) {
            // 安全：列表已按稳定 ID 刷新，选择本次创建或恢复的行。
            unsafe {
                SendDlgItemMessageW(h, LIST, LB_SETCURSEL, WPARAM(row), LPARAM(0));
            }
            // 新盒创建成功后直接打开其文件页。
            navigate(h, 190);
        }
    }
    message(h, &text);
    Ok(())
}

/// 跟随模式保留文字可读性下限，关闭时恢复完全不透明。
fn follow(h: HWND, value: i32) {
    // 安全：只修改当前线程创建的控制面板，保留其它扩展样式。
    unsafe {
        let ex = GetWindowLongW(h, GWL_EXSTYLE);
        let layered = WS_EX_LAYERED.0 as i32;
        if FOLLOW.get() {
            if ex & layered == 0 {
                SetWindowLongW(h, GWL_EXSTYLE, ex | layered);
            }
            let _ = SetLayeredWindowAttributes(
                h,
                Default::default(),
                (180 + value * 75 / 100) as u8,
                LWA_ALPHA,
            );
        } else if ex & layered != 0 {
            SetWindowLongW(h, GWL_EXSTYLE, ex & !layered);
        }
    }
}

/// 搜索仅使用常驻索引，不遍历文件系统，结果按稳定 ID 再次确认。
fn search(h: HWND) {
    // 安全：列表和编辑框仅由当前对话框线程同步更新。
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetDlgItemTextW(h, 186, &mut buf);
        let q = String::from_utf16_lossy(&buf[..n as usize]).to_lowercase();
        let rows = APP.with_borrow(|s| {
            let mut rows = Vec::new();
            if let Some(a) = s.as_ref() {
                for b in a.base.boxes.iter().filter(|b| !b.archived) {
                    for it in &b.items {
                        let label = format!("{}    ·    {}", it.name, b.name);
                        if label.to_lowercase().contains(q.trim()) {
                            rows.push((it.id.clone(), label));
                        }
                    }
                }
            }
            rows
        });
        SendDlgItemMessageW(h, 187, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        let mut ids = Vec::new();
        for (id, label) in rows {
            let text = HSTRING::from(label);
            if SendDlgItemMessageW(
                h,
                187,
                LB_ADDSTRING,
                WPARAM(0),
                LPARAM(text.as_ptr() as isize),
            )
            .0 >= 0
            {
                ids.push(id);
            }
        }
        SendDlgItemMessageW(h, 187, LB_SETCURSEL, WPARAM(0), LPARAM(0));
        // 无匹配时不允许回车误开上次结果。
        if let Ok(button) = GetDlgItem(Some(h), 188) {
            let _ =
                windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(button, !ids.is_empty());
        }
        RESULTS.replace(ids);
        paint::invalidate(h);
    }
}
fn launch_result(h: HWND) -> Result<()> {
    use anyhow::Context;
    // 安全：同步读取当前对话框列表的选择。
    let row = unsafe { SendDlgItemMessageW(h, 187, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0 };
    let id = RESULTS
        .with_borrow(|v| v.get(row as usize).cloned())
        .context("没有匹配的项目")?;
    APP.with_borrow(|s| {
        let a = s.as_ref().context("应用不可用")?;
        let item = a
            .base
            .boxes
            .iter()
            .filter(|b| !b.archived)
            .flat_map(|b| &b.items)
            .find(|it| it.id == id)
            .context("条目发生变化")?;
        a.icons
            .as_ref()
            .context("Shell 不可用")?
            .open(crate::win::shell::Open {
                item: item.clone(),
                token: a.session.summon_token(),
            })
    })
}
/// 只收回由热键临时创建的面板，不关闭用户原本打开的设置。
pub(super) fn quick(enter: bool) {
    if !enter {
        if TEMP_SEARCH.take() {
            close();
        }
        return;
    }
    let fresh = window().is_none();
    if open().is_ok()
        && let Some(h) = window()
    {
        TEMP_SEARCH.set(fresh);
        action(h, 185);
    }
}

#[cfg(test)]
mod panel_layout_tests {
    #[test]
    fn fix_panel_tab_switch() -> anyhow::Result<()> {
        use crate::{session::Paths, win::host::Host};
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        host.show_panel()?;
        let h = super::window().unwrap();
        let before = super::paint::BACKDROP_CALLS.get();
        for tab in [170, 172, 173, 190, 171] {
            super::navigate(h, tab);
            assert_eq!(super::TAB.get(), tab);
            // 安全：仅检查隔离测试宿主拥有的面板子控件。
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::*;
                assert_eq!(
                    IsWindowVisible(GetDlgItem(Some(h), 190)?).as_bool(),
                    tab == 190
                );
            }
        }
        assert_eq!(
            super::paint::BACKDROP_CALLS.get(),
            before,
            "切页不应重新设置 DWM 背景"
        );
        Ok(())
    }
    // 在原生面板上检查设置页滚动后的按钮和相邻点击区域。
    #[test]
    fn witchdrawer_panel_button() -> anyhow::Result<()> {
        use windows::Win32::{Foundation::RECT, UI::WindowsAndMessaging::*};
        let root = tempfile::tempdir()?;
        let paths = crate::session::Paths::sandbox(root.path())?;
        let host = crate::win::host::Host::launch(&paths)?;
        host.show_panel()?;
        let h = super::window().unwrap();
        super::navigate(h, 171);
        super::page::go(h, 300);
        // 安全：只查询当前隔离窗口拥有的控件。
        unsafe {
            let bounds = |id| -> anyhow::Result<RECT> {
                let child = GetDlgItem(Some(h), id)?;
                assert!(IsWindowVisible(child).as_bool());
                let mut rect = RECT::default();
                GetWindowRect(child, &mut rect)?;
                Ok(rect)
            };
            let r = bounds(209)?;
            assert!(bounds(117)?.right < r.left && r.right < bounds(175)?.left);
            assert!(r.bottom > r.top && r.right > r.left);
            super::navigate(h, 172);
            assert!(!IsWindowVisible(GetDlgItem(Some(h), 209)?).as_bool());
        }
        Ok(())
    }
    const RC: &str = include_str!("../../../assets/DeskCaddy.rc");

    #[test]
    fn source_contacts_are_independent() {
        let local = super::About {
            email: "owner@example.com".into(),
            repository: "https://example.com/local".into(),
            ..Default::default()
        };
        assert_eq!(local.url(180).as_deref(), Some("mailto:owner@example.com"));
        assert_eq!(local.url(181).as_deref(), Some("https://example.com/local"));
        assert_eq!(
            local.url(214).as_deref(),
            Some("mailto:witchscottishfoldcat@gmail.com")
        );
        assert_eq!(local.url(215).as_deref(), Some("https://www.witchcat.cn"));
        assert_eq!(
            local.url(216).as_deref(),
            Some("https://github.com/witchscottishfoldcat/WitchDrawer")
        );
        assert!(local.url(183).is_none());
    }

    #[test]
    fn archive_has_independent_selection() {
        assert!(RC.contains("179, \"ListBox\""));
    }

    #[test]
    fn files_reserve_space_for_custom_thumb() {
        let row = RC.lines().find(|s| s.contains("190, \"ListBox\"")).unwrap();
        let fields: Vec<_> = row.split(',').map(str::trim).collect();
        let style = u32::from_str_radix(&fields[3][2..], 16).unwrap();
        assert_eq!(style & super::WS_VSCROLL.0, 0);
        let x = fields[4].parse::<i32>().unwrap();
        assert!(x + fields[6].parse::<i32>().unwrap() <= 450);
        assert!(fields[7].parse::<i32>().unwrap() >= 80);
    }
}
