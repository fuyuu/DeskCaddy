use crate::{
    backup,
    links::Identity,
    model::{Base, Item, Target},
    session::{Paths, shell_path},
    store,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Transaction, params};
use std::path::{Path, PathBuf};

/// 实际动作与结构版本 1 的编码一致，生成链接的程序来源不能作为还原目标。
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum Import {
    Move = 1,
    Copy = 2,
    Generated = 3,
    Removed = 4,
}

pub(crate) struct Evidence<'a> {
    pub item: &'a Item,
    pub source: &'a Path,
    pub action: Import,
    pub identity: Identity,
    pub directory: bool,
    pub hash: Option<&'a str>,
    pub backup: Option<&'a Path>,
}

impl Evidence<'_> {
    /// 初次写入后仅改变排序和归属，备份分类保留导入时的盒名。
    pub(crate) fn record(&self, tx: &Transaction<'_>) -> Result<()> {
        let name = self
            .source
            .file_name()
            .and_then(|s| s.to_str())
            .context("来源文件名无效")?;
        let kind = if self.directory {
            2
        } else if self.action == Import::Generated || backup::valid_link_name(&self.item.name) {
            0
        } else {
            1
        };
        let path = path_text(self.source)?;
        let hash = self.hash.map(str::as_bytes);
        let count=tx.execute("UPDATE items SET source_path=?,original_name=?,import_action=?,item_kind=?,
            volume_id=?,file_id=?,file_hash=?,created_at=CAST(unixepoch('subsec')*1000 AS INTEGER) WHERE id=?",
            params![path,name,self.action as i32,kind,self.identity.volume.to_le_bytes(),self.identity.id,hash,self.item.id])?;
        ensure!(count == 1, "导入条目不存在");
        if let Some(backup) = self.backup {
            tx.execute("INSERT INTO backups(id,item_id,original_name,original_path,backup_path,box_id,box_name,file_hash,created_at,status)
                SELECT i.id,i.id,i.original_name,i.source_path,?,b.id,b.name,i.file_hash,i.created_at,0
                FROM items i JOIN boxes b ON i.box_id=b.id WHERE i.id=?",params![path_text(backup)?,self.item.id])?;
        }
        Ok(())
    }
}

/// 只接受能无损写入 TEXT 的路径。保留 UNC、扩展前缀及原始大小写。
fn path_text(path: &Path) -> Result<&str> {
    shell_path(path).context("来源路径无效")?;
    path.to_str().context("来源路径无法无损编码")
}

/// 由模型和稳定 ID 重新推导保管路径，绝不直接拼接数据库提供的相对路径。
fn relative(paths: &Paths, it: &Item) -> Result<Option<String>> {
    if matches!(it.target, Some(Target::Path(_))) {
        return Ok(None);
    }
    for part in [&it.id, &it.name] {
        ensure!(
            !part.is_empty()
                && !part.ends_with([' ', '.'])
                && !part.contains(['/', '\\', ':', '\0', '?', '*', '"', '<', '>', '|']),
            "保管路径成分无效 {part}"
        );
    }
    if it.target.is_none() {
        ensure!(
            backup::valid_link_name(&it.name),
            "旧盒保管路径必须是快捷方式"
        );
    }
    let full = store::item_path(paths, it);
    paths.check_path(&full).context("保管路径越界或包含联接")?;
    let rel = full
        .strip_prefix(&paths.data)?
        .to_str()
        .context("保管路径无法无损编码")?;
    Ok(Some(rel.replace('\\', "/")))
}

pub(super) fn save(tx: &Transaction<'_>, base: &Base, paths: &Paths) -> Result<()> {
    write(tx, base, paths, None)
}

