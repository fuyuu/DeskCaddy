//! 单实例设置窗与备份失败决策。滑块只预览，明确应用后才提交。

use crate::backup::{Decision, Failure};
use crate::{model::Appearance, win::host};
use anyhow::{Result, bail};
use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use windows::UI::ViewManagement::UISettings;
use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, COLOR_BTNFACE, CreateFontW, DEFAULT_CHARSET, DeleteObject, GetSysColorBrush,
    HFONT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Controls::{
    ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TBM_SETPOS, TBM_SETRANGEMAX,
    TBS_NOTICKS, TRACKBAR_CLASSW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const CLASS: PCWSTR = w!("DeskCaddy.Appearance");
const APPLY: i32 = 1;
const CANCEL: i32 = 2;
const OPACITY: i32 = 10;
const RADIUS: i32 = 11;
const FROST: i32 = 12;
const OPACITY_LABEL: i32 = 13;
const RADIUS_LABEL: i32 = 14;
const STATUS: i32 = 15;
const HOTKEY: i32 = 16;
const BACKUP_DIR: i32 = 19;
const DESKTOP_GESTURE: i32 = 22;
const STARTUP: i32 = 23;
/// 当前绑定未单独导出轨道条的取值消息，原生定义为 WM_USER + 0。
const TBM_GETPOS: u32 = WM_USER;

thread_local! {
    /// 打开设置时读取的自启状态。不可用时不向注册表提交任何请求。
    static STARTUP_BEFORE:Cell<Option<bool>>=const {Cell::new(None)};
    // 与盒窗共用 UI 线程，独立于临时唤出会话。
    static WINDOW: Cell<Option<HWND>> = const { Cell::new(None) };
    static FONT: Cell<Option<HFONT>> = const { Cell::new(None) };
}

/// 应用内高斯模糊不依赖系统亚克力，仍为高对比度用户保留清晰底色。
pub(crate) fn blur_allowed() -> bool {
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    let mut info = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as _,
        ..Default::default()
    };
    // 安全：结构体大小与输出缓冲一致，只读查询，不保留返回指针。
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some((&raw mut info).cast()),
            Default::default(),
        )
        .is_ok()
            && info.dwFlags.0 & HCF_HIGHCONTRASTON.0 == 0
    }
}

/// 仅面板的系统亚克力材质使用系统透明度策略。
pub(crate) fn effects_enabled() -> bool {
    let mut value = 1u32;
    let mut bytes = size_of::<u32>() as u32;
    // 安全：限定 DWORD 类型，输出空间为 4 字节，读取失败时交由系统 API 判断。
    let key = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut bytes),
        )
    };
    (!key.is_ok() || value != 0)
        && UISettings::new()
            .and_then(|s| s.AdvancedEffectsEnabled())
            .unwrap_or(false)
}

