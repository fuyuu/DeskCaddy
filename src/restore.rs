//! 逐项还原到个人桌面。每次只提交一个已校验的结果，备份目录始终只读。
use crate::{
    backup,
    links::{self, Identity},
    model::{Base, Item},
    session::Paths,
    store,
    transfer::{self, DragFile},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

/// 固定本次确认的条目，重试时从最新索引重新生成。
pub struct Plan {
    pub items: Vec<Item>,
    pub conflicts: Vec<String>,
}

#[derive(Default)]
pub struct Summary {
    pub saved: Vec<PathBuf>,
    pub failed: Vec<String>,
    pub cancelled: usize,
}

/// 预览同时计算桌面已有名称和本批内部重名。最终仍以独占发布结果为准。
pub fn plan(paths: &Paths, base: &Base, scope: Option<&str>) -> Result<Plan> {
    paths.check()?;
    base.validate()?;
    if let Some(id) = scope {
        base.box_by_id(id).context("目标盒不存在")?;
    }
    let mut names = HashSet::new();
    let mut result = Plan {
        items: vec![],
        conflicts: vec![],
    };
    for item in base
        .boxes
        .iter()
        .filter(|b| scope.is_none_or(|id| id == b.id))
        .flat_map(|b| &b.items)
    {
        if backup::valid_link_name(&item.name)
            && (!names.insert(item.name.to_lowercase())
                || paths.desktop.join(&item.name).try_exists().unwrap_or(true))
        {
            result.conflicts.push(item.name.clone());
        }
        result.items.push(item.clone());
    }
    Ok(result)
}

/// 取消仅停止尚未开始的项。被占用或失败的链接仍在原盒，其他项继续。
pub fn batch(
    paths: &Paths,
    base: &mut Base,
    plan: &Plan,
    mut stop: impl FnMut(usize) -> bool,
) -> Summary {
    let mut result = Summary::default();
    for (i, item) in plan.items.iter().enumerate() {
        if stop(i) {
            result.cancelled = plan.items.len() - i;
            break;
        }
        match one(paths, base, &item.id) {
            Ok(path) => result.saved.push(path),
            Err(err) => result.failed.push(format!("{}  {err:#}", item.name)),
        }
    }
    result
}

/// 先提交新索引，失败时原盒和目标盒都保持不变。
pub fn delete_box(paths: &Paths, base: &mut Base, id: &str, target: Option<&str>) -> Result<()> {
    let mut next = base.clone();
    next.remove_box(id, target)?;
    store::save(paths, &next)?;
    *base = next;
    Ok(())
}

/// 日志先于发布写入，临时文件在同卷改名后仍保留文件身份，重试时据此区分已有的同名文件。
#[derive(Serialize, Deserialize)]
struct Receipt {
    source: Identity,
    destination: Identity,
    hash: String,
    name: String,
}

/// 原名优先，后续保留扩展名并追加编号，超长名称为编号留出 UTF-16 空间。
fn candidate(name: &str, n: u32) -> String {
    if n == 1 {
        return name.to_owned();
    }
    let (stem, ext) = name.rsplit_once('.').unwrap();
    let suffix = format!(" ({n}).{ext}");
    let mut units = suffix.encode_utf16().count();
    let prefix: String = stem
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 255
        })
        .collect();
    prefix + &suffix
}

/// 持有已核验目标的只读锁，直到收纳副本删除完成。
fn verify(paths: &Paths, path: &Path, drag: &DragFile) -> Result<(File, Identity)> {
    let file = transfer::lock_link(paths, path)?;
    let (_, identity) = links::inspect_handle(&file, path, false)?;
    ensure!(
        backup::digest(&file)? == drag.hash && transfer::zone_digest(path)? == drag.zone,
        "还原内容或安全标记不符"
    );
    Ok((file, identity))
}

fn publish(paths: &Paths, drag: &DragFile, log: &Path) -> Result<(PathBuf, File)> {
    if log.try_exists()? {
        let file = transfer::lock_link(paths, log)?;
        links::inspect_handle(&file, log, false)?;
        let receipt: Receipt = serde_json::from_reader(file)?;
        ensure!(
            backup::valid_link_name(&receipt.name),
            "还原记录中的文件名无效"
        );
        let path = paths.checked_path(&paths.desktop.join(&receipt.name))?;
        if receipt.source == drag.identity && receipt.hash == drag.hash && path.try_exists()? {
            // 桌面上另一个同名文件不能作为已经还原的凭据。
            if links::inspect(paths, &path, false)?.1 == receipt.destination {
                let (target, actual) = verify(paths, &path, drag)?;
                ensure!(actual == receipt.destination, "已还原文件发生变化");
                return Ok((path, target));
            }
        }
    }
    publish_copy(paths, drag, Some(log))
}

