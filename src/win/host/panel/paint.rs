//! 控制面板的主题绘制。原生按钮、列表保留系统焦点、读屏及滚动行为。
use super::{MODE, Theme, app_icon};
use std::cell::Cell;
use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM},
    Graphics::{Dwm::*, Gdi::*},
    UI::{
        Controls::{DRAWITEMSTRUCT, MARGINS, ODS_DISABLED, ODS_FOCUS, ODS_HOTLIGHT, ODS_SELECTED},
        WindowsAndMessaging::*,
    },
};
use windows::core::w;

thread_local! {
    // 仅系统成功提供亚克力背景后才将面板底层留给合成器。
    static MATERIAL:Cell<Option<(i32,i32,HBRUSH)>>=const{Cell::new(None)};
    static ACRYLIC:Cell<bool>=const{Cell::new(false)};
}

struct Palette {
    bg: u32,
    card: u32,
    line: u32,
    ink: u32,
    muted: u32,
    accent: u32,
    active: u32,
    button: u32,
}
/// 颜色采用常见的 RGB 顺序，只有传给 GDI 时才转换。
fn palette() -> Palette {
    theme_palette(MODE.get())
}
fn theme_palette(theme: Theme) -> Palette {
    match theme {
        Theme::Dark => Palette {
            bg: 0x14171f,
            card: 0x20242f,
            line: 0x343947,
            ink: 0xf7f7fa,
            muted: 0xa7aeba,
            accent: 0x83b5ff,
            active: 0x21395d,
            button: 0x216be8,
        },
        Theme::Light => Palette {
            bg: 0xf5f6fa,
            card: 0xffffff,
            line: 0xe5e5ea,
            ink: 0x1d1d21,
            muted: 0x606879,
            accent: 0x0767d4,
            active: 0xe0edff,
            button: 0x086ddd,
        },
        Theme::Glass => Palette {
            bg: if ACRYLIC.get() { 0 } else { 0xf6f6f8 },
            card: 0xfdfefe,
            line: 0xe4e5ea,
            ink: 0x1d1d21,
            muted: 0x65656e,
            accent: 0x006ad0,
            active: 0xd8eafe,
            button: 0x006dcf,
        },
    }
}
// 浅色侧栏独立分层，深色与玻璃沿用各自的面板底色。
fn sidebar(p: &Palette) -> u32 {
    if MODE.get() != Theme::Dark {
        0xeff1f7
    } else {
        p.card
    }
}
fn rgb(v: u32) -> COLORREF {
    COLORREF(v.swap_bytes() >> 8)
}

/// 面板关闭、切换主题或 DPI 变化时释放上一次的纹理。
pub(super) fn release() {
    if let Some((_, _, brush)) = MATERIAL.take() {
        // 安全：纹理画刷由面板独占，销毁前已退出控件绘制回调。
        unsafe {
            let _ = DeleteObject(brush.into());
        }
    }
}

/// 透明效果关闭时绘制静态柔光，按客户区大小缓存，避免拖动时逐帧生成。
fn texture(h: HWND) {
    let mut r = RECT::default();
    if unsafe { GetClientRect(h, &mut r) }.is_err() {
        return;
    }
    let (w, h) = (r.right, r.bottom);
    if MATERIAL.get().is_some_and(|(x, y, _)| x == w && y == h) {
        return;
    }
    release();
    if !(1..=4096).contains(&w) || !(1..=4096).contains(&h) {
        return;
    }
    let mut pixels = Vec::<u32>::with_capacity((w * h) as usize);
    for i in 0..h {
        let y = i as f32 / h as f32;
        for j in 0..w {
            let x = j as f32 / w as f32;
            let glow = |cx: f32, cy: f32, spread: f32| {
                let t = (1. - ((x - cx) * (x - cx) + (y - cy) * (y - cy)) * spread).max(0.);
                t * t
            };
            let blue = glow(0.15, 0.02, 2.3);
            let violet = glow(0.88, 0.58, 2.5);
            let aqua = glow(0.05, 1.12, 3.0);
            let red = (245. - 3. * blue + 1. * violet - 3. * aqua) as u32;
            let green = (245. + 1. * blue - 2. * violet + 2. * aqua) as u32;
            let b = (247. + 7. * blue + 6. * violet + 4. * aqua).min(255.) as u32;
            pixels.push((red << 16) | (green << 8) | b);
        }
    }
    // 安全：CreateBitmap 同步复制完整 BGRA 缓冲区，图案画刷保留独立位图副本。
    unsafe {
        let bmp = CreateBitmap(w, h, 1, 32, Some(pixels.as_ptr().cast()));
        if !bmp.is_invalid() {
            let brush = CreatePatternBrush(bmp);
            let _ = DeleteObject(bmp.into());
            if !brush.is_invalid() {
                MATERIAL.set(Some((w, h, brush)));
            }
        }
    }
}

#[cfg(test)]
thread_local! {pub(super) static BACKDROP_CALLS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};}
/// 玻璃主题优先使用系统实时亚克力，关闭透明效果时使用静态柔光背景。
pub(super) fn backdrop(h: HWND, theme: Theme) {
    #[cfg(test)]
    BACKDROP_CALLS.set(BACKDROP_CALLS.get() + 1);
    let dark = i32::from(theme == Theme::Dark);
    let glass = theme == Theme::Glass && crate::ui::appearance::effects_enabled();
    let kind = if glass {
        DWMSBT_TRANSIENTWINDOW
    } else {
        DWMSBT_NONE
    };
    // 安全：属性指针均指向当前栈上的 32 位值，调用返回即释放。
    unsafe {
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            4,
        );
        // 自绘标题栏保留系统圆角，旧系统忽略该属性。
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            4,
        );
        let accepted =
            DwmSetWindowAttribute(h, DWMWA_SYSTEMBACKDROP_TYPE, (&raw const kind).cast(), 4)
                .is_ok();
        let margin = MARGINS {
            cxLeftWidth: if glass && accepted { -1 } else { 0 },
            ..Default::default()
        };
        let extended = DwmExtendFrameIntoClientArea(h, &margin).is_ok();
        ACRYLIC.set(glass && accepted && extended);
        if theme == Theme::Glass && !ACRYLIC.get() {
            texture(h);
        } else {
            release();
        }
    }
}

/// 对话框和列表都使用系统的 DC 画刷，避免频繁切换主题时泄漏句柄。
pub(super) fn brush(w: WPARAM, child: Option<HWND>) -> isize {
    let p = palette();
    if child.is_none()
        && let Some((_, _, brush)) = MATERIAL.get()
    {
        return brush.0 as isize;
    }
    let color = match child {
        Some(w) if matches!(unsafe { GetDlgCtrlID(w) }, 179 | 190) => p.card,
        Some(_) => sidebar(&p),
        None => p.bg,
    };
    unsafe {
        let dc = HDC(w.0 as _);
        SetBkColor(dc, rgb(color));
        SetDCBrushColor(dc, rgb(color));
        GetStockObject(DC_BRUSH).0 as isize
    }
}
pub(super) fn invalidate(h: HWND) {
    // 安全：只请求当前面板和子控件在下一个绘制周期更新。
    unsafe {
        let _ = RedrawWindow(
            Some(h),
            None,
            None,
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
        );
    }
}

/// 所有尺寸随当前对话框字体缩放，避免跨屏后出现按钮和文字错位。
struct Canvas {
    layered: bool,
    dc: HDC,
    scale: f32,
}
impl Canvas {
    fn px(&self, n: i32) -> i32 {
        (n as f32 * self.scale).round() as i32
    }
    fn block(&self, r: RECT, fill: u32, line: u32, radius: i32) {
        // 安全：绘制期间只选入系统画笔，外层统一恢复 DC。
        unsafe {
            SelectObject(self.dc, GetStockObject(DC_BRUSH));
            SelectObject(self.dc, GetStockObject(DC_PEN));
            SetDCBrushColor(self.dc, rgb(fill));
            SetDCPenColor(self.dc, rgb(line));
            let d = self.px(radius * 2);
            let _ = RoundRect(self.dc, r.left, r.top, r.right, r.bottom, d, d);
            // 玻璃表面叠加上缘反光和渐隐亮带，裁剪到圆角内侧。
            if radius > 0
                && MODE.get() == Theme::Glass
                && fill != palette().button
                && fill != palette().accent
            {
                let state = SaveDC(self.dc);
                let clip = CreateRoundRectRgn(r.left + 1, r.top + 1, r.right, r.bottom, d, d);
                if !clip.is_invalid() {
                    ExtSelectClipRgn(self.dc, Some(clip), RGN_AND);
                    let _ = DeleteObject(clip.into());
                    let height = (r.bottom - r.top).max(1);
                    for y in 1..height - 1 {
                        let k = if y == 1 {
                            0.38
                        } else {
                            0.16 * (1. - y as f32 / height as f32).powi(3)
                        };
                        let channel = |shift: u32| {
                            let v = ((fill >> shift) & 255) as f32;
                            (v + (255. - v) * k) as u32
                        };
                        let col = channel(16) << 16 | channel(8) << 8 | channel(0);
                        SetDCBrushColor(self.dc, rgb(col));
                        FillRect(
                            self.dc,
                            &RECT {
                                top: r.top + y,
                                bottom: r.top + y + 1,
                                ..r
                            },
                            HBRUSH(GetStockObject(DC_BRUSH).0),
                        );
                    }
                }
                let _ = RestoreDC(self.dc, state);
            }
        }
    }
    /// 单行截断长名称，字形图标优先使用 Windows 系统图标字体。
    fn text(
        &self,
        mut r: RECT,
        text: &str,
        size: i32,
        weight: i32,
        color: u32,
        align: DRAW_TEXT_FORMAT,
        icon: bool,
    ) {
        if text.is_empty() {
            return;
        }
        let face = if icon {
            w!("Segoe MDL2 Assets")
        } else {
            w!("Microsoft YaHei UI")
        };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        // 安全：临时字体先移出 DC 再释放，系统不会异步保存字符串地址。
        unsafe {
            let font = CreateFontW(
                -self.px(size),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                Default::default(),
                Default::default(),
                if self.layered {
                    ANTIALIASED_QUALITY
                } else {
                    CLEARTYPE_QUALITY
                },
                0,
                face,
            );
            let old = SelectObject(self.dc, font.into());
            SetBkMode(self.dc, TRANSPARENT);
            SetTextColor(self.dc, rgb(color));
            DrawTextW(
                self.dc,
                &mut wide,
                &mut r,
                if align.contains(DT_WORDBREAK) {
                    align | DT_NOPREFIX | DT_END_ELLIPSIS
                } else {
                    align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS
                },
            );
            SelectObject(self.dc, old);
            let _ = DeleteObject(font.into());
        }
    }
}

