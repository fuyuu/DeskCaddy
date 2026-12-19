//! 收纳盒窗口的内容：标题栏与空盒提示。
//!
//! 这里只把 `Base` 里的盒状态派生成窗口要画的内容，不持有窗口句柄。

use crate::model::Base;
use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, ID2D1DeviceContext, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, IDWriteFactory,
    IDWriteFontCollection, IDWriteTextFormat,
};
use windows::core::w;

/// 标题栏高度（DIP）。
pub const TITLE_HEIGHT_DIP: f32 = super::grid::HEADER;

/// 锁定时显示在条目数量左侧。
const LOCK_MARK: &str = "锁";

/// 空盒提示文字。
pub const EMPTY_HINT: &str = "拖入文件、文件夹或快捷方式";

/// 一个盒窗要画的内容，全部由 `Base` 派生。
#[derive(Clone, Debug, PartialEq)]
pub struct BoxView {
    /// 盒 ID。
    pub id: String,
    /// 标题栏文字，即盒名。
    pub title: String,
    pub hide_title: bool,
    pub header_hot: bool,
    pub filenames: Option<bool>,
    /// 条目数量，显示在标题栏右侧。
    pub count: usize,
    /// 是否折叠，决定箭头朝向。
    pub collapsed: bool,
    /// 圆形使用内接区域排版。
    pub circular: bool,
    /// 位置是否锁定，标题栏上要有标记。
    pub locked: bool,
    /// 是否显示“拖入快捷方式”提示。
    pub empty_hint: bool,
}

/// 从 `Base` 派生某个盒的视图。
pub fn view(base: &Base, id: &str) -> Option<BoxView> {
    let state = base.box_by_id(id)?;
    Some(BoxView {
        id: state.id.clone(),
        hide_title: state.hide_title,
        header_hot: false,
        filenames: state.filenames,
        title: if state.hide_title {
            String::new()
        } else {
            state.name.clone()
        },
        count: state.items.len(),
        collapsed: state.layout.collapsed,
        locked: state.layout.locked,
        circular: state.layout.circular,
        // 空盒要提示可以拖入快捷方式。
        empty_hint: state.items.is_empty(),
    })
}

/// 画出盒窗内容：标题栏（折叠箭头、名称、数量、菜单）与空盒提示。
///
/// `width`/`height` 是 DIP 尺寸；折叠时只画标题栏。
pub(crate) fn paint(
    ctx: &ID2D1DeviceContext,
    width: f32,
    height: f32,
    dwrite: &IDWriteFactory,
    view: &BoxView,
    preview: Option<&super::grid::Grid>,
    light: bool,
) -> Result<()> {
    let title_format = text_format(dwrite, DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.0, w!("Segoe UI"))?;
    let small_format = text_format(dwrite, DWRITE_FONT_WEIGHT_NORMAL, 11.0, w!("Segoe UI"))?;
    // 箭头与菜单符号用符号字体，避免正文字体缺字。
    let symbol_format = text_format(
        dwrite,
        DWRITE_FONT_WEIGHT_NORMAL,
        14.0,
        w!("Segoe UI Symbol"),
    )?;
    // SAFETY: ctx 在 EndDraw 之前有效；下面所有指针都指向本函数栈上存活的数据。
    unsafe {
        let ink = if light { 0.10 } else { 1.0 };
        let strong = ctx
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: ink,
                    g: ink,
                    b: ink,
                    a: 1.0,
                },
                None,
            )
            .context("创建标题画刷失败")?;
        let muted = ctx
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: ink,
                    g: ink,
                    b: ink,
                    a: 0.55,
                },
                None,
            )
            .context("创建提示画刷失败")?;

        // 隐藏名称时同时取消箭头、锁、计数和关闭按钮。
        let header = if view.hide_title {
            0.
        } else {
            TITLE_HEIGHT_DIP
        };
        if !view.hide_title {
            // 移动只展示行×列，不画每格边线，也不改变滚动偏移。
            let top = 8.;
            let bottom = TITLE_HEIGHT_DIP - 4.;
            let title = preview
                .map(|g| {
                    let (cols, rows) = g.capacity();
                    format!("{}   {rows} × {cols}", view.title)
                })
                .unwrap_or_else(|| view.title.clone());
            draw_text(
                ctx,
                &title,
                &title_format,
                &strong,
                rect(14., top, (width - 83.).max(14.), bottom),
            );
            if view.locked {
                draw_text(
                    ctx,
                    LOCK_MARK,
                    &small_format,
                    &muted,
                    rect(width - 88., top, width - 68., bottom),
                );
            }
            // 右侧只在悬停时露出关闭按钮；折叠箭头在其左侧。
            draw_text(
                ctx,
                if view.collapsed { "▸" } else { "▾" },
                &symbol_format,
                &strong,
                rect(width - 57., top, width - 34., bottom),
            );
            if view.header_hot {
                draw_text(
                    ctx,
                    "×",
                    &symbol_format,
                    &strong,
                    rect(width - 24., top - 1., width - 5., bottom),
                );
            } else {
                draw_text(
                    ctx,
                    &view.count.to_string(),
                    &small_format,
                    &muted,
                    rect(width - 27., top + 2., width - 3., bottom),
                );
            }
        }
        if preview.is_some() {
            return Ok(());
        }
        // 动画期间箭头显示目标方向，内容只按这一帧的实际可见高度裁剪。
        if view.empty_hint && height > header + 24.0 {
            // 空盒提示居中，窄盒也留出两侧的调整手柄。
            small_format.SetTextAlignment(
                windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_CENTER,
            )?;
            let center = (height + header) * 0.5;
            draw_text(
                ctx,
                EMPTY_HINT,
                &small_format,
                &muted,
                rect(10., center - 10., width - 10., center + 12.),
            );
        }
    }
    Ok(())
}