/// 已存在时仅激活，不能以持久化值覆盖正在调整的滑块。
pub(crate) fn open(style: &Appearance) -> Result<()> {
    // 安全：所有窗口、控件和字体仅在创建它们的 UI 线程操作。
    unsafe {
        if let Some(hwnd) = WINDOW.get() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            return Ok(());
        }
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        })
        .ok()?;
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0
            && windows::Win32::Foundation::GetLastError() != ERROR_CLASS_ALREADY_EXISTS
        {
            bail!("无法注册外观设置窗");
        }
        let hwnd = CreateWindowExW(
            Default::default(),
            CLASS,
            w!("DeskCaddy · 外观、快捷键与备份"),
            WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            440,
            350,
            None,
            None,
            Some(instance),
            None,
        )?;
        WINDOW.set(Some(hwnd));
        if let Err(err) = controls(hwnd, style) {
            let _ = DestroyWindow(hwnd);
            return Err(err);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

/// 控件使用同一套 DIP 布局和中文界面字体，滑块支持键盘及鼠标连续调节。
fn controls(hwnd: HWND, style: &Appearance) -> Result<()> {
    // 安全：父窗口已创建，所有控件文本为静态宽字符串，菜单参数存放子控件编号。
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let px = |dip: i32| (dip * dpi as i32 + 48) / 96;
        let mut size = RECT {
            right: px(432),
            bottom: px(556),
            ..Default::default()
        };
        AdjustWindowRectExForDpi(
            &mut size,
            WS_CAPTION | WS_SYSMENU,
            false,
            Default::default(),
            dpi,
        )?;
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            size.right - size.left,
            size.bottom - size.top,
            SWP_NOMOVE | SWP_NOZORDER,
        )?;
        let font = CreateFontW(
            -px(15),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            Default::default(),
            Default::default(),
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        );
        if !font.is_invalid() {
            FONT.set(Some(font));
        }
        let slider = WS_TABSTOP | WINDOW_STYLE(TBS_NOTICKS);
        let items = [
            (
                OPACITY_LABEL,
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                24,
                18,
                384,
                23,
            ),
            (OPACITY, TRACKBAR_CLASSW, w!(""), slider, 18, 46, 396, 32),
            (
                RADIUS_LABEL,
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                24,
                88,
                384,
                23,
            ),
            (RADIUS, TRACKBAR_CLASSW, w!(""), slider, 18, 116, 396, 32),
            (
                FROST,
                w!("BUTTON"),
                w!("启用磨砂玻璃背景"),
                WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                24,
                162,
                384,
                26,
            ),
            (
                17,
                w!("STATIC"),
                w!("唤出快捷键"),
                WINDOW_STYLE(0),
                24,
                205,
                100,
                26,
            ),
            (
                HOTKEY,
                w!("EDIT"),
                w!(""),
                WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                130,
                202,
                278,
                28,
            ),
            (
                18,
                w!("STATIC"),
                w!("输入组合，如 Ctrl+Alt+Space 或 Ctrl+Shift+K"),
                WINDOW_STYLE(0),
                24,
                240,
                384,
                26,
            ),
            (
                20,
                w!("STATIC"),
                w!("备份目录"),
                WINDOW_STYLE(0),
                24,
                278,
                100,
                26,
            ),
            (
                BACKUP_DIR,
                w!("EDIT"),
                w!(""),
                WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                130,
                275,
                278,
                28,
            ),
            (
                21,
                w!("STATIC"),
                w!("填入已有文件夹的完整路径，留空恢复默认目录。"),
                WINDOW_STYLE(0),
                24,
                313,
                384,
                26,
            ),
            (
                DESKTOP_GESTURE,
                w!("BUTTON"),
                w!("常驻时双击桌面空白处隐藏或显示收纳盒"),
                WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                24,
                348,
                384,
                26,
            ),
            (
                STARTUP,
                w!("BUTTON"),
                w!("当前用户登录时启动 DeskCaddy"),
                WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                24,
                384,
                384,
                26,
            ),
            (
                STATUS,
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                24,
                432,
                384,
                56,
            ),
            (
                APPLY,
                w!("BUTTON"),
                w!("应用"),
                WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                216,
                500,
                90,
                34,
            ),
            (
                CANCEL,
                w!("BUTTON"),
                w!("取消"),
                WS_TABSTOP,
                318,
                500,
                90,
                34,
            ),
        ];
        for (id, class, caption, flags, x, y, width, height) in items {
            let child = CreateWindowExW(
                Default::default(),
                class,
                caption,
                WS_CHILD | WS_VISIBLE | flags,
                px(x),
                px(y),
                px(width),
                px(height),
                Some(hwnd),
                Some(HMENU(id as *mut _)),
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?;
            if !font.is_invalid() {
                SendMessageW(
                    child,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
    }
    for (id, max, value) in [
        (OPACITY, 100, style.opacity as isize),
        (RADIUS, 40, style.radius_dip.round() as isize),
    ] {
        send(hwnd, id, TBM_SETRANGEMAX, 0, max)?;
        send(hwnd, id, TBM_SETPOS, 1, value)?;
    }
    send(hwnd, FROST, BM_SETCHECK, style.frosted as usize, 0)?;
    STARTUP_BEFORE.set(load_options(hwnd)?);
    read_controls(hwnd)?;
    Ok(())
}

/// 面板与托盘共用设置字段，分别保留各自打开时的自启状态。
pub(crate) fn load_options(hwnd: HWND) -> Result<Option<bool>> {
    // 只在应用时提交用户主动更改的值。读取失败或隔离模式禁用开关。
    let startup = host::configured_startup();
    let before = startup.as_ref().ok().copied().flatten();
    label(hwnd, STARTUP, "登录启动");
    if let Some(checked) = before {
        send(hwnd, STARTUP, BM_SETCHECK, checked as usize, 0)?;
    } else {
        let text = match startup {
            Ok(_) => "登录启动（隔离模式不可用）".to_owned(),
            Err(err) => format!("登录启动不可用：{err}"),
        };
        label(hwnd, STARTUP, &text);
        // 安全：只禁用本设置窗口创建的复选框。
        unsafe {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                GetDlgItem(Some(hwnd), STARTUP)?,
                false,
            );
        }
    }
    // 预览不安装钩子，只有保存设置后才变更监听状态。
    send(
        hwnd,
        DESKTOP_GESTURE,
        BM_SETCHECK,
        host::configured_gesture() as usize,
        0,
    )?;
    // 键入内容只作为草稿，取消时不改变已注册的组合。
    send(
        hwnd,
        HOTKEY,
        windows::Win32::UI::Controls::EM_SETLIMITTEXT,
        48,
        0,
    )?;
    label(hwnd, HOTKEY, &host::configured_hotkey());
    // 输入和回显均保留 Windows 原生宽字符，不借用用户桌面的目录选择器。
    send(
        hwnd,
        BACKUP_DIR,
        windows::Win32::UI::Controls::EM_SETLIMITTEXT,
        32767,
        0,
    )?;
    label(hwnd, BACKUP_DIR, "");
    if let Some(root) = host::configured_backup() {
        let text: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
        // 安全：编辑框属于本设置窗，同步写入期间宽字符缓冲区保持有效。
        unsafe {
            SetWindowTextW(GetDlgItem(Some(hwnd), BACKUP_DIR)?, PCWSTR(text.as_ptr()))?;
        }
    }
    Ok(before)
}
/// 所有输入经同一校验和事务提交，失败时保留编辑内容。
pub(crate) fn apply_options(hwnd: HWND, style: &Appearance, before: Option<bool>) -> Result<()> {
    let mut text = [0u16; 49];
    // 安全：读取当前对话框的编辑控件，数组容量包含末尾空字符。
    let len = unsafe { GetWindowTextW(GetDlgItem(Some(hwnd), HOTKEY)?, &mut text) };
    let checked = send(hwnd, STARTUP, BM_GETCHECK, 0, 0)? == 1;
    let startup = before.filter(|before| *before != checked).map(|_| checked);
    host::commit_settings(
        style,
        &String::from_utf16_lossy(&text[..len as usize]),
        backup_input(hwnd)?.as_deref(),
        send(hwnd, DESKTOP_GESTURE, BM_GETCHECK, 0, 0)? == 1,
        startup,
    )
}

/// 只在应用设置时读取备份目录；清空表示恢复当前环境的默认位置。
fn backup_input(hwnd: HWND) -> Result<Option<PathBuf>> {
    let mut text = vec![0u16; 32768];
    // 安全：编辑框属于当前设置窗，切片长度包含末尾零字符。
    let len = unsafe { GetWindowTextW(GetDlgItem(Some(hwnd), BACKUP_DIR)?, &mut text) };
    if len == 0 {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(OsString::from_wide(
        &text[..len as usize],
    ))))
}

/// 只有明确按下“继续”才跳过当前这一份，关闭、Esc 和创建失败均视为取消。
fn decision(button: MESSAGEBOX_RESULT) -> Decision {
    match button {
        IDTRYAGAIN => Decision::Retry,
        IDCONTINUE => Decision::Skip,
        _ => Decision::Cancel,
    }
}

/// 决策框在 UI 线程同步显示，默认按钮为取消，不记录跨条目的选择。
pub(crate) fn backup_decision(failure: &Failure<'_>) -> Decision {
    let content = format!(
        "无法备份 {}\n备份目录：{}\n原因：{:#}\n\n取消：停止本次移入，保留原件。\n重试：重新连接备份盘后再试。\n继续：仅本次跳过备份，此项将没有备份副本。",
        failure.source.display(),
        failure.root.display(),
        failure.error
    );
    let text: Vec<u16> = content.encode_utf16().chain([0]).collect();
    // 安全：消息框仅限制当前 UI 线程，宽字符文本在用户完成选择前持续有效。
    decision(unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            w!("DeskCaddy · 备份失败"),
            MB_CANCELTRYCONTINUE | MB_ICONWARNING | MB_TASKMODAL | MB_DEFBUTTON1,
        )
    })
}

