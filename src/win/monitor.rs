//! 屏幕识别与坐标换算。
//!
//! 任务 08：跨屏拖动保持视觉尺寸稳定，副屏离线时也能找到收纳盒。
//!
//! - 屏幕用**显示目标设备路径**识别（`DISPLAYCONFIG_TARGET_DEVICE_NAME.monitorDevicePath`），
//!   它在拔插和重启后保持不变；取不到时才退回 GDI 设备名。
//! - 布局记录的是**相对所在屏幕工作区左上角的 DIP**，因此换屏或换缩放都不丢位置。
//! - 屏幕离线或工作区变化时只做**临时摆放**，绝不把临时坐标写回记录。
//!
//! 这里的换算与摆放决策是纯函数，只有 [`enumerate`] 接触系统。

use crate::model::{Layout, PRIMARY_SCREEN};

/// 物理像素矩形，坐标是虚拟屏幕坐标（副屏在左或上时为负）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    /// 宽度（物理像素）。
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    /// 高度（物理像素）。
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// `other` 是否完整落在本矩形内。
    pub fn contains(&self, other: &Rect) -> bool {
        other.left >= self.left
            && other.top >= self.top
            && other.right <= self.right
            && other.bottom <= self.bottom
    }

    /// 与 `other` 的重叠面积（物理像素平方），不相交时为 0。
    pub fn overlap(&self, other: &Rect) -> i64 {
        let w = (self.right.min(other.right) - self.left.max(other.left)).max(0) as i64;
        let h = (self.bottom.min(other.bottom) - self.top.max(other.top)).max(0) as i64;
        w * h
    }
}

/// 一块屏幕的当前状态。
#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    /// 稳定标识：显示目标设备路径；取不到时退回 GDI 设备名。
    pub id: String,
    /// GDI 设备名（`\\.\DISPLAYn`），只用于对照与兜底。
    pub gdi_name: String,
    /// 工作区（去掉任务栏等），物理像素。
    pub work: Rect,
    /// 整块屏幕，物理像素。
    pub bounds: Rect,
    /// 有效 DPI。
    pub dpi: u32,
    /// 是否主屏。
    pub primary: bool,
}

/// 摆放来源：按原记录摆放，还是临时挪到可用工作区。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// 记录里的屏幕还在，且窗口完整落在工作区内。
    Recorded,
    /// 屏幕离线或位置越界：临时摆放，**不写回记录**。
    Relocated,
}

/// 一次摆放结果。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
    /// 实际使用的屏幕在列表里的下标。
    pub monitor: usize,
    /// 窗口外框（虚拟屏幕物理像素）。
    pub rect: Rect,
    /// 该屏幕的 DPI。
    pub dpi: u32,
    /// 摆放来源。
    pub placement: Placement,
}

/// DPI 对应的缩放系数。
pub fn scale(dpi: u32) -> f64 {
    dpi.max(1) as f64 / 96.0
}

/// 相对工作区的 DIP 坐标 → 虚拟屏幕物理像素。
///
/// 四舍五入到整像素；工作区左上角可以是负数（副屏在左或上）。
pub fn to_px(monitor: &Monitor, x_dip: i32, y_dip: i32) -> (i32, i32) {
    let s = scale(monitor.dpi);
    let x = monitor.work.left + (x_dip as f64 * s).round() as i32;
    let y = monitor.work.top + (y_dip as f64 * s).round() as i32;
    (x, y)
}

/// 虚拟屏幕物理像素 → 相对工作区的 DIP 坐标。
pub fn to_dip(monitor: &Monitor, x_px: i32, y_px: i32) -> (i32, i32) {
    let s = scale(monitor.dpi);
    let x = ((x_px - monitor.work.left) as f64 / s).round() as i32;
    let y = ((y_px - monitor.work.top) as f64 / s).round() as i32;
    (x, y)
}

/// DIP 尺寸 → 物理像素尺寸。尺寸至少为 1，避免出现退化窗口。
pub fn size_px(monitor: &Monitor, width_dip: i32, height_dip: i32) -> (i32, i32) {
    let s = scale(monitor.dpi);
    let w = (width_dip.max(1) as f64 * s).round().max(1.0) as i32;
    let h = (height_dip.max(1) as f64 * s).round().max(1.0) as i32;
    (w, h)
}

