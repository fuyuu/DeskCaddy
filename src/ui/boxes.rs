//! 收纳盒窗口的内容：标题栏与空盒提示。
//!
//! 这里只把 `Base` 里的盒状态派生成窗口要画的内容，不持有窗口句柄。
#[cfg(test)]
#[path = "restore_tests.rs"]
mod restore_tests;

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
        locked: base.layout_locked || state.layout.locked,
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
    let title_format = text_format(
        dwrite,
        DWRITE_FONT_WEIGHT_SEMI_BOLD,
        14.0,
        w!("Microsoft YaHei UI"),
    )?;
    let small_format = text_format(
        dwrite,
        DWRITE_FONT_WEIGHT_NORMAL,
        12.0,
        w!("Microsoft YaHei UI"),
    )?;
    // 箭头与菜单符号用符号字体，避免正文字体缺字。
    let symbol_format = text_format(
        dwrite,
        DWRITE_FONT_WEIGHT_NORMAL,
        14.0,
        w!("Segoe UI Symbol"),
    )?;
    // SAFETY: ctx 在 EndDraw 之前有效；下面所有指针都指向本函数栈上存活的数据。
    unsafe {
        // 标题单行省略，右侧数量和按钮居中于各自的点击区域。
        use windows::Win32::Graphics::DirectWrite::*;
        for format in [&title_format, &small_format, &symbol_format] {
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let ellipsis = dwrite.CreateEllipsisTrimmingSign(&title_format)?;
        title_format.SetTrimming(
            &DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                ..Default::default()
            },
            &ellipsis,
        )?;
        small_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        symbol_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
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
                    a: 0.74,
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
            let top = 4.;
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
                rect(
                    16.,
                    top,
                    (width - if view.locked { 100. } else { 78. }).max(16.),
                    bottom,
                ),
            );
            if view.locked {
                draw_text(
                    ctx,
                    LOCK_MARK,
                    &small_format,
                    &muted,
                    rect(width - 98., top, width - 76., bottom),
                );
            }
            // 右侧只在悬停时露出关闭按钮；折叠箭头在其左侧。
            draw_text(
                ctx,
                if view.collapsed { "⌄" } else { "⌃" },
                &symbol_format,
                &strong,
                rect(width - 64., top, width - 32., bottom),
            );
            if view.header_hot {
                draw_text(
                    ctx,
                    "×",
                    &symbol_format,
                    &strong,
                    rect(width - 32., top, width - 2., bottom),
                );
            } else {
                draw_text(
                    ctx,
                    &view.count.to_string(),
                    &small_format,
                    &muted,
                    rect(width - 32., top, width - 2., bottom),
                );
            }
        }
        if preview.is_some() {
            return Ok(());
        }
        // 动画期间箭头显示目标方向，内容只按这一帧的实际可见高度裁剪。
        if view.empty_hint && height > header + 24.0 {
            // 空盒提示居中，窄盒也留出两侧的调整手柄。
            let mut center = (height + header) * 0.5;
            // 仅在展开后有足够空间时绘制淡色投放区，收起时避免裁切图形。
            if height - header >= 88. && width >= 200. {
                use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
                let tint = ctx.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: if light { 0.15 } else { 0.72 },
                        g: 0.64,
                        b: 1.,
                        a: 0.09,
                    },
                    None,
                )?;
                ctx.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: rect(12., header + 4., width - 12., height - 12.),
                        radiusX: 12.,
                        radiusY: 12.,
                    },
                    &tint,
                );
                draw_text(
                    ctx,
                    "＋",
                    &title_format,
                    &muted,
                    rect(width / 2. - 7., center - 27., width / 2. + 10., center - 5.),
                );
                center += 8.;
            }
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

/// 策略只应用于本批，选择后仍有机会复核目标和取消。
pub(crate) fn restore_policy() -> Option<crate::restore::Policy> {
    use windows::Win32::UI::WindowsAndMessaging::*;
    // 安全：当前消息线程同步显示系统对话框，静态文本在调用期间有效。
    match unsafe {
        MessageBoxW(
            None,
            w!(
                "是否优先还原到原位置？\n\n选择“是”优先使用原目录，不可用时回退到个人桌面。\n选择“否”本次全部还原到个人桌面。\n两种方式都保留已有原件，映射项只解除映射。"
            ),
            w!("DeskCaddy · 本次还原位置"),
            MB_YESNOCANCEL | MB_ICONQUESTION | MB_TASKMODAL,
        )
    } {
        IDYES => Some(crate::restore::Policy::Original),
        IDNO => Some(crate::restore::Policy::Desktop),
        _ => None,
    }
}