/// 同步读写当前设置窗的标准控件，不传递指针。
fn send(hwnd: HWND, id: i32, msg: u32, w: usize, l: isize) -> Result<isize> {
    // 安全：子窗口通过本窗控件编号查找，消息参数均为整数。
    unsafe {
        Ok(SendMessageW(
            GetDlgItem(Some(hwnd), id)?,
            msg,
            Some(WPARAM(w)),
            Some(LPARAM(l)),
        )
        .0)
    }
}

/// 实时显示数值与降级原因。
fn label(hwnd: HWND, id: i32, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // 安全：同步设置文字，带终止符的缓冲区在返回前有效。
    unsafe {
        if let Ok(child) = GetDlgItem(Some(hwnd), id) {
            let _ = SetWindowTextW(child, PCWSTR(wide.as_ptr()));
        }
    }
}

pub(crate) fn status(message: &str) {
    if let Some(hwnd) = WINDOW.get() {
        label(
            hwnd,
            STATUS,
            if message.is_empty() {
                "外观同步预览，快捷键和备份目录在应用后生效。"
            } else {
                message
            },
        );
    }
}

/// 滑动过程中直接读取当前位置，不依赖滚动消息附带的旧值。
fn read_controls(hwnd: HWND) -> Result<Appearance> {
    let opacity = send(hwnd, OPACITY, TBM_GETPOS, 0, 0)? as u8;
    let radius = send(hwnd, RADIUS, TBM_GETPOS, 0, 0)?;
    let frosted = send(hwnd, FROST, BM_GETCHECK, 0, 0)? == 1;
    label(hwnd, OPACITY_LABEL, &format!("背景不透明度    {opacity}%"));
    label(hwnd, RADIUS_LABEL, &format!("圆角半径    {radius} DIP"));
    Ok(Appearance {
        opacity,
        radius_dip: radius as f32,
        frosted,
        ..host::active_style().unwrap_or_default()
    })
}

