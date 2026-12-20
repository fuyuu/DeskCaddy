//! 只在新建目录中构造候选库，保留失败现场。发布前后由完成记录和源快照区分。
use super::{connection::Database, legacy, schema};
use crate::{
    backup,
    model::{Base, id},
    session::Paths,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use std::{fs, io::Write, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Write,
    Verify,
    Ready,
    Published,
}

pub(super) fn completed(conn: &Connection) -> Result<(String, Vec<u8>)> {
    let (id, hash, count): (String, Vec<u8>, i64) = conn
        .query_row(
            "SELECT id,source_hash,count(*) OVER () FROM migration_history
         WHERE status=1 AND target_version=?1",
            [schema::CURRENT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .context("缺少数据库迁移完成记录，禁止回灌旧配置")?;
    ensure!(
        count == 1 && uuid::Uuid::parse_str(&id)?.to_string() == id && hash.len() == 32,
        "迁移记录不唯一或摘要无效"
    );
    Ok((id, hash))
}

fn snapshot(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = fs::File::create_new(path)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

/// 不依赖旧 JSON 的当前内容，只核对已发布库对应的只读源快照。
pub(super) fn verify(tx: &Connection, p: &Paths) -> Result<()> {
    let (id, hash) = completed(tx)?;
    let dir = p.checked_path(&p.data.join("Migration").join(id))?;
    ensure!(
        dir.is_dir() && legacy::hash(&legacy::read(p, &dir)?) == hash,
        "迁移快照缺失或源摘要不符，请核对"
    );
    ensure!(
        tx.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok",
        "数据库完整性检查失败"
    );
    ensure!(
        !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "数据库外键异常"
    );
    Ok(())
}

pub(crate) fn prepare(
    p: &Paths,
    initial: Option<&Base>,
    mut checkpoint: impl FnMut(Stage) -> Result<()>,
) -> Result<(Database, Vec<String>)> {
    let dest = p.database()?;
    if dest.try_exists()? {
        let mut db = Database::open_at(p, dest, "wal", false)?;
        db.transaction(|tx| verify(tx, p))?;
        return Ok((db, Vec::new()));
    }
    // 遗留主库日志不能与新库拼接。已发布后丢失主库也不能再次导入旧 JSON。
    for suffix in ["-wal", "-shm", "-journal"] {
        ensure!(
            !p.checked_path(&p.data.join(format!("deskcaddy.db{suffix}")))?
                .try_exists()?,
            "主库缺失但日志仍在，停止初始化"
        );
    }
    let root = p.checked_path(&p.data.join("Migration"))?;
    let mut s = legacy::source(p, initial)?;
    let hash = legacy::hash(&s.json);
    if root.try_exists()? {
        for e in fs::read_dir(&root)? {
            let old = p.checked_path(&e?.path())?;
            ensure!(old.is_dir(), "存在未知迁移现场");
            let ready = p.checked_path(&old.join("ready"))?;
            let candidate = p.checked_path(&old.join("candidate.db"))?;
            ensure!(
                !ready.try_exists()? || candidate.try_exists()?,
                "已切换的主库缺失，禁止再次导入旧配置"
            );
            let stamp = p.checked_path(&old.join("source.sha256"))?;
            ensure!(fs::read(stamp)? == hash, "上次中断后旧数据已改变，需核对");
        }
    }
    let files = legacy::inventory(p)?;
    let run = id();
    let dir = root.join(&run);
    fs::create_dir_all(&root)?;
    fs::create_dir(&dir)?;
    snapshot(&dir.join("source.sha256"), &hash)?;
    for (name, data) in legacy::FILES.iter().zip(&s.json) {
        if let Some(bytes) = data {
            snapshot(&dir.join(name), bytes)?;
        }
    }
    // 使用回滚日志构建独立候选库，关闭后确认发布不依赖伴随文件。
    let candidate = dir.join("candidate.db");
    let mut db = Database::open_at(p, candidate.clone(), "delete", true)?;
    db.initialize()?;
    s.base.validate()?;
    let boxes = i64::try_from(s.base.boxes.len())?;
    let items = i64::try_from(s.base.boxes.iter().map(|b| b.items.len()).sum::<usize>())?;
    db.transaction(|tx| {
        super::settings::save(tx, &s.base)?;
        super::boxes::save(tx, &s.base)?;
        checkpoint(Stage::Write)?;
        super::items::save(tx, &s.base, p)?;
        legacy::evidence(tx, p, &mut s, &files)?;
        tx.execute(
            "INSERT INTO migration_history(id,source_version,target_version,source_hash,
                box_count,item_count,status,created_at)
             VALUES(?,?,?,?,?,?,1,CAST(unixepoch('subsec')*1000 AS INTEGER))",
            params![run, s.version, schema::CURRENT, hash, boxes, items],
        )?;
        Ok(())
    })?;
    db.close()?;
    let mut db = Database::open_at(p, candidate.clone(), "delete", false)?;
    db.transaction(|tx| verify(tx, p))?;
    let actual = db.load_base()?;
    ensure!(actual == s.base, "候选库常驻数据复读不一致");
    checkpoint(Stage::Verify)?;
    let (unknown, missing): (i64, i64) = db.transaction(|tx| {
        Ok(tx.query_row(
            "SELECT count(*) FILTER(WHERE source_path IS NULL),
                    count(*) FILTER(WHERE status=1) FROM items",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })?;
    db.close()?;
    let summary = format!(
        "来源版本 {}，迁移前后均为 {boxes} 盒 {items} 项，未知来源 {unknown} 项，标记缺失 {missing} 项",
        s.version
    );
    snapshot(
        &dir.join("report.txt"),
        format!("{summary}\n{}", s.report.join("\n")).as_bytes(),
    )?;
    snapshot(&dir.join("ready"), &hash)?;
    checkpoint(Stage::Ready)?;
    ensure!(
        legacy::inventory(p)? == files && legacy::read(p, &p.data)? == s.json,
        "迁移期间原配置或实体发生变化，保留现场"
    );
    for suffix in ["-journal", "-wal", "-shm"] {
        ensure!(
            !dir.join(format!("candidate.db{suffix}")).try_exists()?
                && !p.data.join(format!("deskcaddy.db{suffix}")).try_exists()?,
            "存在未合并的数据库日志"
        );
    }
    backup::publish(&candidate, &dest).context("独占发布失败，未覆盖现有数据库")?;
    checkpoint(Stage::Published)?;
    if s.version > 0 {
        super::backups::automatic(p, &s.base, "migration");
    }
    Ok((Database::open_at(p, dest, "wal", false)?, s.report))
}
