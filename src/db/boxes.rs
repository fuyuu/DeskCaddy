use crate::model::{Base, BoxState, Kind, Layout};
use anyhow::{Context, Result, bail};
use rusqlite::{Row, Transaction, params};

/// 盒和预设共用布局列名。显式读取实际屏幕与 DIP，允许副屏负坐标。
fn layout(row: &Row<'_>) -> Result<Layout> {
    Ok(Layout {
        screen: row.get("screen_id")?,
        x: row.get("position_x")?,
        y: row.get("position_y")?,
        width: row.get("width")?,
        height: row.get("height")?,
        diameter: row.get("diameter")?,
        locked: flag(row, "is_locked")?,
        collapsed: flag(row, "is_collapsed")?,
        circular: flag(row, "is_circular")?,
    })
}

// SQLite 的布尔转换会把任意非零数视为真，损坏行必须单独拒绝。
fn flag(row: &Row<'_>, key: &str) -> Result<bool> {
    match row.get::<_, i64>(key)? {
        0 => Ok(false),
        1 => Ok(true),
        v => bail!("盒设置 {key} 布尔值无效 {v}"),
    }
}

pub(super) fn save(tx: &Transaction<'_>, base: &Base) -> Result<()> {
    write(tx, base, None)
}

/// 已有记录只改动发生变化的盒和预设，保留创建时间。
pub(super) fn write(tx: &Transaction<'_>, base: &Base, previous: Option<&Base>) -> Result<()> {
    let mut stmt = tx.prepare("INSERT INTO boxes(id,name,kind,sort_order,screen_id,position_x,position_y,width,height,
        is_locked,is_collapsed,is_circular,diameter,icon_size,is_hidden,is_archived,hide_title,show_filename,
        alphabetical,fixed_grid,classic) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET
        name=excluded.name,kind=excluded.kind,sort_order=excluded.sort_order,screen_id=excluded.screen_id,
        position_x=excluded.position_x,position_y=excluded.position_y,width=excluded.width,height=excluded.height,
        is_locked=excluded.is_locked,is_collapsed=excluded.is_collapsed,is_circular=excluded.is_circular,
        diameter=excluded.diameter,icon_size=excluded.icon_size,is_hidden=excluded.is_hidden,is_archived=excluded.is_archived,
        hide_title=excluded.hide_title,show_filename=excluded.show_filename,alphabetical=excluded.alphabetical,
        fixed_grid=excluded.fixed_grid,classic=excluded.classic,updated_at=CAST(unixepoch('subsec')*1000 AS INTEGER)")?;
    for (order, b) in base.boxes.iter().enumerate() {
        if let Some(old) = previous.and_then(|v| v.boxes.get(order)) {
            let mut header = old.clone();
            header.items.clone_from(&b.items);
            if header == *b {
                continue;
            }
        }
        let l = &b.layout;
        let kind = match b.kind {
            Kind::Legacy => 0,
            Kind::Mapped => 1,
            Kind::Managed => 2,
        };
        stmt.execute(params![
            b.id,
            b.name,
            kind,
            i64::try_from(order)?,
            l.screen,
            l.x,
            l.y,
            l.width,
            l.height,
            l.locked,
            l.collapsed,
            l.circular,
            l.diameter,
            b.icon_dip,
            b.hidden,
            b.archived,
            b.hide_title,
            b.filenames,
            b.alphabetical,
            b.fixed_grid,
            b.classic
        ])
        .with_context(|| format!("保存盒 {} 失败", b.id))?;
    }
    // 布局快照可能引用已删除的盒；按预设原有 ID 保存，不按当前盒列表过滤。
    let mut preset = tx.prepare("INSERT INTO layout_presets(preset_index,box_id,screen_id,position_x,position_y,width,height,
        is_locked,is_collapsed,is_circular,diameter) VALUES(?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(preset_index,box_id) DO UPDATE SET
        screen_id=excluded.screen_id,position_x=excluded.position_x,position_y=excluded.position_y,
        width=excluded.width,height=excluded.height,is_locked=excluded.is_locked,is_collapsed=excluded.is_collapsed,
        is_circular=excluded.is_circular,diameter=excluded.diameter,updated_at=CAST(unixepoch('subsec')*1000 AS INTEGER)")?;
    for (index, group) in base.layouts.iter().enumerate() {
        if let Some(group) = group {
            for (id, l) in group {
                if previous
                    .and_then(|v| v.layouts[index].as_ref())
                    .and_then(|g| g.get(id))
                    == Some(l)
                {
                    continue;
                }
                preset.execute(params![
                    i64::try_from(index)?,
                    id,
                    l.screen,
                    l.x,
                    l.y,
                    l.width,
                    l.height,
                    l.locked,
                    l.collapsed,
                    l.circular,
                    l.diameter
                ])?;
            }
        }
    }
    Ok(())
}

pub(super) fn load(tx: &Transaction<'_>, base: &mut Base) -> Result<()> {
    let mut stmt = tx.prepare("SELECT * FROM boxes ORDER BY sort_order")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let id: String = r.get("id")?;
        let kind = match r.get::<_, i64>("kind")? {
            0 => Kind::Legacy,
            1 => Kind::Mapped,
            2 => Kind::Managed,
            n => bail!("盒类型无效 {n}，盒 {id}"),
        };
        let filenames = match r.get::<_, Option<i64>>("show_filename")? {
            None => None,
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => bail!("文件名开关无效，盒 {id}"),
        };
        base.boxes.push(BoxState {
            id,
            name: r.get("name")?,
            kind,
            layout: layout(r)?,
            items: Vec::new(),
            icon_dip: r.get("icon_size")?,
            filenames,
            classic: flag(r, "classic")?,
            fixed_grid: flag(r, "fixed_grid")?,
            hidden: flag(r, "is_hidden")?,
            hide_title: flag(r, "hide_title")?,
            alphabetical: flag(r, "alphabetical")?,
            archived: flag(r, "is_archived")?,
        });
    }
    let mut stmt = tx.prepare("SELECT * FROM layout_presets")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let index = usize::try_from(r.get::<_, i64>("preset_index")?)?;
        let group = base
            .layouts
            .get_mut(index)
            .and_then(Option::as_mut)
            .context("预设编号与存在标记不一致")?;
        group.insert(r.get("box_id")?, layout(r)?);
    }
    Ok(())
}