/// 面板调整后同步外观控件，保留未提交的路径和热键。
pub(crate) fn sync_theme(style: &Appearance) {
    if let Some(h) = WINDOW.get() {
        let _ = send(h, OPACITY, TBM_SETPOS, 1, style.opacity as isize);
        let _ = send(h, RADIUS, TBM_SETPOS, 1, style.radius_dip.round() as isize);
        label(
            h,
            RADIUS_LABEL,
            &format!("圆角半径    {} DIP", style.radius_dip.round()),
        );
        let _ = send(h, FROST, BM_SETCHECK, style.frosted as usize, 0);
        label(
            h,
            OPACITY_LABEL,
            &format!("背景不透明度    {}%", style.opacity),
        );
    }
}

/// 仅将设置窗及其子控件的消息交给系统处理键盘导航。
pub(crate) fn translate(msg: &MSG) -> bool {
    // 安全：消息由宿主循环提供，设置窗销毁后会立即清除句柄。
    WINDOW.get().is_some_and(|hwnd| unsafe {
        (msg.hwnd == hwnd || IsChild(hwnd, msg.hwnd).as_bool())
            && IsDialogMessageW(hwnd, msg).as_bool()
    })
}

/// 关闭按钮、取消和程序退出统一经由销毁消息撤销预览。
pub(crate) fn close() {
    if let Some(hwnd) = WINDOW.get() {
        // 安全：该句柄由本线程创建，并在销毁回调中移除。
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

/// 在隔离实例中操作原生控件，验证复用窗口和取消回滚。
#[cfg(test)]
pub(crate) fn test_dialog(style: &Appearance) -> Result<()> {
    // 由宿主的托盘命令打开，避免绕过命令分发。
    let hwnd = WINDOW.get().unwrap();
    send(hwnd, OPACITY, TBM_SETPOS, 1, style.opacity as isize)?;
    send(hwnd, RADIUS, TBM_SETPOS, 1, style.radius_dip as isize)?;
    // 安全：消息仅发送至测试创建的设置窗，无指针参数。
    unsafe {
        SendMessageW(hwnd, WM_HSCROLL, None, None);
    }
    open(&Appearance::default())?;
    assert_eq!(WINDOW.get(), Some(hwnd));
    assert_eq!(read_controls(hwnd)?, *style);
    send(hwnd, CANCEL, BM_CLICK, 0, 0)?;
    assert!(WINDOW.get().is_none());
    Ok(())
}

/// 点击复选框和应用按钮，走实际的保存与关闭路径。
#[cfg(test)]
pub(crate) fn test_apply(style: &Appearance) -> Result<()> {
    open(&Appearance::default())?;
    let hwnd = WINDOW.get().unwrap();
    send(hwnd, OPACITY, TBM_SETPOS, 1, style.opacity as isize)?;
    send(hwnd, RADIUS, TBM_SETPOS, 1, style.radius_dip as isize)?;
    send(hwnd, FROST, BM_CLICK, 0, 0)?;
    assert_eq!(read_controls(hwnd)?, *style);
    if !effects_enabled() {
        let mut message = [0u16; 128];
        // 安全：当前对话框状态标签仍有效，系统按数组容量写入文本。
        let len = unsafe { GetWindowTextW(GetDlgItem(Some(hwnd), STATUS)?, &mut message) };
        assert!(String::from_utf16_lossy(&message[..len as usize]).contains("暂用普通透明"));
    }
    send(hwnd, APPLY, BM_CLICK, 0, 0)?;
    assert!(WINDOW.get().is_none());
    Ok(())
}

/// 测试通过真实编辑框提交组合，冲突时应保留窗口以便改正。
#[cfg(test)]
pub(crate) fn test_hotkey(value: &str, success: bool) -> Result<()> {
    let hwnd = WINDOW.get().unwrap();
    label(hwnd, HOTKEY, value);
    send(hwnd, APPLY, BM_CLICK, 0, 0)?;
    assert_eq!(WINDOW.get().is_none(), success);
    if !success {
        let mut message = [0u16; 128];
        // 安全：失败后窗口仍然存活，按缓冲区长度读取状态文本。
        let len = unsafe { GetWindowTextW(GetDlgItem(Some(hwnd), STATUS)?, &mut message) };
        assert!(String::from_utf16_lossy(&message[..len as usize]).contains("请更换快捷键"));
    }
    Ok(())
}

/// 窗口回调不得让 Rust 异常穿过 Win32 边界。
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let handled = catch_unwind(AssertUnwindSafe(|| {
        let command = (w.0 & 0xffff) as i32;
        match msg {
            WM_HSCROLL | WM_COMMAND if msg == WM_HSCROLL || command == FROST => {
                if let Ok(style) = read_controls(hwnd) {
                    host::preview_style(Some(style));
                }
            }
            WM_COMMAND if command == APPLY => {
                let result = read_controls(hwnd)
                    .and_then(|style| apply_options(hwnd, &style, STARTUP_BEFORE.get()));
                match result {
                    Ok(()) => close(),
                    Err(err) => status(&format!("未保存，请重试或取消。{err}")),
                }
            }
            WM_CLOSE | WM_COMMAND if msg == WM_CLOSE || command == CANCEL => close(),
            WM_NCDESTROY => {
                WINDOW.set(None);
                if let Some(font) = FONT.take() {
                    // 安全：子控件已销毁，释放本窗口独占的字体。
                    let _ = unsafe { DeleteObject(font.into()) };
                }
                host::preview_style(None);
                return false;
            }
            _ => return false,
        }
        true
    }));
    if matches!(handled, Ok(true)) {
        return LRESULT(0);
    }
    // 安全：其余消息原样交回本窗口的系统过程。
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

#[cfg(test)]
mod backup_tests {
    use super::*;
    use crate::{session::Paths, store};

    /// 真实隔离设置窗的自启控件必须禁用，模拟点击也不能启用。
    #[test]
    fn p23_startup_disabled_in_sandbox() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let _host = host::Host::launch(&paths)?;
        open(&Appearance::default())?;
        let hwnd = WINDOW.get().unwrap();
        // 安全：只查询本次创建的设置窗口子控件。
        unsafe {
            let button = GetDlgItem(Some(hwnd), STARTUP)?;
            assert!(
                !windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(button).as_bool()
            );
        }
        assert_eq!(STARTUP_BEFORE.get(), None);
        send(hwnd, APPLY, BM_CLICK, 0, 0)?;
        assert!(WINDOW.get().is_none());
        Ok(())
    }

    /// 关闭常驻后操作真实复选框，验证保存和取消，全程不安装全局钩子。
    #[test]
    fn p22_click_settings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let base = crate::model::Base {
            resident: false,
            ..Default::default()
        };
        store::save(&paths, &base)?;
        let _host = host::Host::launch(&paths)?;
        for (before, button, after) in [
            (false, CANCEL, false),
            (false, APPLY, true),
            (true, APPLY, false),
        ] {
            open(&base.appearance)?;
            let hwnd = WINDOW.get().unwrap();
            assert_eq!(send(hwnd, DESKTOP_GESTURE, BM_GETCHECK, 0, 0)? == 1, before);
            send(hwnd, DESKTOP_GESTURE, BM_CLICK, 0, 0)?;
            send(hwnd, button, BM_CLICK, 0, 0)?;
            assert!(WINDOW.get().is_none());
            assert_eq!(host::configured_gesture(), after);
            assert_eq!(store::load(&paths)?.base.desktop_gesture, after);
        }
        Ok(())
    }

    #[test]
    fn p13_backup_prompt_and_settings() -> Result<()> {
        assert_eq!(decision(IDCANCEL), Decision::Cancel);
        assert_eq!(decision(MESSAGEBOX_RESULT(0)), Decision::Cancel);
        assert_eq!(decision(IDTRYAGAIN), Decision::Retry);
        assert_eq!(decision(IDCONTINUE), Decision::Skip);
        // 通过真实设置控件验证重叠拒绝、保存、取消和恢复默认。
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let _host = host::Host::launch(&paths)?;
        let root = paths.documents.join("备份 位置");
        std::fs::create_dir(&root)?;
        open(&Appearance::default())?;
        let hwnd = WINDOW.get().unwrap();
        label(hwnd, BACKUP_DIR, paths.desktop.to_str().unwrap());
        send(hwnd, APPLY, BM_CLICK, 0, 0)?;
        assert_eq!(WINDOW.get(), Some(hwnd));
        assert!(host::configured_backup().is_none());
        label(hwnd, BACKUP_DIR, root.to_str().unwrap());
        send(hwnd, APPLY, BM_CLICK, 0, 0)?;
        assert!(WINDOW.get().is_none());
        assert_eq!(store::load(&paths)?.base.backup.as_ref(), Some(&root));
        open(&Appearance::default())?;
        let hwnd = WINDOW.get().unwrap();
        assert_eq!(backup_input(hwnd)?.as_ref(), Some(&root));
        label(hwnd, BACKUP_DIR, "");
        send(hwnd, CANCEL, BM_CLICK, 0, 0)?;
        assert_eq!(host::configured_backup(), Some(root));
        open(&Appearance::default())?;
        let hwnd = WINDOW.get().unwrap();
        label(hwnd, BACKUP_DIR, "");
        send(hwnd, APPLY, BM_CLICK, 0, 0)?;
        assert!(store::load(&paths)?.base.backup.is_none());
        Ok(())
    }
}