/// 桌面发布共用校验及防覆盖逻辑。从备份找回时没有收纳副本需要移除，也不依赖日志目录。
fn publish_copy(paths: &Paths, drag: &DragFile, log: Option<&Path>) -> Result<(PathBuf, File)> {
    let stage = tempfile::Builder::new()
        .prefix(".DeskCaddy-")
        .tempdir_in(&paths.desktop)?;
    let temp = stage.path().join("restore.tmp");
    backup::copy_link(&drag.path, &temp)?;
    File::options().write(true).open(&temp)?.sync_all()?;
    let (_, destination) = verify(paths, &temp, drag)?;
    for n in 1..=u32::MAX {
        let name = candidate(&drag.item.name, n);
        let path = paths.desktop.join(&name);
        if fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        paths.check_path(&path)?;
        let receipt = Receipt {
            source: drag.identity,
            destination,
            hash: drag.hash.clone(),
            name,
        };
        if let Some(log) = log {
            let mut tmp = tempfile::NamedTempFile::new_in(log.parent().unwrap())?;
            tmp.write_all(&serde_json::to_vec(&receipt)?)?;
            tmp.as_file().sync_all()?;
            tmp.persist(log)?;
        }
        // 预览后仍可能有新文件出现，只在确实发生重名时重试，其他错误立即返回。
        if let Err(err) = backup::publish(&temp, &path) {
            if path.try_exists()? {
                continue;
            }
            return Err(err);
        }
        let (target, actual) = verify(paths, &path, drag)?;
        ensure!(actual == destination, "还原文件被替换，收纳副本保留");
        return Ok((path, target));
    }
    anyhow::bail!("无法分配可用名称")
}

/// 仅复制所选备份，持有来源只读锁到目标校验结束。保留独立备份和当前的收纳索引。
pub fn backup(paths: &Paths, record: &backup::Record) -> Result<PathBuf> {
    paths.check()?;
    links::inspect(paths, &paths.desktop, true)?;
    backup::recheck(paths, record)?;
    let source = transfer::lock_link(paths, &record.path)?;
    let (_, identity) = links::inspect_handle(&source, &record.path, false)?;
    ensure!(backup::digest(&source)? == record.sha256, "备份内容已变化");
    let snapshot = DragFile {
        path: record.path.clone(),
        item: Item::new(&record.name),
        identity,
        hash: record.sha256.clone(),
        zone: transfer::zone_digest(&record.path)?,
    };
    Ok(publish_copy(paths, &snapshot, None)?.0)
}

/// 选择以预览行号为准，不能用同名文件作为唯一键。
#[derive(Default)]
pub struct Recovery {
    pub saved: Vec<PathBuf>,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

pub fn recover_selected(
    paths: &Paths,
    records: &[backup::Record],
    selected: &[usize],
) -> Result<Recovery> {
    let indices: HashSet<_> = selected.iter().copied().collect();
    ensure!(
        indices.iter().all(|&i| i < records.len()),
        "选择的版本已失效"
    );
    let mut report = Recovery::default();
    for (index, record) in records.iter().enumerate() {
        let label = format!(
            "{} / {} ({})",
            record.box_name, record.name, record.operation_id
        );
        if !indices.contains(&index) {
            report.skipped.push(label);
            continue;
        }
        match backup(paths, record) {
            Ok(path) => report.saved.push(path),
            Err(err) => report.failed.push(format!("{label}  {err:#}")),
        }
    }
    Ok(report)
}

/// 每项拥有独立日志。首次提交失败可复用同一份已发布且校验通过的桌面文件。
pub fn one(paths: &Paths, base: &mut Base, id: &str) -> Result<PathBuf> {
    paths.check()?;
    base.validate()?;
    links::inspect(paths, &paths.desktop, true)?;
    let item = base
        .boxes
        .iter()
        .flat_map(|b| &b.items)
        .find(|i| i.id == id)
        .context("条目已不在盒内")?;
    if item.target.is_some() {
        return crate::vault::restore(paths, base, item.clone());
    }
    let drag = transfer::prepare_drag(paths, item)?;
    let dir = paths.checked_path(&paths.data.join("Journal").join("Restore"))?;
    fs::create_dir_all(&dir)?;
    let log = dir.join(format!("{id}.json"));
    let (target, _guard) = publish(paths, &drag, &log)?;
    transfer::remove_stored(paths, base, &drag)?;
    if let Err(err) = fs::remove_file(log) {
        eprintln!("已还原，清理还原日志失败：{err}");
    }
    Ok(target)
}
