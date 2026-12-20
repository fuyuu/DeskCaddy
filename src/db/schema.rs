use super::connection::Database;
use anyhow::{Result, ensure};
use rusqlite::{Connection, Transaction};

pub(super) const CURRENT: i32 = 1;

/// 版本检查不得依赖已完成连接配置，负值同样视为无法识别。
pub(super) fn version(conn: &Connection) -> Result<i32> {
    let n = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        (0..=CURRENT).contains(&n),
        "不支持数据库版本 {n}，当前最高版本 {CURRENT}"
    );
    Ok(n)
}

impl Database {
    /// 仅显式初始化时升级，打开连接本身不会导入或清空数据。
    pub(super) fn initialize(&mut self) -> Result<()> {
        self.initialize_with(|_| Ok(()))
    }

    pub(super) fn initialize_with(
        &mut self,
        checkpoint: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        // 非空旧结构必须在升级事务开始前独立备份，失败时不触碰原结构。
        if version(&self.conn)? < CURRENT
            && self
                .conn
                .prepare("SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'")?
                .exists([])?
        {
            super::backups::before_upgrade(&self.paths, &self.conn)?;
        }
        self.transaction(|tx| {
            if version(tx)? == CURRENT { return Ok(()); }
            // 版本 0 只接受空库或已知的两列设置样本，不猜测其他旧结构。
            let objects: i64 = tx.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'",
                [], |r| r.get(0),
            )?;
            if objects != 0 {
                let known: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_list
                       WHERE schema='main' AND name='settings' AND type='table' AND ncol=2 AND strict=1)
                     AND (SELECT count(*) FROM pragma_table_xinfo('settings')
                       WHERE type='TEXT' AND hidden=0 AND [notnull]=1
                         AND ((name='key' AND pk=1) OR (name='value' AND pk=0)))=2",
                    [], |r| r.get(0),
                )?;
                ensure!(objects == 1 && known, "未知的版本 0 数据库结构，已停止升级");
                tx.execute_batch("ALTER TABLE settings RENAME TO legacy_settings")?;
            }
            tx.execute_batch(include_str!("schema.sql"))?;
            if objects != 0 {
                tx.execute_batch("INSERT INTO settings(key,value,value_type) SELECT key,value,0 FROM legacy_settings;
                                  DROP TABLE legacy_settings")?;
            }
            checkpoint(tx)?;
            tx.pragma_update(None, "user_version", CURRENT)?;
            Ok(())
        })
    }
}