/// 与资源文件共用对话框单位，跟随系统字体和屏幕缩放。
pub(super) fn area(h: HWND, left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    let mut r = RECT {
        left,
        top,
        right,
        bottom,
    };
    unsafe {
        let _ = MapDialogRect(h, &mut r);
    }
    r
}

/// 编辑框和复选框融入卡片，原生文本选择及输入法行为保持不变。
pub(super) fn field(w: WPARAM, hotkey: bool) -> isize {
    let p = palette();
    // 安全：控件同步要求颜色，DC 只在本次消息中使用。
    unsafe {
        let dc = HDC(w.0 as _);
        let fill = if hotkey { p.active } else { p.card };
        SetTextColor(dc, rgb(if hotkey { p.accent } else { p.ink }));
        SetBkColor(dc, rgb(fill));
        SetDCBrushColor(dc, rgb(fill));
        GetStockObject(DC_BRUSH).0 as isize
    }
}
/// 滚动后用内容偏移定位数值，避免擦除固定标题。
pub(super) fn invalidate_values(h: HWND) {
    let off = super::page::OFFSET.get();
    // 安全：仅使数值区域在固定栏下方的可视部分失效。
    unsafe {
        let _ = InvalidateRect(
            Some(h),
            Some(&area(h, 430, (86 - off).max(62), 459, 341 - off)),
            true,
        );
    }
}

/// 透明底与不透明的文字、进度分开合成，深色主题保留高亮前景。
pub(super) fn widget(
    h: HWND,
    dst: Option<HDC>,
    reading: super::widgets::Reading,
) -> anyhow::Result<()> {
    let mut r = RECT::default();
    // 安全：仅查询当前线程拥有的组件客户区。
    unsafe {
        GetClientRect(h, &mut r)?;
    }
    draw_widget(h, dst, reading, r, None)
}

