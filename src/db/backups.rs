//! SQLite 在线快照和受确认保护的主库恢复。任何阶段都不移动业务实体。
use super::{Database, legacy, migration, schema};
use crate::{
    backup, links,
    model::{Base, Target, id},
    session::Paths,
    store,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const FILES: [&str; 4] = [
    "deskcaddy.db",
    "deskcaddy.db-wal",
    "deskcaddy.db-shm",
    "deskcaddy.db-journal",
];

fn now() -> Result<u128> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
}

pub fn take_warning(p: &Paths) -> Option<String> {
    p.snapshot_warning
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

fn warn(p: &Paths, e: anyhow::Error) {
    let text = format!("数据库备份未完成，已保留上次快照。{e:#}");
    eprintln!("{text}");
    *p.snapshot_warning.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
}

/// 独立记录最新备份位置。偏好切换后即使主库无法打开也不从过期快照猜测位置。
fn remember_root(p: &Paths, base: &Base) -> Result<()> {
    let marker = p.checked_path(&p.data.join("snapshot-root.json"))?;
    let data = serde_json::to_vec(&base.backup)?;
    if marker.try_exists()? {
        links::inspect(p, &marker, false)?;
        if fs::read(&marker)? == data {
            return Ok(());
        }
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&p.data)?;
    tmp.write_all(&data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(marker)?;
    Ok(())
}

fn preference(p: &Paths) -> Result<Option<PathBuf>> {
    let marker = p.checked_path(&p.data.join("snapshot-root.json"))?;
    if !marker.try_exists()? {
        return Ok(None);
    }
    links::inspect(p, &marker, false)?;
    let root: Option<PathBuf> = serde_json::from_slice(&fs::read(marker)?)?;
    if let Some(r) = &root {
        p.check_path(r)?;
    }
    Ok(root)
}

fn directory(p: &Paths, root: Option<&Path>) -> Result<PathBuf> {
    let root = backup::validate_root(p, root.unwrap_or(&p.backup))?;
    let dir = p.checked_path(&root.join("Database"))?;
    fs::create_dir_all(&dir)?;
    links::inspect(p, &dir, true)?;
    Ok(dir)
}

/// 候选库必须完整、外键有效、模型可复读，并属于本实例；拒绝额外触发器。
fn validate(p: &Paths, file: &Path) -> Result<Base> {
    let conn = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    ensure!(schema::version(&conn)? == schema::CURRENT, "快照版本不兼容");
    migration::verify(&conn, p)?;
    ensure!(
        !conn
            .prepare("SELECT 1 FROM sqlite_schema WHERE type IN ('trigger','view')")?
            .exists([])?,
        "快照包含非业务结构"
    );
    let tx = conn.unchecked_transaction()?;
    let base = Database::read_base(&tx, p)?;
    if let Some(root) = &base.backup {
        p.check_path(root)?;
    }
    Ok(base)
}

#[cfg(test)]
thread_local! {
    pub(super) static FULL:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
    pub(super) static INTERRUPT:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
}

/// 在线备份从独立读连接获取已提交视图，输出改用回滚日志，关闭后重新读取再独占发布。
fn publish(p: &Paths, src: &Connection, dir: &Path, kind: &str) -> Result<PathBuf> {
    let stage = tempfile::tempdir_in(dir)?;
    let file = stage.path().join("snapshot.db");
    let mut dest = Connection::open(&file)?;
    #[cfg(test)]
    if FULL.replace(false) {
        dest.pragma_update(None, "max_page_count", 1)?;
    }
    {
        let job = Backup::new(src, &mut dest)?;
        ensure!(
            matches!(job.step(-1)?, StepResult::Done),
            "数据库忙，快照未完成"
        );
    }
    dest.pragma_update(None, "journal_mode", "DELETE")?;
    dest.close().map_err(|(_, e)| e)?;
    if kind == "upgrade" {
        let copy = Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        ensure!(
            schema::version(&copy)? == schema::version(src)?
                && copy.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok"
                && !copy.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "旧结构快照验证失败"
        );
    } else {
        validate(p, &file)?;
    }
    let stamp = now()?;
    let name = format!("{stamp:020}-{}-{kind}-{}.db", stamp / 86_400_000, id());
    let path = p.checked_path(&dir.join(&name))?;
    // 摘要留在本机，移动或替换的外部数据库不能直接成为主库。
    let receipts = p.checked_path(&p.data.join("SnapshotReceipts"))?;
    fs::create_dir_all(&receipts)?;
    let mut receipt = File::create_new(receipts.join(&name))?;
    receipt.write_all(backup::digest(File::open(&file)?)?.as_bytes())?;
    receipt.sync_all()?;
    backup::publish(&file, &path)?;
    Ok(path)
}

pub(super) fn before_upgrade(p: &Paths, src: &Connection) -> Result<()> {
    let dir = directory(p, preference(p)?.as_deref())?;
    publish(p, src, &dir, "upgrade")?;
    Ok(())
}

pub(crate) fn automatic(p: &Paths, b: &Base, kind: &str) {
    let result = (|| -> Result<()> {
        remember_root(p, b)?;
        let dir = directory(p, b.backup.as_deref())?;
        if kind == "daily" {
            let day = format!("-{}-daily-", now()? / 86_400_000);
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(&day))
                    && receipt_matches(p, &path).unwrap_or(false)
                {
                    return Ok(());
                }
            }
        }
        let conn = Database::reader(p)?;
        publish(p, &conn, &dir, kind)?;
        Ok(())
    })();
    if let Err(e) = result {
        warn(p, e);
    }
}