/// 组装一个矩形。
fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

/// 新建一种文字格式。
fn text_format(
    dwrite: &IDWriteFactory,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    size: f32,
    family: windows::core::PCWSTR,
) -> Result<IDWriteTextFormat> {
    // SAFETY: 字体族是静态宽字符串，集合参数为空表示系统字体。
    unsafe {
        dwrite.CreateTextFormat(
            family,
            None::<&IDWriteFontCollection>,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("zh-CN"),
        )
    }
    .context("创建文字格式失败")
}

/// 在矩形里画一行文字。
fn draw_text(
    ctx: &ID2D1DeviceContext,
    text: &str,
    format: &IDWriteTextFormat,
    brush: &ID2D1SolidColorBrush,
    area: D2D_RECT_F,
) {
    // 隐藏标题时不向 DirectWrite 传入空切片。
    if text.is_empty() || area.right <= area.left {
        return;
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: ctx 在 EndDraw 之前有效，文字与矩形都在本函数栈上存活。
    unsafe {
        ctx.DrawText(
            &wide,
            format,
            &area,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// 使用任务模态确认，默认取消。还原或转移之前不修改任何文件。
pub(crate) fn confirm_action(message: &str) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
    // 安全：消息框同步读取宽字符串，文本在对话框关闭前保留。
    unsafe {
        MessageBoxW(
            None,
            windows::core::PCWSTR(text.as_ptr()),
            w!("DeskCaddy · 确认操作"),
            MB_OKCANCEL | MB_DEFBUTTON2 | MB_ICONQUESTION | MB_TASKMODAL,
        ) == IDOK
    }
}

/// 计划按条目计算冲突，公共桌面入口仅提示，不移动或替换。
pub(crate) fn restore_preview(plan: &crate::restore::Plan, scope: &str, delete: bool) -> String {
    let mut message = format!(
        "将「{scope}」中的 {} 项还原。普通盒移回桌面，映射盒仅解除映射并保留原件。\n同名冲突 {} 项，将自动追加序号，保留已有文件和原始备份。",
        plan.items.len(),
        plan.conflicts.len()
    );
    for name in plan.conflicts.iter().take(10) {
        message.push_str(&format!("\n• {name}"));
    }
    if plan.conflicts.len() > 10 {
        message.push_str("\n其余重名项也将自动编号。");
    }
    message.push_str("\n\n来自公共桌面的复制项可能已有同名入口。桌面排列由 Windows 决定。");
    if delete {
        message.push_str("\n全部还原成功后删除本盒。取消或发生失败时保留本盒。");
    }
    message
}

/// 进度窗口由系统提供，单项完成后再响应取消，已成功的项不回滚。
pub(crate) fn run_restore(
    paths: &crate::session::Paths,
    base: &mut Base,
    plan: &crate::restore::Plan,
) -> Result<crate::restore::Summary> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::{
        CLSID_ProgressDialog, IProgressDialog, PROGDLG_NOMINIMIZE, PROGDLG_NOTIME,
    };
    use windows::core::PCWSTR;
    // 安全：盒窗 STA 已初始化 OLE，进度接口只由当前线程调用，文件线程仅传递序号和取消决定。
    unsafe {
        let progress: IProgressDialog =
            CoCreateInstance(&CLSID_ProgressDialog, None, CLSCTX_INPROC_SERVER)?;
        progress.SetTitle(w!("DeskCaddy · 正在还原"))?;
        progress.StartProgressDialog(None, None, PROGDLG_NOMINIMIZE | PROGDLG_NOTIME, None)?;
        let result = std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let (send, answer) = std::sync::mpsc::channel();
            let worker = scope.spawn(move || {
                crate::restore::batch(paths, base, plan, |index| {
                    tx.send(index).is_err() || answer.recv().unwrap_or(true)
                })
            });
            while let Ok(index) = rx.recv() {
                let name: Vec<u16> = plan.items[index].name.encode_utf16().chain([0]).collect();
                let _ = progress.SetLine(1, PCWSTR(name.as_ptr()), false, None);
                let _ = progress.SetProgress64(index as u64, plan.items.len() as u64);
                let _ = send.send(progress.HasUserCancelled().as_bool());
            }
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("还原线程异常结束"))
        });
        let _ = progress.StopProgressDialog();
        result
    }
}

