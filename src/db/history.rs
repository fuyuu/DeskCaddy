//! 仅记录盒子结构和磁吸关系。条目、来源和文件操作日志始终以当前状态为准。
use crate::{
    model::{Base, BoxState, Magnets},
    session::Paths,
    store,
};
use anyhow::{Result, ensure};
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq)]
struct Snapshot {
    boxes: Vec<BoxState>,
    magnets: Magnets,
}

impl Snapshot {
    fn capture(base: &Base) -> Self {
        // 拖动结束时不复制盒中可能很大的文件列表。
        let boxes = base
            .boxes
            .iter()
            .map(|b| BoxState {
                id: b.id.clone(),
                name: b.name.clone(),
                kind: b.kind,
                layout: b.layout.clone(),
                hidden: b.hidden,
                archived: b.archived,
                hide_title: b.hide_title,
                icon_dip: b.icon_dip,
                fixed_grid: b.fixed_grid,
                classic: b.classic,
                filenames: b.filenames,
                alphabetical: b.alphabetical,
                items: Vec::new(),
            })
            .collect();
        Self {
            boxes,
            magnets: base.magnets.clone(),
        }
    }

    // 已删除的盒子以空盒恢复。后来新增且已有内容的盒子必须留下。
    fn merge(self, current: &Base) -> Result<Base> {
        let mut next = current.clone();
        next.magnets = self.magnets;
        next.boxes = self.boxes;
        for b in &mut next.boxes {
            ensure!(b.items.is_empty(), "布局记录含有无效条目");
            if let Some(now) = current.box_by_id(&b.id) {
                ensure!(now.kind == b.kind, "盒子类型已变化");
                b.items = now.items.clone();
                // 缩小到旧尺寸时不能把后来增加的图标藏到固定网格外。
                if let Some(limit) = b.fixed_capacity(current.appearance.icon_dip)
                    && b.items.iter().fold(0, |n, it| it.slot.unwrap_or(n) + 1) > limit
                {
                    b.fixed_grid = false;
                }
            }
        }
        for b in &current.boxes {
            if !b.items.is_empty() && next.box_by_id(&b.id).is_none() {
                next.boxes.push(b.clone());
            }
        }
        next.validate()?;
        Ok(next)
    }
}

// 既有库在首次布局变更时添加独立历史表，和增量保存一起提交或回滚。
pub(super) fn record(tx: &Transaction, old: &Base, next: &Base) -> Result<()> {
    let before = Snapshot::capture(old);
    if before == Snapshot::capture(next) {
        return Ok(());
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS layout_history(
        id INTEGER PRIMARY KEY AUTOINCREMENT, stamp TEXT NOT NULL, data TEXT NOT NULL) STRICT",
    )?;
    tx.execute("INSERT INTO layout_history(stamp,data) VALUES(strftime('%m-%d %H:%M:%S','now','localtime'),?)",[serde_json::to_string(&before)?])?;
    tx.execute("DELETE FROM layout_history WHERE id NOT IN (SELECT id FROM layout_history ORDER BY id DESC LIMIT 20)",[])?;
    Ok(())
}

// 打开菜单只取时间和序号，不反序列化整段历史。
pub(crate) fn list(p: &Paths) -> Result<Vec<(i64, String)>> {
    super::delta::write(p, |tx| {
        if !tx.table_exists(None, "layout_history")? {
            return Ok(vec![]);
        }
        let mut stmt = tx.prepare("SELECT id,stamp FROM layout_history ORDER BY id DESC")?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    })
}

// 以稳定序号选择，提交成功才弹出已撤销的步骤，避免反复撤销在两个状态间跳转。
pub(crate) fn restore(p: &Paths, current: &Base, id: i64) -> Result<Base> {
    let _guard = p.writer.lock().unwrap_or_else(|e| e.into_inner());
    let mut db = super::Database::open_at(p, p.database()?, "wal", false)?;
    let next = db.transaction(|tx| {
        super::migration::completed(tx)?;
        ensure!(
            super::Database::read_base(tx, p)? == *current,
            "配置已变化，请刷新后重试"
        );
        let raw: String =
            tx.query_row("SELECT data FROM layout_history WHERE id=?", [id], |r| {
                r.get(0)
            })?;
        let next = serde_json::from_str::<Snapshot>(&raw)?.merge(current)?;
        // 回退本身不生成新步骤，保留更早的全部历史。
        ensure!(
            super::delta::same_files(current, &next),
            "布局恢复不能改变文件索引"
        );
        super::delta::apply(tx, p, current, &next)?;
        tx.execute("DELETE FROM layout_history WHERE id>=?", [id])?;
        Ok(next)
    })?;
    store::remember(p, &next);
    super::backups::automatic(p, &next, "daily");
    Ok(next)
}
