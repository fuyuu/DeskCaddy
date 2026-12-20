pub(crate) mod backups;
#[cfg(test)]
mod batch_tests;
mod boxes;
mod connection;
pub(crate) mod delta;
pub(crate) mod history;
#[cfg(test)]
mod import_tests;
pub(crate) mod items;
mod legacy;
pub(crate) mod migration;
#[cfg(test)]
mod migration_tests;
#[cfg(test)]
mod operation_tests;
pub(crate) mod operations;
#[cfg(test)]
mod restore_tests;
mod schema;
#[cfg(test)]
mod schema_tests;
mod settings;
#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
mod state_tests;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod tests;

use crate::model::Base;
use anyhow::{Context, Result, ensure};
pub(crate) use connection::Database;

impl Database {
    /// DB03 仅在样例库整体写入常驻模型，历史备份、操作和迁移证据独立保留。
    #[cfg(test)]
    pub(super) fn save_base(&mut self, base: &Base) -> Result<()> {
        base.validate().context("保存前常驻模型校验失败")?;
        let paths = self.paths.clone();
        self.transaction(|tx| {
            tx.execute_batch("DELETE FROM layout_presets; DELETE FROM items; DELETE FROM boxes")?;
            settings::save(tx, base)?;
            boxes::save(tx, base)?;
            items::save(tx, base, &paths)
        })
    }

    /// 同一事务读取一致状态。提前检查孤儿记录，避免按盒装配时静默丢失条目。
    pub(crate) fn load_base(&mut self) -> Result<Base> {
        let paths = self.paths.clone();
        self.transaction(|tx| Self::read_base(tx, &paths))
    }
    fn read_base(tx: &rusqlite::Transaction<'_>, paths: &crate::session::Paths) -> Result<Base> {
        ensure!(
            !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "数据库外键损坏"
        );
        let mut base = settings::load(tx)?;
        boxes::load(tx, &mut base)?;
        items::load(tx, &mut base, paths)?;
        base.validate().context("读回常驻模型校验失败")?;
        Ok(base)
    }
}