/// 卡片和桌面共用绘制路径，卡片额外合成预览底色。
fn draw_widget(
    h: HWND,
    dst: Option<HDC>,
    reading: super::widgets::Reading,
    r: RECT,
    backdrop: Option<u32>,
) -> anyhow::Result<()> {
    use super::widgets::Reading;
    let style = super::widgets::style(match &reading {
        Reading::Clock(_) => 0,
        Reading::Meter(_) => 1,
        Reading::Note(_) => 2,
        Reading::Todo(_) => 3,
        Reading::Calendar(_) => 4,
        Reading::Pomodoro(_) => 5,
        Reading::Weather(_) => 6,
        Reading::Network(_) => 7,
        Reading::Battery(_) => 8,
        Reading::Disk(_) => 9,
        Reading::Clipboard(_) => 10,
        Reading::Countdown(_) => 11,
    });
    let (w, hgt) = (r.right, r.bottom);
    let dark = style.theme() == Theme::Dark;
    let p = theme_palette(style.theme());
    let blue = if dark { 0x64b4ff } else { 0x0075df };
    let green = if dark { 0x43db8c } else { 0x21bd61 };
    let bg = if dark { 0x1c222b } else { 0xeef3f8 };
    let scale = w as f32 / 320.;
    let mut rings = Vec::with_capacity(2);
    super::super::surface::present(h, w, hgt, dst, |dc, buffer| {
        let c = Canvas {
            dc,
            scale,
            layered: true,
        };
        let area = |l, t, x, y| RECT {
            left: c.px(l),
            top: c.px(t),
            right: c.px(x),
            bottom: c.px(y),
        };
        // 安全：绘制只使用当前内存 DC，读取像素前同步完成所有 GDI 命令。
        unsafe {
            SetDCBrushColor(dc, rgb(bg));
            FillRect(dc, &r, HBRUSH(GetStockObject(DC_BRUSH).0));
        }
        let mut ring = |x, y, label: &str, value: Option<u32>, color| {
            rings.push((x, y, value.unwrap_or(0), color));
            c.text(
                area(x - 41, y - 26, x + 41, y - 4),
                label,
                13,
                500,
                p.ink,
                DT_CENTER,
                false,
            );
            let percent = value.map_or_else(|| "—".into(), |v| format!("{v}%"));
            c.text(
                area(x - 45, y - 5, x + 45, y + 29),
                &percent,
                25,
                600,
                p.ink,
                DT_CENTER,
                false,
            );
        };
        match reading {
            // 桌面仅显示记录状态，历史正文只在用户主动打开管理窗口时显示。
            Reading::Clipboard([title,status,hint]) | Reading::Countdown([title,status,hint]) => {
                c.text(area(16,6,304,44), &title,19,600,p.ink,DT_CENTER,false);
                c.text(area(12,45,308,111), &status,28,600,blue,DT_CENTER,false);
                c.text(area(8,114,312,154), &hint,15,400,p.muted,DT_CENTER,false);
            }
            Reading::Disk([title, free, read, write]) => {
                // 同一张卡片仅展示一个盘，避免把不同卷的容量与速度混合。
                c.text(area(8, 6, 312, 38), &title, 18, 600, p.ink, DT_CENTER, false);
                c.text(area(8, 38, 312, 98), &free, 27, 600, blue, DT_CENTER, false);
                for (left, label, rate) in [(0, "读取", read), (160, "写入", write)] {
                    c.text(area(left, 98, left + 160, 122), label, 15, 400, p.muted, DT_CENTER, false);
                    c.text(area(left, 122, left + 160, 157), &rate, 19, 600, p.ink, DT_CENTER, false);
                }
            }
            Reading::Battery([level, status]) => {
                // 插件预览和桌面窗口共用相同的逻辑坐标与主题色。
                c.text(area(12, 8, 308, 42), "电池监控", 19, 600, p.ink, DT_CENTER, false);
                c.text(area(12, 42, 308, 110), &level, 44, 600, blue, DT_CENTER, false);
                c.text(area(12, 110, 308, 152), &status, 21, 500, p.ink, DT_CENTER, false);
            }
            Reading::Network([down, up]) => {
                // 桌面和插件中心按同一逻辑宽度缩放上下行读数。
                c.text(
                    area(12, 8, 308, 42),
                    "网速监控",
                    19,
                    600,
                    p.ink,
                    DT_CENTER,
                    false,
                );
                for (y, label, value) in [(44, "↓ 下载", down), (100, "↑ 上传", up)] {
                    c.text(
                        area(12, y, 106, y + 52),
                        label,
                        19,
                        600,
                        p.ink,
                        DT_CENTER,
                        false,
                    );
                    c.text(
                        area(106, y, 308, y + 52),
                        &value,
                        26,
                        600,
                        blue,
                        DT_CENTER,
                        false,
                    );
                }
            }
            Reading::Weather(lines) => {
                // 预览、桌面与命中区域共用 320 单位宽度。
                for (j, (y, b, size)) in [
                    (4, 38, 18),
                    (38, 86, 28),
                    (86, 113, 16),
                    (113, 139, 16),
                    (139, 164, 14),
                ]
                .into_iter()
                .enumerate()
                {
                    c.text(
                        area(6, y, 314, b),
                        &lines[j],
                        size,
                        600,
                        if j == 1 { blue } else { p.ink },
                        DT_CENTER,
                        false,
                    );
                }
                for (x, label) in [(20, "切换城市"), (168, "联网刷新")] {
                    let rect = area(x, 166, x + 132, 210);
                    c.block(rect, p.card, p.line, 12);
                    c.text(rect, label, 16, 600, p.ink, DT_CENTER, false);
                }
            }
            Reading::Pomodoro(v) => {
                // 预览和桌面共用同一套逻辑坐标，按钮随窗口缩放。
                let accent = if v.rest { green } else { blue };
                c.text(
                    area(12, 6, 308, 42),
                    "番茄钟",
                    18,
                    600,
                    p.ink,
                    DT_CENTER,
                    false,
                );
                c.text(
                    area(12, 44, 308, 119),
                    &v.time,
                    54,
                    600,
                    accent,
                    DT_CENTER,
                    false,
                );
                c.text(
                    area(12, 119, 308, 154),
                    v.status,
                    16,
                    500,
                    p.ink,
                    DT_CENTER,
                    false,
                );
                for (x, label) in [(20, v.action), (168, "重置")] {
                    let rect = area(x, 166, x + 132, 210);
                    c.block(rect, p.card, p.line, 12);
                    c.text(rect, label, 16, 600, p.ink, DT_CENTER, false);
                }
            }
            Reading::Calendar(v) => {
                // 月历固定六行，翻月时标题与底部操作区保持原位。
                c.text(
                    area(14, 4, 306, 40),
                    &v.title,
                    19,
                    600,
                    p.ink,
                    DT_CENTER,
                    false,
                );
                for (i, label) in ["一", "二", "三", "四", "五", "六", "日"]
                    .iter()
                    .enumerate()
                {
                    let x = 6 + i as i32 * 44;
                    c.text(
                        area(x, 40, x + 44, 64),
                        label,
                        14,
                        500,
                        if i >= 5 { blue } else { p.muted },
                        DT_CENTER,
                        false,
                    );
                }
                for (i, (day, label, festival)) in v.days.iter().enumerate() {
                    let n = i as i32 + v.start;
                    let x = 6 + n % 7 * 44;
                    let y = 65 + n / 7 * 39;
                    let today = *day == v.today;
                    if today {
                        c.block(area(x + 1, y, x + 43, y + 39), p.active, p.active, 8);
                    }
                    c.text(
                        area(x, y, x + 44, y + 21),
                        &day.to_string(),
                        16,
                        600,
                        if today { p.accent } else { p.ink },
                        DT_CENTER,
                        false,
                    );
                    c.text(
                        area(x, y + 19, x + 44, y + 38),
                        label,
                        if label.chars().count() > 3 { 10 } else { 12 },
                        500,
                        if *festival { blue } else { p.muted },
                        DT_CENTER,
                        false,
                    );
                }
                c.block(area(14, 301, 306, 302), p.line, p.line, 0);
                for (i, label) in ["上个月", "回今天", "下个月"].iter().enumerate() {
                    let x = i as i32 * 320 / 3;
                    c.text(
                        area(x, 302, x + 106, 342),
                        label,
                        14,
                        600,
                        blue,
                        DT_CENTER,
                        false,
                    );
                }
            }
            Reading::Todo(v) => {
                c.text(
                    area(20, 8, 300, 42),
                    &v.heading,
                    17,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                c.block(area(20, 44, 300, 45), p.line, p.line, 0);
                if v.rows.is_empty() {
                    c.text(
                        area(20, 74, 300, 144),
                        "点击下方「新增」添加待办",
                        16,
                        400,
                        p.muted,
                        DT_CENTER,
                        false,
                    );
                }
                for (index, (done, title, label, urgent)) in v.rows.iter().enumerate() {
                    let y = 45 + index as i32 * 35;
                    c.text(
                        area(16, y, 50, y + 35),
                        if *done { "☑" } else { "☐" },
                        23,
                        500,
                        if *done { green } else { blue },
                        DT_CENTER,
                        false,
                    );
                    c.text(
                        area(53, y, 202, y + 35),
                        title,
                        16,
                        500,
                        if *done { p.muted } else { p.ink },
                        DT_LEFT,
                        false,
                    );
                    c.text(
                        area(203, y, 300, y + 35),
                        label,
                        14,
                        500,
                        if *urgent {
                            if dark { 0xffac80 } else { 0xb43c10 }
                        } else {
                            p.muted
                        },
                        DT_RIGHT,
                        false,
                    );
                }
                c.block(area(20, 184, 300, 185), p.line, p.line, 0);
                c.text(
                    area(20, 185, 135, 224),
                    "＋ 新增",
                    16,
                    600,
                    blue,
                    DT_LEFT,
                    false,
                );
                c.text(
                    area(135, 185, 300, 224),
                    &format!("‹     {}     ›", v.pages),
                    16,
                    500,
                    p.ink,
                    DT_CENTER,
                    false,
                );
            }
            Reading::Note(text) => {
                c.text(
                    area(20, 10, 300, 41),
                    "桌面便签",
                    17,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                c.block(area(20, 44, 300, 45), p.line, p.line, 0);
                let (body, color) = if text.is_empty() {
                    ("点击这里，写点什么…", p.muted)
                } else {
                    (text.as_str(), p.ink)
                };
                c.text(
                    area(20, 56, 300, 210),
                    body,
                    16,
                    400,
                    color,
                    DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL,
                    false,
                );
            }
            Reading::Clock(t) => {
                let weekday = [
                    "星期日",
                    "星期一",
                    "星期二",
                    "星期三",
                    "星期四",
                    "星期五",
                    "星期六",
                ][t.wDayOfWeek as usize];
                let day = (t.wHour as u32 * 60 + t.wMinute as u32) * 100 / 1440;
                c.text(
                    area(24, 35, 106, 66),
                    &format!("{}月{}日", t.wMonth, t.wDay),
                    14,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                c.text(
                    area(106, 35, 174, 66),
                    weekday,
                    14,
                    600,
                    blue,
                    DT_LEFT,
                    false,
                );
                c.text(
                    area(21, 60, 136, 121),
                    &format!("{:02}:{:02}", t.wHour, t.wMinute),
                    40,
                    600,
                    p.ink,
                    DT_RIGHT,
                    false,
                );
                c.text(
                    area(137, 80, 176, 118),
                    &format!(":{:02}", t.wSecond),
                    21,
                    500,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                ring(235, 82, "今日", Some(day), blue);
            }
            Reading::Meter(history) => {
                let Some(last) = history.back() else { return };
                for (x, label, percent, color) in [
                    (86, "CPU", last.cpu, blue),
                    (234, "内存", last.memory.map(|m| m.0), green),
                ] {
                    ring(x, 82, label, percent, color);
                    let caption = if label == "CPU" {
                        "最近 60 秒".to_owned()
                    } else {
                        last.memory.map_or_else(
                            || "内存不可用".into(),
                            |(_, used, total)| format!("{used:.1} / {total:.1} GiB"),
                        )
                    };
                    c.text(
                        area(x - 72, 177, x + 72, 205),
                        &caption,
                        12,
                        500,
                        p.ink,
                        DT_CENTER,
                        false,
                    );
                    // 横轴固定为最近一分钟，采样缺失则断开曲线。
                    unsafe {
                        let pen = CreatePen(PS_SOLID, c.px(2), rgb(color));
                        if !pen.is_invalid() {
                            let old = SelectObject(dc, pen.into());
                            let mut connected = false;
                            for entry in &history {
                                let v = if label == "CPU" {
                                    entry.cpu
                                } else {
                                    entry.memory.map(|m| m.0)
                                };
                                let Some(v) = v else {
                                    connected = false;
                                    continue;
                                };
                                let dx =
                                    last.at.duration_since(entry.at).as_secs_f32() * 112. / 60.;
                                let xx = c.px(x + 56) - (dx * scale).round() as i32;
                                let yy = c.px(174) - (v as f32 * 0.29 * scale).round() as i32;
                                if connected {
                                    let _ = LineTo(dc, xx, yy);
                                } else {
                                    let _ = MoveToEx(dc, xx, yy, None);
                                }
                                connected = true;
                            }
                            SelectObject(dc, old);
                            let _ = DeleteObject(pen.into());
                        }
                    }
                }
            }
        }
        let pixels = buffer.pixels();
        let alpha = if dst.is_some() && backdrop.is_none() {
            255
        } else {
            style.alpha(dark)
        };
        let base = premultiply(bg, alpha);
        let radius = c.px(style.radius());
        for (i, pixel) in pixels.iter_mut().enumerate() {
            let (x, y) = (i as i32 % w, i as i32 / w);
            let dx = radius - x.min(w - 1 - x);
            let dy = radius - y.min(hgt - 1 - y);
            *pixel = if dx > 0 && dy > 0 && dx * dx + dy * dy > radius * radius {
                0
            } else if *pixel & 0xffffff == bg {
                base
            } else {
                // GDI 已按实色底混合字缘。去掉透出桌面的那部分底色，避免白边和彩边。
                let contrast = |shift: u32| ((*pixel >> shift) & 255).abs_diff((bg >> shift) & 255);
                let coverage = contrast(0).max(contrast(8)).max(contrast(16)).min(205);
                let remove = (255 - alpha) * (205 - coverage) / 205;
                let channel = |shift: u32| {
                    let fg = ((*pixel >> shift) & 255)
                        .saturating_sub(((bg >> shift) & 255) * remove / 255);
                    fg.min(255 - remove) << shift
                };
                ((255 - remove) << 24) | channel(16) | channel(8) | channel(0)
            };
        }
        for (x, y, value, color) in rings {
            progress_ring(pixels, w, scale, x, y, value, color);
        }
        if let Some(bg) = backdrop {
            for pixel in pixels {
                *pixel = (*pixel & 0xffffff) + (premultiply(bg, 255 - (*pixel >> 24)) & 0xffffff);
            }
        }
    })
}

/// 分层窗口要求颜色通道预乘透明度。
fn premultiply(rgb: u32, a: u32) -> u32 {
    let channel = |shift: u32| (((rgb >> shift) & 255) * a / 255) << shift;
    (a << 24) | channel(16) | channel(8) | channel(0)
}

/// 用到圆弧的距离计算边缘覆盖率，起止均为圆头，零值只绘制底轨。
fn progress_ring(
    pixels: &mut [u32],
    width: i32,
    scale: f32,
    x: i32,
    y: i32,
    percent: u32,
    color: u32,
) {
    use std::f32::consts::TAU;
    let angle = TAU * percent.min(100) as f32 / 100.;
    let (cx, cy) = (x as f32 * scale, y as f32 * scale);
    let radius = 48. * scale;
    let half = 4. * scale;
    let (ex, ey) = (radius * angle.sin(), -radius * angle.cos());
    let extent = (radius + half + 1.).ceil() as i32;
    let height = pixels.len() as i32 / width;
    for yy in (cy as i32 - extent).max(0)..(cy as i32 + extent + 1).min(height) {
        for xx in (cx as i32 - extent).max(0)..(cx as i32 + extent + 1).min(width) {
            let (dx, dy) = (xx as f32 + 0.5 - cx, yy as f32 + 0.5 - cy);
            let dist = ((dx * dx + dy * dy).sqrt() - radius).abs();
            if dist >= half + 0.5 {
                continue;
            }
            let mask = if percent == 0 {
                0.
            } else if dx.atan2(-dy).rem_euclid(TAU) <= angle {
                1.
            } else {
                let cap = dx.hypot(dy + radius).min((dx - ex).hypot(dy - ey));
                (half + 0.5 - cap).clamp(0., 1.)
            };
            let a = ((half + 0.5 - dist).min(1.) * (48. + 207. * mask)) as u32;
            let pixel = &mut pixels[(yy * width + xx) as usize];
            let under = *pixel;
            *pixel = premultiply(color, a)
                + (premultiply(under, 255 - a) & 0xffffff)
                + (((under >> 24) * (255 - a) / 255) << 24);
        }
    }
}

/// 绘制分栏、分组标题和当前选中盒，标题栏与设置区共用背景。
pub(super) fn background(h: HWND, w: WPARAM) {
    unsafe {
        let dc = HDC(w.0 as _);
        let saved = SaveDC(dc);
        let c = Canvas {
            layered: false,
            dc,
            scale: windows::Win32::UI::HiDpi::GetDpiForWindow(h) as f32 / 96.,
        };
        let p = palette();
        let rect = |a, b, d, e| area(h, a, b, d, e);
        let mut client = RECT::default();
        let _ = GetClientRect(h, &mut client);
        let brush = brush(w, None);
        FillRect(dc, &client, HBRUSH(brush as _));
        // 顶栏贯穿两列，下方的卡片与原生资源使用同一套对话框单位。
        c.block(rect(0, 0, 480, 30), p.card, p.card, 0);
        c.block(rect(0, 30, 112, 252), sidebar(&p), sidebar(&p), 0);
        c.block(rect(111, 30, 112, 252), p.line, p.line, 0);
        c.block(rect(7, 214, 105, 215), p.line, p.line, 0);
        let mut divider = rect(0, 30, 480, 31);
        divider.bottom = divider.top + 1;
        c.block(divider, p.line, p.line, 0);
        // 固定标题与滚动内容分开裁剪，侧栏在切页时保持可操作。
        let tab = super::TAB.get();
        let detail = super::detail::CURRENT.with_borrow(|v| {
            v.as_ref().map(|d| {
                (
                    d.state.name.clone(),
                    if d.paths.is_preview() {
                        "●  外部拖入只记录原路径"
                    } else {
                        match d.state.kind {
                            crate::model::Kind::Mapped => "●  仅记录原路径",
                            crate::model::Kind::Managed => "●  拖入后移动到收纳盒",
                            _ => "●  保留快捷方式启动参数",
                        }
                    },
                )
            })
        });
        let (section, title) = match tab {
            190 => detail
                .as_ref()
                .map_or(("收纳盒", "请选择收纳盒"), |(n, t)| {
                    (*t, n.as_str())
                }),
            230 => ("桌面工具", "插件中心"),
            170 => ("收纳管理", "归档"),
            172 => ("应用信息", "关于"),
            173 => ("收纳管理", "新建收纳盒"),
            185 => ("快速呼出", "搜索收纳盒"),
            _ => ("设置", "系统设置"),
        };
        c.text(
            rect(124, 34, 400, 45),
            section,
            11,
            600,
            p.muted,
            DT_LEFT,
            false,
        );
        c.text(
            rect(
                124,
                43,
                match tab {
                    190 => 239,
                    171 => 305,
                    _ => 420,
                },
                60,
            ),
            title,
            24,
            700,
            p.ink,
            DT_LEFT,
            false,
        );
        // 归档计数固定在标题右侧，侧栏始终统计未归档的盒子。
        if tab == 170 {
            let badge = rect(434, 44, 466, 57);
            c.block(badge, p.active, p.active, 10);
            c.text(
                badge,
                &format!("{} 项", super::ARCHIVE.with_borrow(Vec::len)),
                12,
                600,
                p.accent,
                DT_CENTER,
                false,
            );
        }
        if super::page::end() > 0 {
            let (track, thumb) = super::page::rail(h);
            c.block(track, p.line, p.line, 4);
            c.block(thumb, 0x579eea, 0x579eea, 4);
        }
        IntersectClipRect(
            dc,
            rect(112, 0, 0, 0).left,
            rect(0, 62, 0, 0).top,
            client.right,
            client.bottom,
        );
        let off = super::page::OFFSET.get();
        let rect = |a, b, d, e| area(h, a, b - off, d, e - off);
        let card = |y, z| c.block(rect(124, y, 466, z), p.card, p.line, 13);
        let heading =
            |y, t: &str| c.text(rect(130, y, 310, y + 12), t, 14, 700, p.ink, DT_LEFT, false);
        let hint = |y, t: &str| {
            c.text(
                rect(130, y, 457, y + 11),
                t,
                11,
                400,
                p.muted,
                DT_LEFT,
                false,
            )
        };
        let selected_name = || {
            if let Ok(list) = GetDlgItem(Some(h), 103) {
                let row = SendMessageW(list, LB_GETCURSEL, None, None).0;
                if row >= 0 {
                    return row_text(list, row as usize)
                        .split('\t')
                        .next()
                        .unwrap_or("")
                        .to_owned();
                }
            }
            "暂无收纳盒".to_string()
        };
        match tab {
            230 => {
                use super::widgets;
                let mine = widgets::MINE.get();
                let count = widgets::count();
                c.text(
                    rect(330, 62, 462, 79),
                    "内置插件",
                    12,
                    500,
                    p.muted,
                    DT_RIGHT,
                    false,
                );
                c.block(rect(124, 79, 466, 80), p.line, p.line, 0);
                // 空状态的操作由原生按钮负责，避免文字与点击区域分离。
                if mine && count == 0 {
                    c.text(
                        rect(124, 132, 466, 149),
                        "还没有启用插件",
                        16,
                        500,
                        p.muted,
                        DT_CENTER,
                        false,
                    );
                }
                for (i, title, desc) in [
                    (0, "桌面时钟", "本地时间、日期与今日进度 · 每秒刷新"),
                    (1, "性能监控", "CPU 与内存近 60 秒趋势 · 预览为示例数据"),
                    (2, "桌面便签", "点击正文编辑 · 自动保存到本机"),
                    (3, "待办清单", "点击方框完成 · 点击事项编辑日期"),
                    (10, "剪贴板", "默认关闭记录 · 仅本机内存 · 停用清空"),
                    (11, "倒计时", "考试、生日、纪念日 · 点击编辑目标日期"),
                    (9, "磁盘监控", "本地固定盘轮播 · 剩余容量与读写速度 · 示例"),
                    (8, "电池监控", "本机电量与充电状态 · 示例"),
                    (7, "网速监控", "本机接口上传与下载速度 · 示例"),
                    (6, "天气", "手动选城 · 仅联网刷新时发送城市坐标 · 示例"),
                    (5, "番茄钟", "专注 25 分钟 · 休息 5 分钟 · 到时提醒"),
                    (4, "桌面日历", "本地月历 · 农历与节日 · 底部切换月份"),
                ] {
                    let Some(y) = widgets::row(i) else { continue };
                    card(y, y + 69);
                    let tile = rect(130, y + 4, 206, y + 65);
                    let (w, t) = widgets::style(i).dimensions(i);
                    let scale = ((tile.right - tile.left) as f32 / 400.)
                        .min((tile.bottom - tile.top) as f32 / if i == 4 { 430. } else { 285. });
                    let width = (w as f32 * scale).round() as i32;
                    let height = (t as f32 * scale).round() as i32;
                    // 安全：仅在面板绘制期间临时平移 DC，返回前恢复裁剪及原点。
                    let saved = SaveDC(dc);
                    if saved != 0 {
                        let _ = OffsetViewportOrgEx(
                            dc,
                            (tile.left + tile.right - width) / 2,
                            (tile.top + tile.bottom - height) / 2,
                            None,
                        );
                        let _ = draw_widget(
                            h,
                            Some(dc),
                            widgets::preview(i),
                            RECT {
                                right: width,
                                bottom: height,
                                ..Default::default()
                            },
                            Some(0x899cb2),
                        );
                        let _ = RestoreDC(dc, saved);
                    }
                    c.text(
                        rect(212, y + 7, 275, y + 23),
                        title,
                        17,
                        700,
                        p.ink,
                        DT_LEFT,
                        false,
                    );
                    if widgets::enabled(i) {
                        let badge = rect(278, y + 9, 315, y + 21);
                        c.block(badge, p.active, p.active, 8);
                        c.text(badge, "已启用", 11, 600, p.accent, DT_CENTER, false);
                    }
                    c.text(
                        rect(212, y + 24, 395, y + 38),
                        desc,
                        13,
                        400,
                        p.ink,
                        DT_LEFT,
                        false,
                    );
                }
                if !mine || count > 0 {
                    hint(
                        80 + 76 * (if mine { count } else { widgets::TOTAL }) as i32,
                        "点击设置切换选项，预览与桌面同步更新。",
                    );
                }
            }
            190 => super::detail::CURRENT.with_borrow(|v| {
                let Some(d) = v else { return };
                card(65, 101);
                let label = |x, y, w, t: &str| {
                    c.text(rect(x, y, x + w, y + 12), t, 11, 600, p.ink, DT_LEFT, false)
                };
                label(131, 69, 28, "收纳方式");
                label(202, 69, 31, "图标风格");
                label(288, 69, 29, "图标大小");
                let badge = rect(160, 70, 193, 80);
                c.block(badge, p.active, p.active, 6);
                c.text(
                    badge,
                    super::detail::kind(d.state.kind),
                    11,
                    600,
                    p.accent,
                    DT_CENTER,
                    false,
                );
                label(131, 85, 28, "盒子尺寸");
                c.block(rect(317, 67, 466, 83), sidebar(&p), p.line, 10);
                c.block(rect(159, 84, 238, 99), sidebar(&p), p.line, 9);
                if d.state.fixed_grid {
                    let (cols, rows) = super::detail::grid(&d.state, d.icon);
                    label(269, 85, 24, &format!("{cols} 列"));
                    label(341, 85, 25, &format!("{rows} 行"));
                } else {
                    label(300, 85, 48, &format!("{} DIP", d.icon));
                }
                card(105, 212);
                // 文件区仅在内容溢出时显示浅灰圆角滑块，不绘制箭头或轨道。
                if let Some((_, thumb, _)) = super::detail::rail(h) {
                    let gray = if MODE.get() == Theme::Dark {
                        0x56637a
                    } else {
                        0xe9e9ec
                    };
                    c.block(thumb, gray, gray, 4);
                }
                c.text(
                    rect(133, 108, 140, 120),
                    "●",
                    9,
                    600,
                    p.accent,
                    DT_LEFT,
                    false,
                );
                c.text(
                    rect(140, 108, 160, 120),
                    "文件",
                    14,
                    700,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                c.text(
                    rect(163, 108, 278, 120),
                    "双击打开，Delete 移除",
                    11,
                    400,
                    p.muted,
                    DT_LEFT,
                    false,
                );
                let tag = rect(432, 109, 459, 119);
                c.block(tag, sidebar(&p), sidebar(&p), 6);
                c.text(
                    tag,
                    &format!("{} 项", d.state.items.len()),
                    11,
                    600,
                    p.muted,
                    DT_CENTER,
                    false,
                );
            }),
            185 => {
                card(63, 242);
                heading(66, "按项目或收纳盒名称查找");
                c.block(rect(134, 77, 454, 96), p.card, p.line, 8);
                hint(
                    205,
                    if super::RESULTS.with_borrow(Vec::is_empty) {
                        "暂无匹配项，请尝试其他名称"
                    } else {
                        "双击结果，或选择项目后按 Enter 打开"
                    },
                );
            }
            170 => {
                let count = super::ARCHIVE.with_borrow(Vec::len);
                hint(62, "归档后收纳盒会从桌面隐藏，文件和布局都会保留。");
                card(77, 242);
                if count == 0 {
                    let tile = rect(283, 133, 307, 154);
                    c.block(tile, p.active, p.active, 24);
                    c.text(tile, "\u{e7b8}", 22, 400, p.accent, DT_CENTER, true);
                    c.text(
                        rect(130, 158, 460, 171),
                        "还没有归档的收纳盒",
                        15,
                        700,
                        p.ink,
                        DT_CENTER,
                        false,
                    );
                    c.text(
                        rect(130, 171, 460, 184),
                        "在设置中选择「归档此盒」，即可在这里恢复",
                        12,
                        400,
                        p.muted,
                        DT_CENTER,
                        false,
                    );
                }
            }
            173 => {
                for (y, t, body, note) in [
                    (
                        63,
                        "普通收纳盒",
                        "拖入时先备份，再将原件移入 DeskCaddy。",
                        "适合同盘临时文件。原位置不再保留文件。",
                    ),
                    (
                        122,
                        "映射收纳盒",
                        "只记录原路径，不移动、复制或删除源文件。",
                        "推荐用于项目目录、大文件和经常使用的文档。",
                    ),
                    (
                        181,
                        "快捷方式盒",
                        "延续旧版的快捷方式规则，文件和文件夹只生成链接。",
                        "个人桌面快捷方式默认移入，按住 Ctrl 可保留原件。",
                    ),
                ] {
                    card(y, y + 55);
                    heading(y + 6, t);
                    hint(y + 19, body);
                    c.text(
                        rect(130, y + 32, 354, y + 45),
                        note,
                        11,
                        400,
                        p.muted,
                        DT_LEFT,
                        false,
                    );
                }
            }
            172 => {
                // 品牌横幅沿用应用资源，关于页不引用其他产品的身份信息。
                let banner = rect(124, 63, 466, 93);
                c.block(banner, p.button, p.button, 15);
                let state = SaveDC(dc);
                let curve = CreateRoundRectRgn(
                    banner.left,
                    banner.top,
                    banner.right + 1,
                    banner.bottom + 1,
                    c.px(30),
                    c.px(30),
                );
                ExtSelectClipRgn(dc, Some(curve), RGN_AND);
                let _ = DeleteObject(curve.into());
                for x in banner.left..banner.right {
                    let n = ((x - banner.left) * 100 / (banner.right - banner.left)) as u32;
                    let col = ((45 - 45 * n / 100) << 16)
                        | ((143 - 41 * n / 100) << 8)
                        | (240 - 37 * n / 100);
                    SetDCBrushColor(dc, rgb(col));
                    FillRect(
                        dc,
                        &RECT {
                            left: x,
                            right: x + 1,
                            ..banner
                        },
                        HBRUSH(GetStockObject(DC_BRUSH).0),
                    );
                }
                let _ = RestoreDC(dc, state);
                let icon = rect(130, 68, 152, 88);
                let _ = DrawIconEx(
                    dc,
                    icon.left,
                    icon.top,
                    app_icon(false),
                    icon.right - icon.left,
                    icon.right - icon.left,
                    0,
                    None,
                    DI_NORMAL,
                );
                c.text(
                    rect(158, 67, 450, 81),
                    "DeskCaddy",
                    21,
                    700,
                    0xffffff,
                    DT_LEFT,
                    false,
                );
                c.text(
                    rect(158, 80, 450, 90),
                    // 直接使用 Cargo 包版本，避免界面残留过期的试用修订号。
                    concat!(
                        "轻量级 Windows 桌面收纳工具   ·   ",
                        env!("CARGO_PKG_VERSION")
                    ),
                    11,
                    400,
                    0xffffff,
                    DT_LEFT,
                    false,
                );
                card(97, 179);
                heading(102, "使用说明");
                hint(
                    115,
                    "将文件或文件夹拖至蓝色虚线框，松手收纳。单击图标打开目标。",
                );
                hint(
                    126,
                    "普通收纳盒会把原件移入应用数据目录。映射收纳盒只保存原路径。",
                );
                hint(
                    137,
                    "快捷方式盒保留原版行为，按住 Ctrl 拖入桌面快捷方式可保留原件。",
                );
                c.block(rect(130, 150, 460, 164), p.active, p.active, 8);
                c.text(
                    rect(134, 150, 458, 164),
                    "建议项目目录、大文件或正在使用的文档优先选择映射收纳盒。",
                    12,
                    600,
                    p.accent,
                    DT_LEFT,
                    false,
                );
                hint(
                    165,
                    "适用于 Windows 11 x64。使用其他系统版本时，部分视觉效果可能不同。",
                );
                super::ABOUT.with(|a| {
                    card(183, 222);
                    heading(188, "赞助作者");
                    hint(
                        201,
                        if a.note.is_empty() {
                            "感谢你对 DeskCaddy 的支持。"
                        } else {
                            &a.note
                        },
                    );
                    // 两组资料共用相同的列宽、行距和仓库卡片，原项目排在本项目之后。
                    for (top, title, values, repo_title, repo) in [
                        (
                            super::page::DEVELOPER_TOP,
                            "开发者",
                            [a.author.as_str(), &a.email, &a.website, &a.license],
                            "项目仓库",
                            a.repository.as_str(),
                        ),
                        (
                            super::page::SOURCE_TOP,
                            "源作者 · WitchDrawer",
                            [
                                "Thewitchcat",
                                super::SOURCE_EMAIL,
                                super::SOURCE_SITE,
                                "CC BY-NC-SA 4.0",
                            ],
                            "原项目仓库",
                            super::SOURCE_REPO,
                        ),
                    ] {
                        card(top, top + 59);
                        heading(top + 4, title);
                        for (i, (key, value)) in ["作者", "邮箱", "网站", "开源协议"]
                            .into_iter()
                            .zip(values)
                            .enumerate()
                        {
                            let y = top + 16 + i as i32 * 10;
                            c.text(
                                rect(130, y, 168, y + 10),
                                key,
                                11,
                                400,
                                p.muted,
                                DT_LEFT,
                                false,
                            );
                            let color = if value.is_empty() {
                                p.muted
                            } else if i == 0 {
                                p.ink
                            } else {
                                p.accent
                            };
                            c.text(
                                rect(171, y, 380, y + 10),
                                if value.is_empty() { "—" } else { value },
                                12,
                                500,
                                color,
                                DT_LEFT,
                                false,
                            );
                        }
                        card(top + 63, top + super::page::GROUP_HEIGHT);
                        heading(top + 64, repo_title);
                        c.text(
                            rect(130, top + 75, 360, top + 86),
                            repo,
                            11,
                            400,
                            p.muted,
                            DT_LEFT,
                            false,
                        );
                    }
                });
            }
            _ => {
                card(63, 163);
                heading(67, "主题与外观");
                let theme = match MODE.get() {
                    Theme::Light => "清透雅致",
                    Theme::Dark => "暗黑曜石",
                    Theme::Glass => "全透水晶",
                };
                hint(77, &format!("当前风格：{theme}"));
                c.text(
                    rect(130, 129, 400, 139),
                    "面板跟随透明度",
                    11,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                hint(139, "让控制面板与收纳盒使用相同的透明度设置");
                card(166, 197);
                heading(171, "快捷键");
                hint(181, "使用全局快捷键临时唤出桌面收纳盒");
                c.block(rect(360, 169, 459, 184), p.active, p.active, 8);
                c.text(
                    rect(280, 184, 458, 195),
                    if super::CONFLICT.get() {
                        "快捷键已被占用，请换一个组合"
                    } else {
                        "修改后点击保存设置"
                    },
                    11,
                    400,
                    p.muted,
                    DT_RIGHT,
                    false,
                );
                card(201, 287);
                heading(205, "布局预设");
                hint(216, "Ctrl+Alt+1/2/3 切换位置、尺寸、透明度和显隐");
                for (i, value) in super::SLOTS.get().iter().enumerate() {
                    let y = 227 + 19 * i as i32;
                    c.block(rect(130, y, 459, y + 15), sidebar(&p), p.line, 8);
                    c.text(
                        rect(135, y, 242, y + 15),
                        &format!("布局 {}", i + 1),
                        12,
                        500,
                        p.ink,
                        DT_LEFT,
                        false,
                    );
                    c.text(
                        rect(175, y, 365, y + 15),
                        &value.map_or("未记录".into(), |n| format!("已记录 {n} 个收纳盒")),
                        11,
                        400,
                        p.muted,
                        DT_LEFT,
                        false,
                    );
                }
                card(291, 370);
                heading(296, "玻璃效果");
                hint(327, "点击左侧收纳盒，单独设置图标风格、大小和盒子尺寸");
                c.text(
                    rect(130, 309, 208, 325),
                    "圆角半径",
                    12,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                c.block(rect(215, 308, 456, 326), sidebar(&p), p.line, 9);
                heading(344, "背景磨砂");
                hint(
                    356,
                    match super::BLUR_NOTICE.get() {
                        "" => "只模糊收纳盒后方的画面，保持图标和文字清晰",
                        notice => notice,
                    },
                );
                card(374, 440);
                heading(380, "收纳盒管理");
                c.text(
                    rect(201, 380, 370, 392),
                    &selected_name(),
                    12,
                    400,
                    p.muted,
                    DT_RIGHT,
                    false,
                );
                card(444, 499);
                heading(448, "备份目录");
                hint(460, "移入前自动备份。输入完整目录，留空使用默认位置。");
                c.block(rect(133, 471, 457, 491), p.card, p.line, 8);
                card(503, 560);
                heading(506, "桌面与启动");
                card(563, 588);
                super::NOTICE.with_borrow(|msg| {
                    c.text(
                        rect(131, 566, 300, 585),
                        if msg.is_empty() {
                            "外观自动保存，其他设置请点击保存"
                        } else {
                            msg
                        },
                        11,
                        400,
                        p.muted,
                        DT_LEFT,
                        false,
                    )
                });
                for (i, y, label, x, unit) in [
                    (0, 87, "桌面盒子不透明度", 182, "%"),
                    (3, 101, "盒子边线不透明度", 182, "%"),
                    (4, 115, "图标背景框不透明度", 192, "%"),
                ] {
                    c.text(
                        rect(130, y, x, y + 13),
                        label,
                        11,
                        400,
                        p.muted,
                        DT_LEFT,
                        false,
                    );
                    let tag = rect(432, y + 1, 457, y + 12);
                    c.block(tag, p.card, p.line, 8);
                    c.text(
                        tag,
                        &format!("{}{unit}", super::VALUES.get()[i]),
                        11,
                        500,
                        p.ink,
                        DT_CENTER,
                        false,
                    );
                }
            }
        }
        let _ = RestoreDC(dc, saved);
    }
}

/// 使用真实滑块矩形定位蓝色进度和圆形手柄，保持鼠标命中与显示一致。
pub(super) fn slider(info: &windows::Win32::UI::Controls::NMCUSTOMDRAW) {
    unsafe {
        let h = info.hdr.hwndFrom;
        let dc = info.hdc;
        let saved = SaveDC(dc);
        let c = Canvas {
            layered: false,
            dc,
            scale: windows::Win32::UI::HiDpi::GetDpiForWindow(h) as f32 / 96.,
        };
        let px = |n| c.px(n);
        let p = palette();
        let mut r = RECT::default();
        let _ = GetClientRect(h, &mut r);
        c.block(r, p.card, p.card, 0);
        let mut thumb = RECT::default();
        SendMessageW(
            h,
            windows::Win32::UI::Controls::TBM_GETTHUMBRECT,
            None,
            Some(LPARAM((&raw mut thumb) as isize)),
        );
        let x = (thumb.left + thumb.right) / 2;
        let y = r.bottom / 2;
        let track = RECT {
            left: px(6),
            right: r.right - px(6),
            top: y - px(2),
            bottom: y + px(2),
        };
        c.block(track, p.line, p.line, 2);
        if x > track.left {
            c.block(RECT { right: x, ..track }, p.accent, p.accent, 2);
        }
        let dot = |d| RECT {
            left: x - px(d),
            right: x + px(d),
            top: y - px(d),
            bottom: y + px(d),
        };
        c.block(dot(9), 0xffffff, p.line, 9);
        c.block(dot(6), p.accent, p.accent, 6);
        if super::KEY_FOCUS.get() && windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() == h {
            let _ = DrawFocusRect(dc, &r);
        }
        let _ = RestoreDC(dc, saved);
    }
}

/// 先获取文本长度再分配缓冲，支持长名称与同名收纳盒。
fn row_text(list: HWND, index: usize) -> String {
    unsafe {
        let row = Some(WPARAM(index));
        let len = SendMessageW(list, LB_GETTEXTLEN, row, None).0;
        if len < 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let read = SendMessageW(
            list,
            LB_GETTEXT,
            row,
            Some(LPARAM(buf.as_mut_ptr() as isize)),
        )
        .0;
        String::from_utf16_lossy(&buf[..read.max(0) as usize])
    }
}

/// Windows 负责控件命中和键盘交互，本函数只绘制单个控件的当前状态。
pub(super) fn draw(item: &DRAWITEMSTRUCT) {
    let dc = item.hDC;
    let r = item.rcItem;
    let id = item.CtlID;
    let p = palette();
    let mode = MODE.get();
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0 && (id != 103 || super::TAB.get() == 190);

    // 安全：系统传入的 DC 仅在本次 WM_DRAWITEM 有效。
    unsafe {
        let saved = SaveDC(dc);
        let c = Canvas {
            layered: false,
            dc,
            scale: windows::Win32::UI::HiDpi::GetDpiForWindow(item.hwndItem) as f32 / 96.,
        };
        let px = |n| c.px(n);
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(item.hwndItem, &mut buf);
        let caption = String::from_utf16_lossy(&buf[..len as usize]);
        let mid = (r.top + r.bottom) / 2;
        // 自绘控件先补齐所在分区底色，圆角之外不露白边。
        let base = if matches!(id, 191 | 234..=236) && p.bg != 0 {
            p.bg
        } else if matches!(id, 103 | 104 | 170..=173 |160..=165 |230) {
            sidebar(&p)
        } else {
            p.card
        };
        c.block(r, base, base, 0);
        match id {
            210..=213 => {
                // 旧配置可以保存任意半径，展示最接近的档位但不自动改写原值。
                let radius = super::VALUES.get()[1];
                let on = super::RADII
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, v)| (radius - i32::from(**v)).abs())
                    .is_some_and(|(i, _)| i == (id - 210) as usize);
                c.block(r, sidebar(&p), sidebar(&p), 0);
                if on {
                    c.block(r, p.button, p.button, 9);
                }
                c.text(
                    r,
                    &caption,
                    12,
                    if on { 600 } else { 400 },
                    if on { 0xffffff } else { p.muted },
                    DT_CENTER,
                    false,
                );
            }
            220..=225 => {
                let ink = if id == 225 { 0xe54847 } else { p.ink };
                if selected || item.itemState.0 & ODS_HOTLIGHT.0 != 0 {
                    c.block(r, sidebar(&p), sidebar(&p), 7);
                }
                c.text(
                    RECT { right: px(28), ..r },
                    [
                        "\u{e7b3}", "\u{e72e}", "\u{e81d}", "\u{ed1a}", "\u{e8d2}", "\u{e74d}",
                    ][(id - 220) as usize],
                    13,
                    400,
                    if id == 225 { ink } else { p.muted },
                    DT_CENTER,
                    true,
                );
                c.text(
                    RECT { left: px(32), ..r },
                    &caption,
                    12,
                    400,
                    ink,
                    DT_LEFT,
                    false,
                );
            }
            227 => {
                c.block(r, p.button, p.button, 10);
                c.text(r, "确认", 12, 600, 0xffffff, DT_CENTER, false);
            }

            190 => super::detail::CURRENT.with_borrow(|v| {
                let Some(d) = v else { return };
                let Some(it) = d.state.items.get(item.itemID as usize) else {
                    return;
                };
                let back = if selected { p.active } else { p.card };
                c.block(r, back, back, 0);
                let side = d.pixels as i32;
                // STA 缓存给出预乘 BGRA。仅合成列表当前行，不在绘制回调中操作文件。
                let pixels = super::APP.with(|s| {
                    s.try_borrow_mut()
                        .ok()?
                        .as_mut()?
                        .icons
                        .as_mut()?
                        .pixels(it, d.pixels)
                        .map(|v| v.to_vec())
                });
                if let Some(mut pixels) = pixels {
                    for pixel in pixels.chunks_exact_mut(4) {
                        let k = 255 - u32::from(pixel[3]);
                        for (i, ch) in pixel.iter_mut().take(3).enumerate() {
                            *ch = ch.saturating_add((((back >> (i * 8)) & 255) * k / 255) as u8);
                        }
                    }
                    let info = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as _,
                            biWidth: side,
                            biHeight: -side,
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    StretchDIBits(
                        dc,
                        px(12),
                        mid - side / 2,
                        side,
                        side,
                        0,
                        0,
                        side,
                        side,
                        Some(pixels.as_ptr().cast()),
                        &info,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                } else {
                    c.text(
                        RECT { right: px(44), ..r },
                        "\u{e7c3}",
                        18,
                        400,
                        p.accent,
                        DT_CENTER,
                        true,
                    );
                }
                let path = crate::store::item_path(&d.paths, it);
                let path = crate::session::shell_path(&path).unwrap_or(path);
                let label = if crate::links::is_shortcut(&path)
                    && !matches!(it.target, Some(crate::model::Target::Stored { .. }))
                {
                    std::path::Path::new(&it.name)
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&it.name)
                } else {
                    &it.name
                };
                c.text(
                    RECT {
                        left: px(49),
                        bottom: mid + px(2),
                        ..r
                    },
                    label,
                    13,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                c.text(
                    RECT {
                        left: px(49),
                        top: mid - px(2),
                        ..r
                    },
                    &path.to_string_lossy(),
                    11,
                    400,
                    p.muted,
                    DT_LEFT,
                    false,
                );
            }),
            191 => super::detail::CURRENT.with_borrow(|v| {
                let Some(d) = v else { return };
                let over = crate::win::drop_target::panel_hover();
                c.block(
                    r,
                    if over { p.active } else { p.card },
                    if selected || over { p.accent } else { p.line },
                    12,
                );
                let tile = RECT {
                    left: px(12),
                    right: px(48),
                    top: mid - px(18),
                    bottom: mid + px(18),
                };
                c.block(tile, p.active, p.active, 10);
                c.text(tile, "\u{e896}", 18, 400, p.accent, DT_CENTER, true);
                c.text(
                    RECT {
                        left: px(59),
                        top: mid - px(20),
                        bottom: mid + px(2),
                        ..r
                    },
                    "拖入文件到当前收纳盒",
                    13,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                let sub = if d.paths.is_preview() {
                    "预览模式下，从外部拖入的快捷方式、文件和文件夹只记录路径"
                } else {
                    match d.state.kind {
                        crate::model::Kind::Managed => "确认后将原件移入普通收纳盒",
                        crate::model::Kind::Mapped => "只保存原路径，原件留在原处",
                        _ => "文件和目录生成快捷方式，个人桌面快捷方式默认移入",
                    }
                };
                c.text(
                    RECT {
                        left: px(59),
                        top: mid,
                        bottom: mid + px(20),
                        ..r
                    },
                    sub,
                    11,
                    400,
                    p.muted,
                    DT_LEFT,
                    false,
                );
                let badge = RECT {
                    left: r.right - px(99),
                    right: r.right - px(12),
                    top: mid - px(12),
                    bottom: mid + px(12),
                };
                c.block(badge, sidebar(&p), sidebar(&p), 7);
                c.text(
                    badge,
                    if over {
                        "松手添加"
                    } else {
                        "拖放即可整理"
                    },
                    11,
                    400,
                    p.muted,
                    DT_CENTER,
                    false,
                );
            }),
            192..=205 => super::detail::CURRENT.with_borrow(|v| {
                let Some(d) = v else { return };
                let b = &d.state;
                let active = match id {
                    192..=195 => d.icon == super::detail::SIZES[(id - 192) as usize],
                    196 => !b.fixed_grid,
                    197 => b.fixed_grid,
                    _ => false,
                };
                let name = match id {
                    198 => {
                        if b.classic {
                            "原生图标"
                        } else {
                            "现代图标"
                        }
                    }
                    199 => {
                        if b.alphabetical {
                            "↕ 排序 · 名称"
                        } else {
                            "↕ 排序 · 自由"
                        }
                    }
                    200 => "\u{e70f}",
                    201 => "\u{e712}",
                    _ => &caption,
                };
                let header = (199..=201).contains(&id);
                let fill = if active && matches!(id, 196 | 197) {
                    p.button
                } else if header {
                    if p.bg == 0 { p.card } else { p.bg }
                } else if active {
                    p.card
                } else {
                    sidebar(&p)
                };
                if matches!(id, 192..=197) {
                    c.block(r, sidebar(&p), sidebar(&p), 0);
                }
                if header {
                    c.block(r, fill, fill, 0);
                }
                c.block(r, fill, if active { p.line } else { fill }, 9);
                let color = if active && matches!(id, 196 | 197) {
                    0xffffff
                } else if id == 199 {
                    p.accent
                } else if active || id == 198 {
                    p.ink
                } else {
                    p.muted
                };
                c.text(
                    r,
                    name,
                    if matches!(id, 200 | 201) { 15 } else { 11 },
                    if active { 600 } else { 400 },
                    color,
                    DT_CENTER,
                    matches!(id, 200 | 201),
                );
                if super::KEY_FOCUS.get()
                    && item.itemState.0 & ODS_FOCUS.0 != 0
                    && item.itemState.0 & windows::Win32::UI::Controls::ODS_NOFOCUSRECT.0 == 0
                {
                    let _ = DrawFocusRect(dc, &r);
                }
            }),

            118
            | 137
            | 160..=165
            | 170..=172
            | 174
            | 176..=178
            | 180..=185
            | 188
            | 206..=209
            | 214..=216
            | 230..=236
            | 238
            | 239
            | 260
            | 265
            | 270
            | 275 | 280 | 285 | 290 | 295
            | 240..=259
            | 261..=264
            | 266..=269
            | 271..=274 | 276..=279 | 281..=284 | 286..=289 | 291..=294 => {
                // 底部导航遵循当前页的选中状态，布局行保持浅色底。
                let nav = (170..=172).contains(&id) || id == 230;
                let plugin_tab = matches!(id, 234 | 235);
                let on = if plugin_tab {
                    super::widgets::MINE.get() == (id == 235)
                } else {
                    super::TAB.get() == id as i32
                };
                let hot = selected || item.itemState.0 & ODS_HOTLIGHT.0 != 0;
                let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
                let caption = match (id, disabled) {
                    (182, true) => "暂未开放",
                    (183, true) => "未配置网站",
                    _ => caption.as_str(),
                };
                let solid = (matches!(id, 174 | 176 | 177 | 181 | 182 | 188 | 207 | 209 | 216 | 236)
                    || (matches!(id, 231 | 232 | 238 | 239 | 260 | 265 | 270 | 275 | 280 | 285 | 290 | 295)
                        && !super::widgets::enabled(super::widgets::index(id as i32))))
                    && !disabled;
                let secondary = matches!(
                    id,
                    206 | 231 | 232 | 238 | 239 | 260 | 265 | 270 | 275 | 280 | 285 | 290 | 295 | 233 | 208 | 240..=259 | 261..=264 | 266..=269 | 271..=274 | 276..=279 | 281..=284 | 286..=289 | 291..=294
                ) && !solid;
                let fill = if solid {
                    p.button
                } else if on || hot {
                    p.active
                } else if matches!(id, 160..=165 | 118) {
                    sidebar(&p)
                } else {
                    base
                };
                let color = if disabled {
                    p.muted
                } else if solid {
                    0xffffff
                } else if on || hot || (!nav && !plugin_tab && id != 118) {
                    p.accent
                } else {
                    p.muted
                };
                if plugin_tab {
                    // 选中页使用短下划线，与卡片操作按钮区分。
                    if on {
                        c.block(
                            RECT {
                                top: r.bottom - px(3),
                                ..r
                            },
                            p.button,
                            p.button,
                            2,
                        );
                    }
                } else {
                    c.block(
                        r,
                        fill,
                        if on {
                            p.accent
                        } else if secondary {
                            p.line
                        } else {
                            fill
                        },
                        9,
                    );
                }
                if nav {
                    c.text(
                        RECT {
                            bottom: mid + px(4),
                            ..r
                        },
                        match id {
                            230 => "\u{e74c}",
                            170 => "\u{e7b8}",
                            171 => "\u{e713}",
                            _ => "\u{e946}",
                        },
                        17,
                        400,
                        color,
                        DT_CENTER,
                        true,
                    );
                }
                c.text(
                    RECT {
                        top: if nav { mid + px(1) } else { r.top },
                        ..r
                    },
                    &caption,
                    if plugin_tab {
                        14
                    } else if id == 118 {
                        10
                    } else {
                        12
                    },
                    if on || solid { 600 } else { 400 },
                    color,
                    DT_CENTER,
                    false,
                );
                if super::KEY_FOCUS.get()
                    && item.itemState.0 & ODS_FOCUS.0 != 0
                    && item.itemState.0 & windows::Win32::UI::Controls::ODS_NOFOCUSRECT.0 == 0
                {
                    let _ = DrawFocusRect(dc, &r);
                }
            }
            135 | 136 => {
                // 开关沿用按钮原生命中、键盘操作与可访问名称。
                let on = if id == 136 {
                    super::FOLLOW.get()
                } else {
                    super::FROST.get()
                };
                let y = mid - px(11);
                let track = RECT {
                    left: px(3),
                    right: r.right - px(3),
                    top: y,
                    bottom: mid + px(11),
                };
                c.block(track, if on { p.button } else { p.line }, p.line, 11);
                let x = if on {
                    track.right - px(20)
                } else {
                    track.left + px(2)
                };
                c.block(
                    RECT {
                        left: x,
                        right: x + px(18),
                        top: y + px(2),
                        bottom: mid + px(9),
                    },
                    if on { 0xffffff } else { p.ink },
                    if on { 0xffffff } else { p.ink },
                    9,
                );
                if super::KEY_FOCUS.get() && item.itemState.0 & ODS_FOCUS.0 != 0 {
                    let _ = DrawFocusRect(dc, &r);
                }
            }
            140 | 141 => {
                // 原生按钮仍负责焦点、点击及无障碍名称。
                if selected {
                    c.block(r, p.active, p.active, 8);
                }
                c.text(
                    r,
                    if id == 140 { "\u{e921}" } else { "\u{e8bb}" },
                    12,
                    400,
                    p.muted,
                    DT_CENTER,
                    true,
                );
                if super::KEY_FOCUS.get() && item.itemState.0 & ODS_FOCUS.0 != 0 {
                    let _ = DrawFocusRect(dc, &r);
                }
            }
            101 => {
                let side = px(32);
                let _ = DrawIconEx(
                    dc,
                    0,
                    mid - side / 2,
                    app_icon(false),
                    side,
                    side,
                    0,
                    None,
                    DI_NORMAL,
                );
                let x = side + px(11);
                c.text(
                    RECT { left: x, ..r },
                    "DeskCaddy",
                    16,
                    600,
                    p.ink,
                    DT_LEFT,
                    false,
                );
                c.text(
                    RECT {
                        left: r.right * 57 / 100,
                        ..r
                    },
                    &caption,
                    11,
                    400,
                    p.muted,
                    DT_LEFT,
                    false,
                );
            }
            104 => {
                c.text(r, "收纳盒", 13, 600, p.muted, DT_LEFT, false);
                let count = super::IDS.with_borrow(Vec::len);
                c.text(r, &count.to_string(), 13, 600, p.muted, DT_RIGHT, false);
            }
            103 | 179 if item.itemID != u32::MAX => {
                // 用系统列表自身的文本作为绘制数据，选中行与键盘焦点一致。
                {
                    let value = row_text(item.hwndItem, item.itemID as usize);
                    let (name, desc) = value.split_once('\t').unwrap_or((&value, ""));
                    let inner = RECT {
                        left: 0,
                        right: r.right,
                        top: r.top + px(4),
                        bottom: r.bottom - px(4),
                    };
                    if selected {
                        c.block(inner, p.active, p.active, 10);
                    }
                    let ink = p.accent;
                    let tile = if selected { p.card } else { p.active };
                    c.block(
                        RECT {
                            left: px(12),
                            right: px(45),
                            top: mid - px(16),
                            bottom: mid + px(16),
                        },
                        tile,
                        tile,
                        9,
                    );
                    let glyph = if desc.contains("原路径") {
                        "\u{e71b}"
                    } else if desc.contains("生成链接") || desc.contains("快捷方式") {
                        "\u{e8a7}"
                    } else if desc.contains("圆形") {
                        "\u{ea3a}"
                    } else {
                        "\u{e7b8}"
                    };
                    c.text(
                        RECT {
                            left: px(15),
                            right: px(42),
                            ..r
                        },
                        glyph,
                        16,
                        400,
                        ink,
                        DT_CENTER,
                        true,
                    );
                    c.text(
                        RECT {
                            left: px(52),
                            right: r.right - px(12),
                            top: mid - px(23),
                            bottom: mid + px(1),
                            ..r
                        },
                        name,
                        13,
                        600,
                        p.ink,
                        DT_LEFT,
                        false,
                    );
                    c.text(
                        RECT {
                            left: px(52),
                            right: r.right - px(12),
                            top: mid,
                            bottom: mid + px(22),
                            ..r
                        },
                        desc,
                        11,
                        400,
                        p.muted,
                        DT_LEFT,
                        false,
                    );
                    if selected {
                        let marker = RECT {
                            left: px(6),
                            right: px(9),
                            top: mid - px(9),
                            bottom: mid + px(9),
                        };
                        c.block(marker, ink, ink, 2);
                    }
                }
            }
            103 | 179 => {}
            _ => {
                let theme = (120..=122).contains(&id);
                let on = id
                    == match mode {
                        Theme::Dark => 120,
                        Theme::Light => 121,
                        Theme::Glass => 122,
                    };
                if theme {
                    // 主题选中态复用主按钮颜色，键盘焦点独立绘制。
                    let (fill, line, ink) = if on {
                        (p.button, p.button, 0xffffff)
                    } else {
                        (p.card, p.line, p.ink)
                    };
                    c.block(r, fill, line, 10);
                    c.text(
                        r,
                        &caption,
                        12,
                        if on { 600 } else { 400 },
                        ink,
                        DT_CENTER,
                        false,
                    );
                    if super::KEY_FOCUS.get()
                        && item.itemState.0 & ODS_FOCUS.0 != 0
                        && item.itemState.0 & windows::Win32::UI::Controls::ODS_NOFOCUSRECT.0 == 0
                    {
                        let _ = DrawFocusRect(dc, &r);
                    }
                    let _ = RestoreDC(dc, saved);
                    return;
                }
                let primary = matches!(id, 110 | 151 | 173);
                let hot = selected || (item.itemState.0 & ODS_HOTLIGHT.0 != 0);
                let (fill, line, ink) = if primary {
                    (p.button, p.button, 0xffffff)
                } else if hot {
                    (p.active, p.accent, p.accent)
                } else {
                    if matches!(id, 115 | 117) {
                        (base, base, p.muted)
                    } else if id == 118 {
                        (sidebar(&p), p.line, p.ink)
                    } else {
                        (p.card, p.line, p.ink)
                    }
                };
                let ink = if item.itemState.0 & ODS_DISABLED.0 != 0 {
                    p.muted
                } else {
                    ink
                };
                c.block(r, fill, line, 10);
                let icon = match id {
                    151 => "\u{e74e}",
                    152 => "\u{e7a7}",
                    110 | 173 => "\u{e710}",
                    175 => "\u{e7b8}",
                    111 => "\u{e70f}",
                    112 => "\u{e7c1}",
                    113 => "\u{e70d}",
                    114 => "\u{e777}",
                    115 => "\u{e7f4}",
                    116 => "\u{e718}",
                    117 => "\u{e81c}",
                    118 => "\u{e713}",
                    _ => "",
                };
                let gap = px(7);
                let size = if primary { 13 } else { 11 };
                let left = (r.right - px(size * caption.chars().count() as i32 + 16) - gap) / 2;
                c.text(
                    RECT {
                        left,
                        right: left + px(17),
                        ..r
                    },
                    icon,
                    15,
                    400,
                    if !primary && !hot { p.muted } else { ink },
                    DT_CENTER,
                    true,
                );
                c.text(
                    RECT {
                        left: left + px(17) + gap,
                        ..r
                    },
                    &caption,
                    size,
                    if primary { 600 } else { 400 },
                    ink,
                    DT_LEFT,
                    false,
                );
                if super::KEY_FOCUS.get()
                    && (item.itemState.0 & ODS_FOCUS.0 != 0)
                    && !(item.itemState.0 & windows::Win32::UI::Controls::ODS_NOFOCUSRECT.0 != 0)
                {
                    let _ = DrawFocusRect(
                        dc,
                        &RECT {
                            left: px(6),
                            top: px(5),
                            right: r.right - px(6),
                            bottom: r.bottom - px(5),
                        },
                    );
                }
            }
        }
        let _ = RestoreDC(dc, saved);
    }
}

/// 浮层使用面板配色；分隔线将删除操作与显示选项分开。
pub(super) fn floating(h: HWND, w: WPARAM) {
    // 安全：仅在擦除消息中借用 DC，绘制后恢复状态。
    unsafe {
        let dc = HDC(w.0 as _);
        let saved = SaveDC(dc);
        let p = palette();
        let c = Canvas {
            layered: false,
            dc,
            scale: windows::Win32::UI::HiDpi::GetDpiForWindow(h) as f32 / 96.,
        };
        let mut r = RECT::default();
        let _ = GetClientRect(h, &mut r);
        c.block(r, p.card, p.line, 13);
        if GetDlgItem(Some(h), 226).is_ok() {
            c.block(area(h, 6, 6, 101, 23), p.card, p.accent, 10);
        } else {
            let mut line = area(h, 8, 80, 86, 81);
            line.bottom = line.top + 1;
            c.block(line, p.line, p.line, 0);
        }
        let _ = RestoreDC(dc, saved);
    }
}
