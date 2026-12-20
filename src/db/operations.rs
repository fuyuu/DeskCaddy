//! 文件系统与 SQLite 之间的短事务日志。恢复只修改索引和状态，绝不据日志路径删除文件。
use super::delta;
use crate::{
    backup,
    links::{self, Identity},
    model::{self, Base, Item},
    session::Paths,
    store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

/// 复用已校验过的旧日志；新日志已有暂存身份时绝不接受同名替换。
pub(crate) fn verify_import(
    p: &Paths,
    id: &str,
    target: &Path,
    identity: Identity,
    hash: &str,
) -> Result<()> {
    delta::write(p, |tx| {
        let encoded = serde_json::to_vec(&identity)?;
        let conflict=tx.prepare("SELECT 1 FROM file_operations WHERE id=?1 AND
            (operation_type<>0 OR expected_hash<>?2 OR (target_identity IS NOT NULL AND target_identity<>?3)
             OR (target_path IS NOT NULL AND target_path<>?4))")?
            .exists(params![id,hash.as_bytes(),encoded,text(target)?])?;
        ensure!(!conflict, "日志与保管实体身份冲突");
        tx.execute("UPDATE file_operations SET target_path=?,target_identity=? WHERE id=? AND target_identity IS NULL",
            params![text(target)?,encoded,id])?;
        Ok(())
    })
}

/// 发布后、索引前中断时补回保管身份。历史来源只采用与操作 ID、摘要匹配的证据。
pub(crate) fn recover_link(
    tx: &Transaction<'_>,
    id: &str,
    identity: Identity,
    hash: &str,
) -> Result<()> {
    use rusqlite::OptionalExtension;
    let info:Option<(String,Option<String>,bool)>=tx.query_row(
        "SELECT source_path,backup_path,created_at IS NOT NULL FROM file_operations WHERE id=? AND operation_type=0",
        [id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let Some((source, backup, current)) = info else {
        return Ok(());
    };
    let path = Path::new(&source);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("日志来源文件名无效")?;
    let generated = !backup::valid_link_name(name);
    let action = current.then_some(if generated { 3 } else { 2 });
    let confirmed = current
        || (!generated
            && !tx
                .prepare("SELECT 1 FROM backups WHERE id=? AND original_path<>?")?
                .exists(params![id, source])?);
    tx.execute(
        "UPDATE items SET source_path=?,original_name=COALESCE(?,original_name),import_action=?,
        volume_id=?,file_id=?,file_hash=? WHERE id=?",
        params![
            confirmed.then_some(&source),
            current.then_some(name),
            action,
            identity.volume.to_le_bytes(),
            identity.id,
            hash.as_bytes(),
            id
        ],
    )?;
    if let Some(path) = backup {
        tx.execute("INSERT OR IGNORE INTO backups(id,item_id,original_name,original_path,backup_path,box_id,box_name,file_hash,status)
            SELECT i.id,i.id,i.original_name,i.source_path,?,b.id,b.name,i.file_hash,0 FROM items i JOIN boxes b ON b.id=i.box_id WHERE i.id=?",
            params![path,id])?;
    }
    Ok(())
}

/// 先提交移除索引后，可能在真正清理前崩溃。把旧条目及归属信息和身份一起保留。
#[derive(Serialize, Deserialize)]
struct Removal {
    #[serde(flatten)]
    identity: Identity,
    item: Item,
    owner: String,
    source: Option<String>,
    original: String,
    action: Option<i32>,
    position: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum Kind {
    Import = 0,
    Restore = 1,
    Drag = 2,
}
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum Phase {
    Prepared = 0,
    BackedUp = 1,
    Staged = 2,
    Verified = 3,
    Indexed = 4,
    Completed = 5,
    Failed = 6,
    Cancelled = 7,
    Review = 8,
}

/// 仅在测试二进制中模拟突然退出。父测试负责两次重开并核对实体。
pub(crate) fn checkpoint(_point: &str) {
    #[cfg(test)]
    if std::env::var("DESKCADDY_CRASH_POINT").as_deref() == Ok(_point)
        && std::env::var_os("DESKCADDY_CRASH_ROOT").is_some()
    {
        std::process::exit(71);
    }
}

fn text(p: &Path) -> Result<&str> {
    p.to_str().context("操作路径无法无损编码")
}

pub(crate) struct Operation {
    pub id: String,
    paths: Paths,
}

impl Operation {
    /// 移入沿用稳定 ID。还原和拖出每次尝试单独编号，防止上次结果冒充本次提交。
    pub fn begin(
        p: &Paths,
        kind: Kind,
        it: &Item,
        owner: Option<&str>,
        source: &Path,
        target: Option<&Path>,
        identity: Identity,
        hash: Option<&str>,
    ) -> Result<Self> {
        let id = if kind == Kind::Import {
            it.id.clone()
        } else {
            model::id()
        };
        delta::write(p, |tx| {
            if kind != Kind::Import {
                ensure!(!tx.prepare("SELECT 1 FROM file_operations WHERE item_id=? AND phase=8 AND operation_type<>2")?.exists([&it.id])?,
                    "条目有未核实的文件操作，请先核对实体和备份");
            }
            let expected = if kind != Kind::Import && it.target.is_none() {
                let removal=tx.query_row("SELECT box_id,source_path,original_name,import_action,sort_order FROM items WHERE id=?",
                    [&it.id],|r|Ok(Removal{identity,item:it.clone(),owner:r.get(0)?,source:r.get(1)?,
                    original:r.get(2)?,action:r.get(3)?,position:r.get::<_,u32>(4)? as usize}))?;
                serde_json::to_vec(&removal)?
            } else {
                serde_json::to_vec(&identity)?
            };
            tx.execute("INSERT INTO file_operations(id,item_id,box_id,operation_type,source_path,target_path,phase,
                expected_identity,expected_hash,created_at,updated_at)
                VALUES(?1,?2,COALESCE(?3,(SELECT box_id FROM items WHERE id=?2)),?4,?5,?6,?9,?7,?8,
                CAST(unixepoch('subsec')*1000 AS INTEGER),CAST(unixepoch('subsec')*1000 AS INTEGER))",
                params![id,it.id,owner,kind as i32,text(source)?,target.map(text).transpose()?,
                expected,hash.map(str::as_bytes),Phase::Prepared as i32])?;
            Ok(())
        })?;
        Ok(Self {
            id,
            paths: p.clone(),
        })
    }

    /// 发布前记录最终路径与暂存实体身份，重名重试时同时替换两项证据。
    pub fn target(&self, path: &Path, identity: Identity) -> Result<()> {
        delta::write(&self.paths, |tx| {
            ensure!(tx.execute("UPDATE file_operations SET target_path=?,target_identity=?,phase=2,
                updated_at=CAST(unixepoch('subsec')*1000 AS INTEGER) WHERE id=? AND phase IN (0,1,2)",
                params![text(path)?,serde_json::to_vec(&identity)?,self.id])?==1,"操作不允许重新发布");
            Ok(())
        })
    }
    pub fn backup(&self, path: Option<&Path>) -> Result<()> {
        delta::write(&self.paths, |tx| {
            tx.execute(
                "UPDATE file_operations SET backup_path=? WHERE id=?",
                params![path.map(text).transpose()?, self.id],
            )?;
            self.mark(
                tx,
                Phase::BackedUp,
                if path.is_none() {
                    Some("用户已跳过备份")
                } else {
                    None
                },
            )
        })
    }
    /// 需要与索引一起提交的阶段由调用方传入当前事务。
    pub fn mark(&self, tx: &Transaction<'_>, phase: Phase, error: Option<&str>) -> Result<()> {
        ensure!(tx.execute("UPDATE file_operations SET phase=?,error_message=?,updated_at=CAST(unixepoch('subsec')*1000 AS INTEGER)
            WHERE id=? AND phase NOT IN (5,7)",params![phase as i32,error,self.id])?==1,"操作日志已结束或不存在");
        Ok(())
    }
    pub fn set(&self, phase: Phase, error: Option<&str>) -> Result<()> {
        delta::write(&self.paths, |tx| self.mark(tx, phase, error))
    }
    pub fn finish(&self) -> Result<()> {
        self.set(Phase::Completed, None)
    }
    pub fn fail(&self, error: &anyhow::Error) {
        if let Err(e) = self.set(Phase::Failed, Some(&format!("{error:#}"))) {
            eprintln!("保留未完成日志：{e:#}");
        }
    }
}

struct Pending {
    id: String,
    item: String,
    kind: i32,
    phase: i32,
    source: Option<String>,
    target: Option<String>,
    expected: Option<Vec<u8>>,
    actual: Option<Vec<u8>>,
    hash: Option<Vec<u8>>,
}

/// 无法访问、身份变化和摘要变化均不能当作文件缺失。
fn matches_file(
    p: &Paths,
    path: &Path,
    identity: Option<&[u8]>,
    hash: Option<&[u8]>,
) -> Result<bool> {
    let path = p.checked_path(path)?;
    if !path.try_exists()? {
        return Ok(false);
    }
    let directory = path.is_dir();
    let expected: Identity = serde_json::from_slice(identity.context("缺少文件身份证据")?)?;
    ensure!(
        links::inspect(p, &path, directory)?.1 == expected,
        "实体身份不符"
    );
    if !directory {
        ensure!(
            Some(backup::digest(fs::File::open(&path)?)?.as_bytes()) == hash,
            "实体摘要不符"
        );
    }
    Ok(true)
}

impl Pending {
    fn reconcile(&self, p: &Paths, b: &mut Base, op: &Operation) -> Result<Phase> {
        let indexed = b
            .boxes
            .iter()
            .flat_map(|s| &s.items)
            .find(|it| it.id == self.item);
        let target = self.target.as_deref().map(Path::new);
        let source = self.source.as_deref().map(Path::new);
        if self.kind == Kind::Import as i32 {
            // 旧日志已按独立凭证补齐后再核对，未发布的操作不移除原件。
            let Some(it) = indexed else {
                if self.phase <= 1
                    && target.is_some_and(|v| {
                        p.checked_path(v)
                            .is_ok_and(|f| matches!(f.try_exists(), Ok(false)))
                    })
                {
                    return Ok(Phase::Cancelled);
                }
                return Ok(Phase::Review);
            };
            let stored = store::item_path(p, it);
            ensure!(target == Some(stored.as_path()), "保管路径与索引不符");
            if matches_file(p, &stored, self.actual.as_deref(), self.hash.as_deref())? {
                return Ok(Phase::Completed);
            }
            return Ok(Phase::Review);
        }
        let src = source.context("缺少原始路径")?;
        if indexed.is_none()
            && self.phase == Phase::Indexed as i32
            && matches_file(p, src, self.expected.as_deref(), self.hash.as_deref())?
        {
            let prior: Removal =
                serde_json::from_slice(self.expected.as_deref().context("缺少原条目")?)?;
            ensure!(
                prior.item.id == self.item
                    && prior.item.target.is_none()
                    && backup::valid_link_name(&prior.item.name)
                    && store::item_path(p, &prior.item) == src,
                "原条目与保管位置不符"
            );
            let mut next = b.clone();
            let owner = next.box_mut(&prior.owner).context("原盒已不存在")?;
            owner
                .items
                .insert(prior.position.min(owner.items.len()), prior.item);
            store::save_with_records(p, b, &next, |tx| {
                tx.execute("UPDATE items SET source_path=?,original_name=?,import_action=?,volume_id=?,file_id=?,file_hash=? WHERE id=?",
                    params![prior.source,prior.original,prior.action,prior.identity.volume.to_le_bytes(),
                        prior.identity.id,self.hash,self.item])?;
                Ok(())
            })?;
            *b = next;
            return self.reconcile(p, b, op);
        }
        if let Some(it) = indexed {
            ensure!(store::item_path(p, it) == src, "来源与索引不符");
        }
        if self.kind == Kind::Drag as i32 {
            // Shell 不提供可信目标路径。没有明确成功回执时无权补删。
            return Ok(Phase::Review);
        }
        ensure!(self.kind == Kind::Restore as i32, "未知操作类型");
        let dst = target.context("缺少还原目标")?;
        if let Some(it) = indexed {
            ensure!(
                crate::restore_target::allowed_recovery(p, b, it, dst)?,
                "还原目标不在授权目录"
            );
        } else {
            // 索引已移除时仅允许核对先前登记的原始目录或当前桌面。
            let prior: Removal =
                serde_json::from_slice(self.expected.as_deref().context("缺少移除凭证")?)?;
            ensure!(
                dst.parent() == Some(p.desktop.as_path())
                    || (prior.action != Some(3)
                        && dst.parent()
                            == prior
                                .source
                                .as_deref()
                                .map(Path::new)
                                .and_then(Path::parent)),
                "还原目标与移除凭证不符"
            );
        }
        let exists = matches_file(p, src, self.expected.as_deref(), self.hash.as_deref())?;
        let published = matches_file(p, dst, self.actual.as_deref(), self.hash.as_deref())?;
        if published
            && !exists
            && (Phase::Staged as i32..=Phase::Indexed as i32).contains(&self.phase)
        {
            if let Some(it) = indexed {
                // 只有原索引、目标身份和文件摘要共同验证成功才补交索引。
                ensure!(
                    self.phase >= Phase::Verified as i32 || self.expected == self.actual,
                    "缺少发布确认"
                );
                let mut next = b.clone();
                for state in &mut next.boxes {
                    state.items.retain(|v| v.id != it.id);
                }
                store::save_with_records(p, b, &next, |tx| op.mark(tx, Phase::Completed, None))?;
                *b = next;
            }
            return Ok(Phase::Completed);
        }
        // 两份都已核验时只允许显式重试。还原凭证可复用原目标，恢复本身不删除任何副本。
        if exists && indexed.is_some() && (!published || matches!(self.phase, 3 | 4)) {
            return Ok(Phase::Cancelled);
        }
        Ok(Phase::Review)
    }
}

/// 读取队列后释放事务，在锁外核实磁盘。待核对的两份文件均保留，禁止按同名推断。
pub(crate) fn recover(p: &Paths, b: &mut Base, warnings: &mut Vec<String>) -> Result<()> {
    let pending = delta::write(p, |tx| {
        let mut stmt=tx.prepare("SELECT id,item_id,operation_type,phase,source_path,target_path,
            expected_identity,target_identity,expected_hash FROM file_operations WHERE phase NOT IN (5,7) ORDER BY created_at,id")?;
        Ok(stmt
            .query_map([], |r| {
                Ok(Pending {
                    id: r.get(0)?,
                    item: r.get(1)?,
                    kind: r.get(2)?,
                    phase: r.get(3)?,
                    source: r.get(4)?,
                    target: r.get(5)?,
                    expected: r.get(6)?,
                    actual: r.get(7)?,
                    hash: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for row in pending {
        let op = Operation {
            id: row.id.clone(),
            paths: p.clone(),
        };
        let (phase, reason) = match row.reconcile(p, b, &op) {
            Ok(phase) => (phase, String::new()),
            Err(e) => (Phase::Review, format!("{e:#}")),
        };
        if phase == Phase::Review {
            let msg = format!(
                "操作 {} 证据不足，保留现场。请核对两份文件和备份。{reason}",
                row.id
            );
            warnings.push(msg.clone());
            if row.phase != 8 {
                op.set(phase, Some(&msg))?;
            }
        } else {
            delta::write(p, |tx| {
                tx.execute("UPDATE file_operations SET phase=?,updated_at=CAST(unixepoch('subsec')*1000 AS INTEGER)
                    WHERE id=? AND phase<>5",params![phase as i32,row.id])?;
                Ok(())
            })?;
        }
    }
    Ok(())
}