/// 结果窗口显示整批计数，逐项错误同时写入诊断输出。
pub(crate) fn show_summary(result: &crate::restore::Summary, deleted: bool) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let mut message = format!(
        "已还原 {} 项，失败 {} 项，取消 {} 项。",
        result.saved.len(),
        result.failed.len(),
        result.cancelled
    );
    if deleted {
        message.push_str("\n已删除空盒。");
    }
    if !result.failed.is_empty() {
        message.push_str("\n失败项保留在原盒，可稍后重试。");
    }
    for (i, err) in result.failed.iter().enumerate() {
        eprintln!("还原失败：{err}");
        if i < 8 {
            message.push_str(&format!("\n{err}"));
        }
    }
    let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
    // 安全：在当前 UI 线程同步显示自有结果文本。
    unsafe {
        MessageBoxW(
            None,
            windows::core::PCWSTR(text.as_ptr()),
            w!("DeskCaddy · 还原结果"),
            MB_OK | MB_TASKMODAL | MB_ICONINFORMATION,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Paths;
    use crate::store;
    use tempfile::tempdir;

    #[test]
    fn p07_boxes() {
        let root = tempdir().unwrap();
        let paths = Paths::sandbox(root.path()).unwrap();
        let mut base = Base::default();
        base.boxes.clear();

        // 创建同名的两个盒：允许重名，靠 ID 区分。
        let first = base.create_box("常用").unwrap();
        let second = base.create_box("常用").unwrap();
        assert_ne!(first, second);
        assert_eq!(base.boxes.len(), 2);

        // 各自状态互不影响。
        base.boxes[1].layout.collapsed = true;
        base.boxes[1].layout.x = 400;

        // 重命名第一个，第二个名称不变。
        base.rename(&first, "开发").unwrap();
        assert_eq!(view(&base, &first).unwrap().title, "开发");
        assert_eq!(view(&base, &second).unwrap().title, "常用");
        assert!(!view(&base, &first).unwrap().collapsed);
        assert!(view(&base, &second).unwrap().collapsed);
        assert!(view(&base, &first).unwrap().empty_hint);

        // 拒绝空白名。
        assert!(base.create_box("   ").is_err());
        assert!(base.rename(&first, "").is_err());
        assert!(base.rename(&first, "  ").is_err());
        assert_eq!(base.boxes.len(), 2);
        assert!(view(&base, "不存在的盒").is_none());

        // 重启后仍能区分：ID、名称和各自状态都保持。
        store::save(&paths, &base).unwrap();
        let loaded = store::load(&paths).unwrap().base;
        assert_eq!(loaded.boxes.len(), 2);
        assert_eq!(loaded.boxes[0].id, first);
        assert_eq!(loaded.boxes[1].id, second);
        assert_eq!(loaded.boxes[0].name, "开发");
        assert_eq!(loaded.boxes[1].name, "常用");
        assert!(!loaded.boxes[0].layout.collapsed);
        assert!(loaded.boxes[1].layout.collapsed);
        assert_eq!(loaded.boxes[1].layout.x, 400);

        // 视图里的数量与空盒提示随条目变化。
        let mut loaded = loaded;
        loaded.add_item(&first, "记事本.lnk").unwrap();
        let shown = view(&loaded, &first).unwrap();
        assert_eq!(shown.count, 1);
        assert!(!shown.empty_hint);
        assert_eq!(view(&loaded, &second).unwrap().count, 0);
    }
}