/// 按布局在指定屏幕上算出窗口外框。
pub fn place(monitor: &Monitor, layout: &Layout) -> Rect {
    let (left, top) = to_px(monitor, layout.x, layout.y);
    let (width, height) = size_px(monitor, layout.width, layout.height);
    Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// 把矩形夹进工作区：先缩到不超过工作区，再平移到完全落在工作区内。
fn clamp_into(work: &Rect, rect: Rect) -> Rect {
    let width = rect.width().min(work.width()).max(1);
    let height = rect.height().min(work.height()).max(1);
    let left = rect
        .left
        .clamp(work.left, (work.right - width).max(work.left));
    let top = rect
        .top
        .clamp(work.top, (work.bottom - height).max(work.top));
    Rect {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

/// 按标识找屏幕下标；`"primary"` 视为当前主屏，兼容任务 05 的占位标识。
///
/// 先按稳定标识（设备路径）匹配，再退回 GDI 设备名，两种都不区分大小写。
pub fn find(monitors: &[Monitor], id: &str) -> Option<usize> {
    if id == PRIMARY_SCREEN {
        return monitors
            .iter()
            .position(|m| m.primary)
            .or(if monitors.is_empty() { None } else { Some(0) });
    }
    monitors
        .iter()
        .position(|m| m.id.eq_ignore_ascii_case(id))
        .or_else(|| {
            monitors
                .iter()
                .position(|m| m.gdi_name.eq_ignore_ascii_case(id))
        })
}

/// 决定一个盒窗现在摆在哪里。
///
/// 屏幕还在且位置完整落在工作区内时按原记录摆放；否则临时挪到可用工作区，
/// 返回 [`Placement::Relocated`]，调用方不得把结果写回布局。
pub fn resolve(monitors: &[Monitor], layout: &Layout) -> Option<Placed> {
    if monitors.is_empty() {
        return None;
    }
    // 1. 记录里的屏幕还在：位置落在工作区内就原样摆放，越界（任务栏或分辨率变化）就临时夹回。
    if let Some(index) = find(monitors, &layout.screen) {
        let monitor = &monitors[index];
        let rect = place(monitor, layout);
        let (rect, placement) = if monitor.work.contains(&rect) {
            (rect, Placement::Recorded)
        } else {
            (clamp_into(&monitor.work, rect), Placement::Relocated)
        };
        return Some(Placed {
            monitor: index,
            rect,
            dpi: monitor.dpi,
            placement,
        });
    }
    // 2. 记录里的屏幕不在（拔掉副屏）：临时挪到主屏工作区，原记录保持不变。
    let index = monitors.iter().position(|m| m.primary).unwrap_or(0);
    let monitor = &monitors[index];
    let rect = clamp_into(&monitor.work, place(monitor, layout));
    Some(Placed {
        monitor: index,
        rect,
        dpi: monitor.dpi,
        placement: Placement::Relocated,
    })
}

/// 把窗口外框当成用户主动摆放的结果，换算成要写回布局的（屏幕标识，DIP 坐标）。
///
/// 归属屏幕取与窗口重叠面积最大的那块；完全不相交时退回主屏。
pub fn record(monitors: &[Monitor], rect: &Rect) -> Option<(String, i32, i32)> {
    if monitors.is_empty() {
        return None;
    }
    let index = monitors
        .iter()
        .enumerate()
        .filter(|(_, m)| m.bounds.overlap(rect) > 0)
        .max_by_key(|(_, m)| m.bounds.overlap(rect))
        .map(|(index, _)| index)
        .or_else(|| monitors.iter().position(|m| m.primary))
        .unwrap_or(0);
    let monitor = &monitors[index];
    let (x, y) = to_dip(monitor, rect.left, rect.top);
    Some((monitor.id.clone(), x, y))
}

/// 枚举当前屏幕。取不到设备路径时用 GDI 设备名兜底。
pub fn enumerate() -> Vec<Monitor> {
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    /// 枚举回调：读出工作区、整屏范围与 DPI 后追加到结果里。
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _dc: HDC,
        _clip: *mut windows::Win32::Foundation::RECT,
        data: windows::Win32::Foundation::LPARAM,
    ) -> windows::core::BOOL {
        // SAFETY: data 是 `enumerate` 传入的 `Vec<Monitor>` 裸指针，回调期间独占使用。
        let out = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: 传入的是以 MONITORINFO 打头的 MONITORINFOEXW，cbSize 已按扩展结构填写。
        let ok = unsafe {
            GetMonitorInfoW(
                monitor,
                &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
            )
        };
        if !ok.as_bool() {
            // 单块屏幕读取失败不影响其余屏幕。
            return windows::core::BOOL(1);
        }
        let gdi_name = wide_to_string(&info.szDevice);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: 输出指针指向栈上的 u32；失败时保留 96 的默认值。
        let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        out.push(Monitor {
            id: String::new(),
            gdi_name,
            work: to_rect(&info.monitorInfo.rcWork),
            bounds: to_rect(&info.monitorInfo.rcMonitor),
            dpi: dpi_x.max(48),
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
        windows::core::BOOL(1)
    }

    let mut out: Vec<Monitor> = Vec::new();
    // SAFETY: 回调只使用我们传入的 Vec，枚举期间不逃逸。
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            windows::Win32::Foundation::LPARAM(&mut out as *mut Vec<Monitor> as isize),
        );
    }
    // 用显示目标设备路径替换标识；查不到就保留 GDI 设备名。
    let paths = target_paths();
    for monitor in &mut out {
        if let Some((_, path)) = paths
            .iter()
            .find(|(gdi, _)| gdi.eq_ignore_ascii_case(&monitor.gdi_name))
        {
            monitor.id = path.clone();
        } else {
            monitor.id = monitor.gdi_name.clone();
        }
    }
    out
}

/// 系统矩形 → 本模块的矩形。
fn to_rect(rect: &windows::Win32::Foundation::RECT) -> Rect {
    Rect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

/// 宽字符串数组 → String，遇到零终止符截断。
fn wide_to_string(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// 读出「GDI 设备名 → 显示目标设备路径」的对照表。
///
/// 设备路径来自 `DISPLAYCONFIG_TARGET_DEVICE_NAME`，拔插和重启后保持不变；
/// 任何一步失败都返回空表，由调用方退回 GDI 设备名。
fn target_paths() -> Vec<(String, String)> {
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
        QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
    };
    use windows::Win32::Foundation::ERROR_SUCCESS;

    let mut out = Vec::new();
    // SAFETY: 两段调用都按系统约定先问容量再填缓冲区；数组长度与计数一致。
    unsafe {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // 先用专用接口查询容量，避免空数组导致无效参数而始终退回 GDI 名称。
        let err =
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count);
        if err != ERROR_SUCCESS || path_count == 0 || mode_count == 0 {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let err = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        );
        if err != ERROR_SUCCESS {
            return out;
        }
        for path in paths.iter().take(path_count as usize) {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = path.sourceInfo.adapterId;
            source.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 {
                continue;
            }
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = path.targetInfo.adapterId;
            target.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut target.header) != 0 {
                continue;
            }
            let gdi = wide_to_string(&source.viewGdiDeviceName);
            let device_path = wide_to_string(&target.monitorDevicePath);
            if !gdi.is_empty() && !device_path.is_empty() {
                out.push((gdi, device_path));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 主屏：100% 缩放，任务栏在底部占 48 像素。
    fn primary_100() -> Monitor {
        Monitor {
            id: "\\\\?\\DISPLAY#PRIMARY".to_string(),
            gdi_name: "\\\\.\\DISPLAY1".to_string(),
            work: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1032,
            },
            bounds: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            dpi: 96,
            primary: true,
        }
    }

    /// 副屏：在主屏左侧（负坐标），150% 缩放。
    fn secondary_150() -> Monitor {
        Monitor {
            id: "\\\\?\\DISPLAY#SECONDARY".to_string(),
            gdi_name: "\\\\.\\DISPLAY2".to_string(),
            work: Rect {
                left: -2880,
                top: -240,
                right: 0,
                bottom: 840,
            },
            bounds: Rect {
                left: -2880,
                top: -240,
                right: 0,
                bottom: 840,
            },
            dpi: 144,
            primary: false,
        }
    }

    /// 副屏：100% 缩放，负坐标。
    fn secondary_100() -> Monitor {
        Monitor {
            id: "\\\\?\\DISPLAY#SECONDARY100".to_string(),
            gdi_name: "\\\\.\\DISPLAY3".to_string(),
            work: Rect {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            },
            bounds: Rect {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            },
            dpi: 96,
            primary: false,
        }
    }

    fn layout_on(screen: &str, x: i32, y: i32) -> Layout {
        Layout {
            screen: screen.to_string(),
            x,
            y,
            width: 320,
            height: 200,
            ..Layout::default()
        }
    }

    #[test]
    fn p08_monitor_session() {
        use crate::model::{Base, Session, Shown};
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        let mut session = Session::new();
        let original = base.boxes[0].layout.clone();
        let screen = secondary_150().id;
        // 锁定时禁止移动，解锁后临时跨屏也不能改变常驻位置。
        session.summon(&base);
        session.set_locked(&mut base, &id, true).unwrap();
        assert!(
            session
                .move_box_to(&mut base, &id, &screen, 40, 60)
                .is_err()
        );
        session.set_locked(&mut base, &id, false).unwrap();
        session
            .move_box_to(&mut base, &id, &screen, 40, 60)
            .unwrap();
        assert!(
            matches!(session.shown(&base, &id), Some(Shown::Temporary(l)) if l.screen == screen && (l.x, l.y) == (40, 60))
        );
        session.dismiss();
        assert_eq!(base.boxes[0].layout, original);
        // 常驻状态主动移动才会更新屏幕标识。
        session
            .move_box_to(&mut base, &id, &screen, 40, 60)
            .unwrap();
        assert_eq!(base.boxes[0].layout.screen, screen);
    }

    #[test]
    fn p08_monitor() {
        // 1. 换算往返：负坐标副屏、100% 与 150% 缩放，误差不超过 1 个物理像素。
        for monitor in [secondary_100(), secondary_150()] {
            let s = scale(monitor.dpi);
            for dip in (-900..900).step_by(7) {
                let (px, py) = to_px(&monitor, dip, dip + 13);
                let (back_x, back_y) = to_dip(&monitor, px, py);
                assert!(
                    (back_x - dip).abs() <= 1 && (back_y - (dip + 13)).abs() <= 1,
                    "DIP 往返误差过大：{monitor:?} dip={dip} px=({px},{py}) back=({back_x},{back_y})"
                );
                // 物理像素往返同样不超过 1 个像素。
                let (again_x, again_y) = to_px(&monitor, back_x, back_y);
                assert!(
                    (again_x - px).abs() <= 1 && (again_y - py).abs() <= 1,
                    "像素往返误差过大：{monitor:?} px=({px},{py}) again=({again_x},{again_y})"
                );
            }
            // 物理像素 → DIP → 物理像素。
            for px in (monitor.work.left..monitor.work.right).step_by(11) {
                let (dip_x, dip_y) = to_dip(&monitor, px, px / 3);
                let (again_x, again_y) = to_px(&monitor, dip_x, dip_y);
                assert!(
                    (again_x - px).abs() <= 1 && (again_y - px / 3).abs() <= 1,
                    "像素往返误差过大：{monitor:?} px={px} dip=({dip_x},{dip_y}) again=({again_x},{again_y})"
                );
            }
            // 尺寸换算与缩放成正比。
            let (w, h) = size_px(&monitor, 320, 200);
            assert_eq!(w, (320.0 * s).round() as i32);
            assert_eq!(h, (200.0 * s).round() as i32);
        }

        // 2. 按记录摆放：副屏在线时窗口落在副屏工作区内，视觉尺寸随 DPI 放大。
        let monitors = vec![primary_100(), secondary_150()];
        // 坐标完全落在屏幕外时不能因枚举顺序而选中最后一块屏幕。
        let outside = Rect {
            left: 8000,
            top: 0,
            right: 8320,
            bottom: 200,
        };
        assert_eq!(record(&monitors, &outside).unwrap().0, monitors[0].id);
        let layout = layout_on(&secondary_150().id, 40, 60);
        let placed = resolve(&monitors, &layout).unwrap();
        assert_eq!(placed.placement, Placement::Recorded);
        assert_eq!(placed.monitor, 1);
        assert_eq!(placed.dpi, 144);
        assert_eq!(placed.rect.left, -2880 + 60);
        assert_eq!(placed.rect.top, -240 + 90);
        assert_eq!(placed.rect.width(), 480);
        assert_eq!(placed.rect.height(), 300);
        assert!(monitors[1].work.contains(&placed.rect));

        // 3. 拔掉副屏：临时移回可用工作区，**原记录不变**；接回后恢复原位。
        let unplugged = vec![primary_100()];
        let moved = resolve(&unplugged, &layout).unwrap();
        assert_eq!(moved.placement, Placement::Relocated);
        assert_eq!(moved.monitor, 0);
        assert!(
            unplugged[0].work.contains(&moved.rect),
            "副屏离线后窗口必须完整落在可用工作区内：{:?}",
            moved.rect
        );
        // 记录没有被临时坐标覆盖。
        assert_eq!(layout.screen, secondary_150().id);
        assert_eq!((layout.x, layout.y), (40, 60));
        // 接回副屏后回到原位。
        let back = resolve(&monitors, &layout).unwrap();
        assert_eq!(back.placement, Placement::Recorded);
        assert_eq!(back.rect, placed.rect);

        // 4. 锁定盒同样可见：锁定只挡手动移动，不影响摆放。
        let mut locked = layout.clone();
        locked.locked = true;
        let locked_placed = resolve(&unplugged, &locked).unwrap();
        assert_eq!(locked_placed.placement, Placement::Relocated);
        assert!(unplugged[0].work.contains(&locked_placed.rect));

        // 5. 任务栏变化：工作区收缩后越界的窗口被临时夹回，记录不变；恢复后回到原位。
        // 窗口高 200 DIP，放在 y=800 时底边 1000，仍在原工作区（1032）之内。
        let mut shrunk = primary_100();
        shrunk.work.bottom = 900;
        let low = layout_on(&primary_100().id, 100, 800);
        let before = resolve(&[primary_100()], &low).unwrap();
        assert_eq!(before.placement, Placement::Recorded);
        let after = resolve(&[shrunk.clone()], &low).unwrap();
        assert_eq!(after.placement, Placement::Relocated);
        assert!(shrunk.work.contains(&after.rect));
        assert_eq!((low.x, low.y), (100, 800));
        let restored = resolve(&[primary_100()], &low).unwrap();
        assert_eq!(restored.rect, before.rect);

        // 6. 用户主动改位置：以新位置为准，写回的是所在屏幕与相对工作区的 DIP。
        let dropped = Rect {
            left: -2880 + 300,
            top: -240 + 150,
            right: -2880 + 300 + 480,
            bottom: -240 + 150 + 300,
        };
        let (screen, x, y) = record(&monitors, &dropped).unwrap();
        assert_eq!(screen, secondary_150().id);
        assert_eq!((x, y), (200, 100));
        let recorded = layout_on(&screen, x, y);
        let replay = resolve(&monitors, &recorded).unwrap();
        assert_eq!(replay.placement, Placement::Recorded);
        assert!((replay.rect.left - dropped.left).abs() <= 1);
        assert!((replay.rect.top - dropped.top).abs() <= 1);

        // 7. 标识解析：设备路径优先；`"primary"` 落到主屏；不存在的屏幕返回 None。
        assert_eq!(find(&monitors, &secondary_150().id), Some(1));
        assert_eq!(find(&monitors, PRIMARY_SCREEN), Some(0));
        assert_eq!(find(&monitors, "\\\\.\\DISPLAY2"), Some(1));
        assert_eq!(find(&monitors, "不存在的屏幕"), None);
        assert!(resolve(&[], &layout).is_none());

        // 8. 真实枚举：本机至少有一块屏幕，主屏工作区在屏幕范围之内。
        let real = enumerate();
        assert!(!real.is_empty(), "本机应至少枚举到一块屏幕");
        for monitor in &real {
            assert!(monitor.bounds.contains(&monitor.work));
            assert!(monitor.dpi >= 48);
            assert!(!monitor.id.is_empty());
        }
    }
}
