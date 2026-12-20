use super::{Database, migration};
use crate::{
    model::{Base, Item},
    session::Paths,
};
use anyhow::{Result, ensure};
use rusqlite::Transaction;
use std::collections::HashMap;

#[cfg(test)]
thread_local! {
    // 仅对当前测试线程的下一次保存限制页数，其他隔离根和正式构建不受影响。
    pub(crate) static LIMIT_NEXT_SAVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 文件操作必须携带操作前的索引；普通窗口保存只能改变排列与归属，不能复活或遗忘实体。
fn entries(base: &Base) -> HashMap<&str, (&str, usize, &Item)> {
    base.boxes
        .iter()
        .flat_map(|b| {
            b.items
                .iter()
                .enumerate()
                .map(move |(i, it)| (it.id.as_str(), (b.id.as_str(), i, it)))
        })
        .collect()
}

pub(super) fn same_files(a: &Base, b: &Base) -> bool {
    let a = entries(a);
    let b = entries(b);
    a.len() == b.len()
        && a.iter().all(|(id, (_, _, it))| {
            b.get(id)
                .is_some_and(|(_, _, other)| it.name == other.name && it.target == other.target)
        })
}

/// 先释放变化行的唯一排序位置，跨盒更新完成后才删空盒。事务失败时临时序号一并回滚。
pub(super) fn apply(tx: &Transaction<'_>, p: &Paths, old: &Base, next: &Base) -> Result<()> {
    let before = entries(old);
    let after = entries(next);
    let offset =
        i64::try_from(before.len() + after.len() + old.boxes.len() + next.boxes.len() + 1)?;
    for (id, (owner, pos, it)) in &before {
        match after.get(id) {
            None => {
                tx.execute("DELETE FROM items WHERE id=?", [id])?;
            }
            Some((dest, new_pos, new_item)) => {
                ensure!(
                    it.name == new_item.name && it.target == new_item.target,
                    "禁止替换已有条目身份 {id}"
                );
                if owner != dest || pos != new_pos {
                    tx.execute(
                        "UPDATE items SET sort_order=sort_order+? WHERE id=?",
                        rusqlite::params![offset, id],
                    )?;
                }
            }
        }
    }
    for (i, b) in old.boxes.iter().enumerate() {
        if next.boxes.get(i).is_none_or(|n| n.id != b.id) {
            tx.execute(
                "UPDATE boxes SET sort_order=sort_order+? WHERE id=?",
                rusqlite::params![offset, b.id],
            )?;
        }
    }
    for (i, group) in old.layouts.iter().enumerate() {
        if let Some(group) = group {
            for id in group.keys() {
                if !next.layouts[i].as_ref().is_some_and(|g| g.contains_key(id)) {
                    tx.execute(
                        "DELETE FROM layout_presets WHERE preset_index=? AND box_id=?",
                        rusqlite::params![i64::try_from(i)?, id],
                    )?;
                }
            }
        }
    }
    super::boxes::write(tx, next, Some(old))?;
    super::items::write(tx, next, p, Some(old))?;
    for b in &old.boxes {
        if next.box_by_id(&b.id).is_none() {
            tx.execute("DELETE FROM boxes WHERE id=?", [&b.id])?;
        }
    }
    // 只移动图标时完全跳过设置语句；布局内容独立保存，仅存在标记归属设置。
    if old.appearance != next.appearance
        || old.scenes != next.scenes
        || old.hotkey != next.hotkey
        || old.backup != next.backup
        || old.resident != next.resident
        || old.search_on_summon != next.search_on_summon
        || old.magnets != next.magnets
        || old.layout_locked != next.layout_locked
        || old.desktop_gesture != next.desktop_gesture
        || old
            .layouts
            .iter()
            .zip(&next.layouts)
            .any(|(a, b)| a.is_some() != b.is_some())
    {
        super::settings::save(tx, next)?;
    }
    Ok(())
}

impl Database {
    fn update(
        &mut self,
        expected: &Base,
        next: &Base,
        extra: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<bool> {
        let paths = self.paths.clone();
        self.transaction(|tx| {
            migration::completed(tx)?;
            let old = Self::read_base(tx, &paths)?;
            ensure!(
                same_files(&old, expected),
                "文件索引已变化，拒绝旧快照覆盖，请重新加载"
            );
            if old != *next {
                super::history::record(tx, &old, next)?;
                apply(tx, &paths, &old, next)?;
            }
            extra(tx)?;
            Ok(old != *next)
        })
    }
}

/// 已有库不触发迁移，不对失踪的数据库执行隐式重建。
pub(crate) fn save(
    p: &Paths,
    expected: &Base,
    next: &Base,
    extra: impl FnOnce(&Transaction<'_>) -> Result<()>,
) -> Result<bool> {
    let file = p.database()?;
    if !file.try_exists()? {
        ensure!(
            p.committed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none(),
            "已加载的主库丢失"
        );
        migration::prepare(p, Some(next), |_| Ok(()))?;
        return Ok(true);
    }
    let mut db = Database::open_at(p, file, "wal", false)?;
    #[cfg(test)]
    if LIMIT_NEXT_SAVE.replace(false) {
        db.transaction(|tx| {
            let pages: i64 = tx.pragma_query_value(None, "page_count", |r| r.get(0))?;
            tx.pragma_update(None, "max_page_count", pages)?;
            Ok(())
        })?;
    }
    db.update(expected, next, extra)
}

/// 文件队列的独立短事务，不持有锁执行复制、交互或 Shell 拖放。
pub(crate) fn write<T>(p: &Paths, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
    let _guard = p.writer.lock().unwrap_or_else(|e| e.into_inner());
    Database::open_at(p, p.database()?, "wal", false)?.transaction(f)
}