/// 旧链接的来源、操作类型和摘要由文件证据维护，排序更新不重置这些字段。
pub(super) fn write(
    tx: &Transaction<'_>,
    base: &Base,
    paths: &Paths,
    previous: Option<&Base>,
) -> Result<()> {
    let mut stmt = tx.prepare(
        "INSERT INTO items(id,box_id,display_name,original_name,stored_name,item_kind,storage_mode,
        import_action,source_path,stored_path,slot,sort_order,volume_id,file_id,status)
        VALUES(?1,?2,?3,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14) ON CONFLICT(id) DO UPDATE SET
        box_id=excluded.box_id,slot=excluded.slot,sort_order=excluded.sort_order,status=excluded.status,
        updated_at=CAST(unixepoch('subsec')*1000 AS INTEGER)",
    )?;
    for b in &base.boxes {
        let old = previous.and_then(|v| v.box_by_id(&b.id));
        for (order, it) in b.items.iter().enumerate() {
            if old.and_then(|v| v.items.get(order)) == Some(it) {
                continue;
            }
            // 旧模型只有映射能确认动作。普通盒和旧链接不能凭扩展名或来源推断移动授权。
            let (mode, source, identity) = match &it.target {
                None => (0, None, None),
                Some(Target::Path(p)) => (1, Some(path_text(p)?), None),
                Some(Target::Stored { origin, identity }) => {
                    (2, Some(path_text(origin)?), Some(identity))
                }
            };
            let stored = relative(paths, it)?;
            let volume = identity.map(|v| v.volume.to_le_bytes());
            let file = identity.map(|v| v.id);
            stmt.execute(params![
                it.id,
                b.id,
                it.name,
                stored.as_ref().map(|_| &it.name),
                (mode == 0).then_some(0),
                mode,
                (mode == 1).then_some(0),
                source,
                stored,
                it.slot.map(i64::try_from).transpose()?,
                i64::try_from(order)?,
                volume,
                file,
                it.missing
            ])
            .with_context(|| format!("保存条目 {} 失败", it.id))?;
        }
    }
    Ok(())
}

pub(super) fn load(tx: &Transaction<'_>, base: &mut Base, paths: &Paths) -> Result<()> {
    let mut stmt = tx.prepare("SELECT * FROM items WHERE box_id=? ORDER BY sort_order")?;
    for b in &mut base.boxes {
        let mut rows = stmt.query([&b.id])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get("id")?;
            let name: String = r.get("display_name")?;
            let source = r
                .get::<_, Option<String>>("source_path")?
                .map(PathBuf::from);
            if let Some(p) = &source {
                path_text(p)?;
            }
            let volume: Option<[u8; 8]> = r.get("volume_id").context("卷号长度无效")?;
            let file: Option<[u8; 16]> = r.get("file_id").context("文件身份长度无效")?;
            let mode: i64 = r.get("storage_mode")?;
            let kind: Option<i64> = r.get("item_kind")?;
            let action: Option<i64> = r.get("import_action")?;
            ensure!(
                kind.is_none_or(|v| (0..=2).contains(&v)) && (mode != 0 || kind == Some(0)),
                "条目类型无效 {id}"
            );
            ensure!(
                action.is_none_or(|v| (0..=4).contains(&v)),
                "导入动作无效 {id}"
            );
            let target = match (mode, source, volume, file) {
                // 旧链接的迁移来源只作历史证据，不能据此变成映射或授予移除权限。
                (0, _, None, None) | (0, _, Some(_), Some(_)) => None,
                (1, Some(path), None, None) => Some(Target::Path(path)),
                (2, Some(origin), Some(volume), Some(file)) => Some(Target::Stored {
                    origin,
                    identity: Identity {
                        volume: u64::from_le_bytes(volume),
                        id: file,
                    },
                }),
                _ => bail!("条目 {id} 保管方式、来源或文件身份不一致，模式 {mode}"),
            };
            let missing = match r.get::<_, i64>("status")? {
                0 => false,
                1 => true,
                n => bail!("条目状态无法载入 {n}，条目 {id}"),
            };
            let it = Item {
                id,
                name,
                target,
                slot: r
                    .get::<_, Option<i64>>("slot")?
                    .map(usize::try_from)
                    .transpose()
                    .context("格号无效")?,
                missing,
            };
            let expected = relative(paths, &it)?;
            ensure!(
                expected == r.get::<_, Option<String>>("stored_path")?
                    && expected.as_ref().map(|_| &it.name)
                        == r.get::<_, Option<String>>("stored_name")?.as_ref(),
                "保管路径与条目 ID、类型或文件名不符 {}",
                it.id
            );
            b.items.push(it);
        }
    }
    Ok(())
}