/// 重名是附加统计，不计入去向总数。
pub(crate) fn restore_preview(plan: &crate::restore::Plan, scope: &str, delete: bool) -> String {
    let counts = &plan.counts;
    let mut message = format!(
        "「{scope}」共 {} 项。\n原位置 {} 项，个人桌面 {} 项，解除映射 {} 项。\n原件仍在，跳过 {} 项。异常 {} 项。\n同名冲突 {} 项，将自动追加序号，保留已有文件和原始备份。",
        plan.items.len(),
        counts.original,
        counts.desktop,
        counts.unmapped,
        counts.existing,
        counts.unavailable,
        plan.conflicts.len()
    );
    message.push_str(match plan.policy {
        crate::restore::Policy::Original => "\n优先原位置，原目录不可用时尝试个人桌面。",
        crate::restore::Policy::Desktop => "\n本次全部到个人桌面，映射和复制保护保持不变。",
    });
    for (item, reason) in plan
        .items
        .iter()
        .zip(&plan.previews)
        .filter_map(|(it, row)| row.as_ref().err().map(|e| (it, e)))
        .take(4)
    {
        message.push_str(&format!("\n异常  {}  {reason}", item.name));
    }
    for name in plan.conflicts.iter().take(10) {
        message.push_str(&format!("\n• {name}"));
    }
    if plan.conflicts.len() > 10 {
        message.push_str("\n其余重名项也将自动编号。");
    }
    if counts.existing > 0 {
        message.push_str("\n\n跳过的副本留在盒内。可在详情列表单独核对后另存。");
    }
    if delete {
        message.push_str("\n全部成功且没有待核对操作才删除本盒。");
    }
    message
}

/// 进度窗口由系统提供，单项完成后再响应取消，已成功的项不回滚。
pub(crate) fn run_restore(
    paths: &crate::session::Paths,
    base: &mut Base,
    plan: &crate::restore::Plan,
    confirm_copy: bool,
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
                crate::restore::run_confirmed(paths, base, plan, confirm_copy, |index| {
                    tx.send(index).is_err() || answer.recv().unwrap_or(true)
                })
            });
            while let Ok(index) = rx.recv() {
                let name: Vec<u16> = plan.items[index].name.encode_utf16().chain([0]).collect();
                let detail = format!(
                    "第 {} 项，共 {} 项。取消后保留已完成的操作。",
                    index + 1,
                    plan.items.len()
                );
                let detail: Vec<_> = detail.encode_utf16().chain([0]).collect();
                let _ = progress.SetLine(2, PCWSTR(detail.as_ptr()), false, None);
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

/// 解除映射单独统计，失败和跳过不占用成功数。每项路径都保留供横向滚动核对。
fn summary_text(result: &crate::restore::Summary, deleted: bool) -> (String, Vec<String>) {
    use crate::restore::Destination;
    let unmapped = result
        .outcomes
        .iter()
        .filter(|(_, v)| v.destination == Destination::Unmap)
        .count();
    let mut header = format!(
        "还原 {} 项，解除映射 {} 项，跳过 {} 项，失败 {} 项，未开始 {} 项。",
        result.saved.len().saturating_sub(unmapped),
        unmapped,
        result.skipped.len(),
        result.failed.len(),
        result.cancelled
    );
    if deleted {
        header.push_str(" 已删除空盒。");
    }
    let mut rows = vec![];
    for (_, out) in &result.outcomes {
        let label = match out.destination {
            Destination::Original => "原位置",
            Destination::Desktop => "个人桌面",
            Destination::Unmap => "解除映射，保留原件",
            Destination::Existing => "跳过，原件和副本均保留",
        };
        rows.push(format!(
            "{}{}    {}    {}",
            label,
            if out.renamed { " · 自动编号" } else { "" },
            out.path.display(),
            out.reason.as_deref().unwrap_or("")
        ));
    }
    for err in &result.failed {
        rows.push(format!(
            "失败    {err}    请核对文件身份、目录权限和占用情况，在原盒重试。"
        ));
    }
    if result.cancelled > 0 {
        rows.push("已取消后续项目。再次打开原盒还原即可继续。".into());
    }
    if !result.skipped.is_empty() {
        rows.push("保留的副本可在详情列表单独选择，核验后另存到个人桌面。".into());
    }
    (header, rows)
}

pub(crate) fn show_summary(result: &crate::restore::Summary, deleted: bool) {
    let (header, rows) = summary_text(result, deleted);
    if let Err(e) = crate::ui::recovery::report("还原结果", header.clone(), rows) {
        crate::win::host::notify_user(&format!("{header} 详情显示失败。{e:#}"));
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