pub fn snapshot(p: &Paths) -> Result<PathBuf> {
    let _writer = p.writer.lock().unwrap_or_else(|e| e.into_inner());
    let conn = Database::reader(p)?;
    let base = Database::read_base(&conn.unchecked_transaction()?, p)?;
    remember_root(p, &base)?;
    let dir = directory(p, base.backup.as_deref())?;
    publish(p, &conn, &dir, "manual")
}

fn receipt_matches(p: &Paths, path: &Path) -> Result<bool> {
    links::inspect(p, path, false)?;
    let receipt = p.checked_path(
        &p.data
            .join("SnapshotReceipts")
            .join(path.file_name().context("无快照名")?),
    )?;
    links::inspect(p, &receipt, false)?;
    Ok(fs::read_to_string(receipt)? == backup::digest(File::open(path)?)?)
}

#[derive(Debug, PartialEq)]
pub struct RecoveryPlan {
    pub candidate: Option<PathBuf>,
    pub changes: Vec<String>,
    pub evidence: Vec<PathBuf>,
    pub warnings: Vec<String>,
    digest: Option<String>,
    inventory: legacy::Inventory,
    original: Vec<(String, String)>,
    root: Option<PathBuf>,
}

/// 所有候选快照都在本地隔离副本验证。扫描只读，绝不使用清单记录的来源路径执行文件操作。
pub fn recovery_plan(p: &Paths) -> Result<RecoveryPlan> {
    p.check()?;
    let root = preference(p)?;
    let mut plan = RecoveryPlan {
        candidate: None,
        changes: vec![],
        evidence: vec![],
        warnings: vec![],
        digest: None,
        inventory: legacy::inventory(p)?,
        original: vec![],
        root: root.clone(),
    };
    // 确认期间主库、日志、实体有任何变化时都要重新预览。
    for name in FILES {
        let path = p.checked_path(&p.data.join(name))?;
        if path.try_exists()? {
            links::inspect(p, &path, false)?;
            plan.original
                .push((name.into(), backup::digest(File::open(path)?)?));
        }
    }
    let files = &plan.inventory;
    plan.evidence.extend(
        files
            .iter()
            .filter(|(_, h)| !h.is_empty())
            .map(|(rel, _)| p.data.join(rel)),
    );
    let backup_root = root.as_deref().unwrap_or(&p.backup);
    if !backup_root.try_exists()? {
        plan.warnings
            .push("备份目录离线，请连接原备份盘后重试。".into());
        return Ok(plan);
    }
    match backup::scan(p, backup_root) {
        Ok((good, bad)) => {
            plan.evidence.extend(good.into_iter().map(|r| r.path));
            plan.evidence.extend(bad);
        }
        Err(e) => {
            plan.warnings.push(format!("备份不可用，{e:#}"));
            return Ok(plan);
        }
    }
    let dir = p.checked_path(&backup_root.join("Database"))?;
    if !dir.try_exists()? {
        return Ok(plan);
    }
    let mut candidates = fs::read_dir(&dir)?
        .map(|e| e.map(|x| x.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    candidates.sort();
    for path in candidates.into_iter().rev() {
        if path.extension() != Some("db".as_ref()) {
            continue;
        }
        let result = (|| -> Result<(Base, String, Vec<String>)> {
            let stage = tempfile::tempdir_in(&p.data)?;
            let copy = stage.path().join("candidate.db");
            ensure!(receipt_matches(p, &path)?, "快照摘要不匹配");
            fs::copy(&path, &copy)?;
            let digest = backup::digest(File::open(&copy)?)?;
            ensure!(
                digest
                    == fs::read_to_string(
                        p.data
                            .join("SnapshotReceipts")
                            .join(path.file_name().unwrap())
                    )?,
                "快照读取期间变化"
            );
            let base = validate(p, &copy)?;
            let conn = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut changes = vec![];
            // 普通盒与旧链接均复核保管身份和可用的文件摘要，不触碰映射目标。
            for it in base.boxes.iter().flat_map(|b| &b.items) {
                if matches!(it.target, Some(Target::Path(_))) {
                    continue;
                }
                let target = store::item_path(p, it);
                if !target.try_exists()? {
                    continue;
                }
                let source = crate::restore_target::Source::read(&conn, it)?;
                let actual = links::inspect(p, &target, target.is_dir())?.1;
                let hash = files
                    .get(target.strip_prefix(&p.data)?)
                    .filter(|s| !s.is_empty())
                    .map(String::as_str);
                if let Err(e) = source.verify(actual, hash) {
                    changes.push(format!("待核对 {}  {e:#}", target.display()));
                }
            }
            Ok((base, digest, changes))
        })();
        let (base, digest, changes) = match result {
            Ok(v) => v,
            Err(e) => {
                plan.warnings
                    .push(format!("跳过 {}，{e:#}", path.display()));
                continue;
            }
        };
        plan.changes.extend(changes);
        let mut indexed = std::collections::HashSet::new();
        for it in base.boxes.iter().flat_map(|b| &b.items) {
            if let Some(Target::Path(path)) = &it.target {
                plan.changes.push(format!(
                    "快照中的映射会重新显示，只恢复引用  {}",
                    path.display()
                ));
                continue;
            }
            let target = store::item_path(p, it);
            indexed.insert(target.clone());
            if !target.try_exists()? {
                plan.changes
                    .push(format!("缺失或已还原，保留待核对  {}", target.display()));
            }
        }
        for rel in files.keys().filter(|r| {
            (r.starts_with("Items") && r.components().count() == 3)
                || (r.starts_with("Vault")
                    && r.components().count() == 4
                    && r.iter().nth(2) == Some("content".as_ref()))
        }) {
            if !indexed.contains(&p.data.join(rel)) {
                plan.changes.push(format!("快照外实体  {}", rel.display()));
            }
        }
        plan.candidate = Some(path);
        plan.digest = Some(digest);
        break;
    }
    Ok(plan)
}

/// 恢复仅在启动阶段由持有单实例锁的宿主调用。先隔离损坏现场，最后一步独占发布。
pub fn restore_snapshot(p: &Paths, plan: &RecoveryPlan, confirmed: bool) -> Result<PathBuf> {
    ensure!(confirmed, "尚未确认切换快照");
    let _writer = p.writer.lock().unwrap_or_else(|e| e.into_inner());
    ensure!(
        &recovery_plan(p)? == plan,
        "预览后快照或实体已改变，请重新核对"
    );
    let src = plan.candidate.as_ref().context("无可信快照")?;
    let main = p.database()?;
    if main.try_exists()? {
        links::inspect(p, &main, false)?;
        let mut header = [0u8; 100];
        if File::open(&main)?.read_exact(&mut header).is_ok()
            && header.starts_with(b"SQLite format 3\0")
        {
            ensure!(
                i32::from_be_bytes(header[60..64].try_into()?) <= schema::CURRENT,
                "未来版本数据库禁止覆盖"
            );
            if let Ok(conn) = Database::reader(p)
                && migration::verify(&conn, p).is_ok()
            {
                bail!("主库仍有效，禁止用历史快照覆盖");
            }
        }
    }
    let stage = tempfile::tempdir_in(&p.data)?;
    let file = stage.path().join("candidate.db");
    fs::copy(src, &file)?;
    ensure!(
        Some(backup::digest(File::open(&file)?)?) == plan.digest,
        "候选快照已变化"
    );
    let mut base = validate(p, &file)?;
    if plan.root != base.backup {
        base.backup = plan.root.clone();
        let mut conn = Connection::open(&file)?;
        let tx = conn.transaction()?;
        super::settings::save(&tx, &base)?;
        tx.commit()?;
    }
    validate(p, &file)?;
    let archive = p.checked_path(&p.data.join("Recovery").join(id()))?;
    fs::create_dir_all(&archive)?;
    for name in FILES {
        let path = p.checked_path(&p.data.join(name))?;
        if path.try_exists()? {
            links::inspect(p, &path, false)?;
        }
    }
    for name in FILES {
        let path = p.data.join(name);
        if path.try_exists()? {
            backup::publish(&path, &archive.join(name))?;
        }
    }
    #[cfg(test)]
    if INTERRUPT.replace(false) {
        bail!("模拟切换中断");
    }
    backup::publish(&file, &main)?;
    *p.committed.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Ok(archive)
}
