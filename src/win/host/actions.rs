//! 还原与快照入口共用消息线程重入保护，每次操作只接收本次工作线程的结果。
use super::*;
use crate::{
    model::{Item, Target},
    restore::{self, Destination, Policy},
};

thread_local! {static ACTIVE:Cell<bool>=const{Cell::new(false)};}
pub(crate) fn busy() -> bool {
    ACTIVE.get()
}
pub(super) struct Guard;
impl Guard {
    pub(super) fn enter() -> Result<Self> {
        if drop_target::busy() || ACTIVE.replace(true) {
            bail!("正在处理文件，请等待当前操作结束");
        }
        Ok(Self)
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.set(false);
    }
}

/// 文件快照只向工作线程传递路径，主线程负责展示结果。
pub(super) fn manual_snapshot() -> Result<()> {
    let _guard = Guard::enter()?;
    let paths = APP
        .with_borrow(|s| s.as_ref().filter(|a| !a.read_only).map(|a| a.paths.clone()))
        .context("数据只读，不能创建快照")?;
    let saved = std::thread::scope(|s| s.spawn(|| store::snapshot(&paths)).join())
        .map_err(|_| anyhow::anyhow!("快照线程异常退出"))?;
    match saved {
        Ok(path) => crate::ui::recovery::report(
            "数据库快照",
            "快照已生成并通过完整性和业务数据校验。文件实体仍需独立备份。".into(),
            vec![path.display().to_string()],
        ),
        Err(e) => crate::ui::recovery::report(
            "数据库快照",
            "生成失败，之前的有效快照已保留。请检查备份盘并重试。".into(),
            vec![format!("{e:#}")],
        ),
    }
}

/// 详情页和右键复用同一份单项计划。复制项必须单独确认，取消是默认选项。
pub(super) fn restore_item(owner: &str, item: &Item) -> Result<()> {
    let _guard = Guard::enter()?;
    let (paths, mut base) = APP
        .with_borrow(|s| {
            s.as_ref()
                .filter(|a| !a.read_only)
                .map(|a| (a.paths.clone(), a.base.clone()))
        })
        .context("数据只读，禁止还原或删除")?;
    if !base
        .box_by_id(owner)
        .is_some_and(|b| b.items.contains(item))
    {
        bail!("条目已变化，请重新选择");
    }
    let mut plan = restore::plan(&paths, &base, Some(owner))?;
    let index = plan
        .items
        .iter()
        .position(|it| it.id == item.id)
        .context("条目已不在原盒")?;
    let preview = plan.previews.remove(index);
    let confirm = matches!(&preview,Ok(out) if out.destination==Destination::Existing);
    let question = match &preview {
        Ok(out) if confirm => format!(
            "原件仍在 {}。\n确认核对内容后，将盒内副本另存到个人桌面并移出本盒？取消会保留两份文件。",
            out.path.display()
        ),
        Ok(out) if out.destination == Destination::Unmap => format!(
            "确认解除「{}」的映射？\n保留原件 {}",
            item.name,
            out.path.display()
        ),
        Ok(out) => format!(
            "确认还原「{}」？\n预计位置  {}\n{}{}",
            item.name,
            out.path.display(),
            if out.renamed {
                "重名将自动编号。"
            } else {
                ""
            },
            out.reason.as_deref().unwrap_or("")
        ),
        Err(e) => {
            return crate::ui::recovery::report(
                "还原受限",
                "条目留在原盒，请核对文件或从备份找回后重试。".into(),
                vec![
                    store::item_path(&paths, item).display().to_string(),
                    e.clone(),
                ],
            );
        }
    };
    if !boxes::confirm_action(&question) {
        return Ok(());
    }
    if !APP.with_borrow(|s| s.as_ref().is_some_and(|a| !a.read_only && a.base == base)) {
        bail!("确认期间数据已变化，请重新预览");
    }
    plan.items = vec![item.clone()];
    plan.previews = vec![preview];
    plan.policy = Policy::Original;
    let result = boxes::run_restore(&paths, &mut base, &plan, confirm)?;
    APP.with_borrow_mut(|s| {
        if let Some(app) = s.as_mut() {
            app.base = base;
        }
    });
    repaint_box(owner);
    panel::refresh();
    boxes::show_summary(&result, false);
    Ok(())
}

/// 菜单使用消息里的客户区坐标命中图标，位置由同一窗口转换为屏幕坐标。
pub(super) fn context_menu(hwnd: HWND, id: &str, pos: LPARAM) {
    let mut rect = RECT::default();
    let mut point = POINT {
        x: pos.0 as i16 as i32,
        y: (pos.0 >> 16) as i16 as i32,
    };
    // 安全：当前 STA 正在处理本盒窗口消息，坐标和矩形均为当前栈上可写对象。
    unsafe {
        if GetClientRect(hwnd, &mut rect).is_err() {
            return;
        }
        let dpi = GetDpiForWindow(hwnd).max(96);
        let hit = super::hit_item(id, rect, dpi, (point.x, point.y));
        if !windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut point).as_bool() {
            return;
        }
        let Some((item, _)) = hit else {
            show_box_menu(hwnd, id, point);
            return;
        };
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let label = if matches!(item.target, Some(Target::Path(_))) {
            w!("解除映射…")
        } else {
            w!("还原此项…")
        };
        let _ = AppendMenuW(menu, MF_STRING, 1, label);
        let choice = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            point.x,
            point.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        if choice.0 == 1
            && let Err(e) = restore_item(id, &item)
        {
            notify_user(&format!("操作受限。{e:#}"));
        }
    }
}
