//! 按原位置优先逐项还原。每次只提交一个已校验的结果，备份目录始终只读。
use crate::db::operations::{Kind as OpKind, Operation, Phase, checkpoint};
use crate::restore_target::{self as target, Source};
pub use crate::restore_target::{Destination, Outcome, Policy};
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

/// 预览只保留稳定条目和预计去向，执行时从最新记录重新核验。
pub struct Plan {
    pub items: Vec<Item>,
    pub conflicts: Vec<String>,
    pub policy: Policy,
    pub previews: Vec<Result<Outcome, String>>,
    pub counts: Counts,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub original: usize,
    pub desktop: usize,
    pub unmapped: usize,
    pub existing: usize,
    pub unavailable: usize,
}

#[derive(Default)]
pub struct Summary {
    pub saved: Vec<PathBuf>,
    pub failed: Vec<String>,
    pub cancelled: usize,
    pub skipped: Vec<String>,
    pub outcomes: Vec<(String, Outcome)>,
}

pub fn plan(paths: &Paths, base: &Base, scope: Option<&str>) -> Result<Plan> {
    plan_with(paths, base, scope, Policy::Original)
}

/// 以完整路径预留名称，避免不同目录同名误报，也避免批内编号撞上其他原名。
pub fn plan_with(paths: &Paths, base: &Base, scope: Option<&str>, policy: Policy) -> Result<Plan> {
    paths.check()?;
    base.validate()?;
    if let Some(id) = scope {
        base.box_by_id(id).context("目标盒不存在")?;
    }
    let conn = crate::db::Database::reader(paths)?;
    let mut reserved = HashSet::new();
    // SQLite 来源和保管名已经过无损文本校验，按 Windows 路径大小写折叠进行批内比较。
    let key = |path: &Path| path.to_str().map(str::to_lowercase);
    let mut plan = Plan {
        items: vec![],
        conflicts: vec![],
        policy,
        previews: vec![],
        counts: Counts::default(),
    };
    for item in base
        .boxes
        .iter()
        .filter(|b| scope.is_none_or(|id| id == b.id))
        .flat_map(|b| &b.items)
    {
        let preview = (|| -> Result<Outcome> {
            let source = Source::read(&conn, item)?;
            let mut out = target::decide(paths, base, item, &source, policy, false)?;
            if matches!(
                out.destination,
                Destination::Original | Destination::Desktop
            ) {
                let file = paths.checked_path(&store::item_path(paths, item))?;
                let folder = file.is_dir();
                let dir = out.path.parent().context("缺少还原目录")?;
                let path = target::free(dir, &item.name, folder, |path| {
                    key(path).is_some_and(|v| reserved.contains(&v))
                })?;
                out.renamed = path != out.path;
                if out.renamed {
                    plan.conflicts.push(item.name.clone());
                }
                let (_, identity) =
                    links::inspect(paths, &file, folder).context("保管实体不可用")?;
                ensure!(
                    source.identity.is_none_or(|v| v == identity),
                    "保管实体已更换"
                );
                reserved.insert(key(&path).context("还原路径无法无损编码")?);
                out.path = path;
            }
            Ok(out)
        })();
        match preview.as_ref().map(|v| v.destination) {
            Ok(Destination::Original) => plan.counts.original += 1,
            Ok(Destination::Desktop) => plan.counts.desktop += 1,
            Ok(Destination::Unmap) => plan.counts.unmapped += 1,
            Ok(Destination::Existing) => plan.counts.existing += 1,
            Err(_) => plan.counts.unavailable += 1,
        }
        plan.items.push(item.clone());
        plan.previews.push(preview.map_err(|e| format!("{e:#}")));
    }
    Ok(plan)
}

/// 取消仅停止未开始的项。失败或需确认的副本保留，成功项逐次提交。
pub fn batch(
    paths: &Paths,
    base: &mut Base,
    plan: &Plan,
    stop: impl FnMut(usize) -> bool,
) -> Summary {
    run_confirmed(paths, base, plan, false, stop)
}

/// 副本另存授权只对当前明确选中的单项生效，批量和默认入口始终保留已有原件。
pub(crate) fn run_confirmed(
    paths: &Paths,
    base: &mut Base,
    plan: &Plan,
    confirmed: bool,
    mut stop: impl FnMut(usize) -> bool,
) -> Summary {
    let mut result = Summary::default();
    for (i, item) in plan.items.iter().enumerate() {
        if stop(i) {
            result.cancelled = plan.items.len() - i;
            break;
        }
        if !base.boxes.iter().any(|b| b.items.contains(item)) {
            result
                .failed
                .push(format!("{} 条目已变化，请重新预览", item.name));
            continue;
        }
        match one_with(
            paths,
            base,
            &item.id,
            plan.policy,
            confirmed && plan.items.len() == 1,
        ) {
            Ok(out) => {
                if out.destination == Destination::Existing {
                    result.skipped.push(item.name.clone());
                } else {
                    result.saved.push(out.path.clone());
                }
                result.outcomes.push((item.id.clone(), out));
            }
            Err(e) => result.failed.push(format!(
                "{}  {e:#}",
                store::item_path(paths, item).display()
            )),
        }
    }
    result
}

/// 删除或转移前同时复核未结束的文件操作，避免恢复时找不到原盒。
pub fn delete_box(paths: &Paths, base: &mut Base, id: &str, target: Option<&str>) -> Result<()> {
    let mut next = base.clone();
    next.remove_box(id, target)?;
    store::save_with_records(paths, base, &next, |tx| {
        ensure!(
            !tx.prepare("SELECT 1 FROM file_operations WHERE box_id=? AND phase NOT IN (5,7)")?
                .exists([id])?,
            "盒内有待核对的文件操作，暂不能删除"
        );
        Ok(())
    })?;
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
    #[serde(default)]
    directory: Option<PathBuf>,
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

fn publish(
    paths: &Paths,
    drag: &DragFile,
    log: &Path,
    op: &Operation,
    dir: &Path,
    root: Option<&Path>,
) -> Result<(PathBuf, File)> {
    if log.try_exists()? {
        let file = transfer::lock_link(paths, log)?;
        links::inspect_handle(&file, log, false)?;
        let receipt: Receipt = serde_json::from_reader(file)?;
        ensure!(
            backup::valid_link_name(&receipt.name),
            "还原记录中的文件名无效"
        );
        let previous = receipt.directory.as_deref().unwrap_or(&paths.desktop);
        ensure!(previous == dir, "上次发布目录已变化，请核对原目标");
        let path = paths.checked_path(&dir.join(&receipt.name))?;
        if receipt.source == drag.identity && receipt.hash == drag.hash && path.try_exists()? {
            // 桌面上另一个同名文件不能作为已经还原的凭据。
            if links::inspect(paths, &path, false)?.1 == receipt.destination {
                let (target, actual) = verify(paths, &path, drag)?;
                ensure!(actual == receipt.destination, "已还原文件发生变化");
                op.target(&path, actual)?;
                return Ok((path, target));
            }
        }
    }
    publish_copy(paths, drag, Some((log, op)), dir, root)
}

/// 在实际目标目录暂存并独占发布。从备份找回时不依赖主库和日志目录。
fn publish_copy(
    paths: &Paths,
    drag: &DragFile,
    log: Option<(&Path, &Operation)>,
    dir: &Path,
    root: Option<&Path>,
) -> Result<(PathBuf, File)> {
    let _pin = target::directory(paths, dir, root, false)?;
    let stage = tempfile::Builder::new()
        .prefix(".DeskCaddy-")
        .tempdir_in(dir)?;
    let temp = stage.path().join("restore.tmp");
    backup::copy_link(&drag.path, &temp)?;
    File::options().write(true).open(&temp)?.sync_all()?;
    let (_, destination) = verify(paths, &temp, drag)?;
    for n in 1..=u32::MAX {
        let name = target::numbered(&drag.item.name, n, false);
        let path = dir.join(&name);
        if fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        paths.check_path(&path)?;
        let receipt = Receipt {
            source: drag.identity,
            destination,
            hash: drag.hash.clone(),
            name,
            directory: Some(dir.to_owned()),
        };
        if let Some((log, op)) = log {
            op.target(&path, destination)?;
            let mut tmp = tempfile::NamedTempFile::new_in(log.parent().unwrap())?;
            tmp.write_all(&serde_json::to_vec(&receipt)?)?;
            tmp.as_file().sync_all()?;
            tmp.persist(log)?;
        }
        // 预览后仍可能有新文件出现，只在确实发生重名时重试，其他错误立即返回。
        let _check = target::directory(paths, dir, root, false)?;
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
    backup::recheck(paths, record)?;
    let source = transfer::lock_link(paths, &record.path)?;
    let (_, identity) = links::inspect_handle(&source, &record.path, false)?;
    ensure!(backup::digest(&source)? == record.sha256, "备份内容已变化");
    let snapshot = DragFile {
        operation: None,
        path: record.path.clone(),
        item: Item::new(&record.name),
        identity,
        hash: record.sha256.clone(),
        zone: transfer::zone_digest(&record.path)?,
    };
    let decision = target::backup_choice(paths, record)?;
    let dir = decision.path.parent().context("缺少备份还原目录")?;
    Ok(publish_copy(
        paths,
        &snapshot,
        None,
        dir,
        record.path.parent().and_then(Path::parent),
    )?
    .0)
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

/// 每项拥有独立日志。首次提交失败可复用同一份已发布且校验通过的目标文件。
pub fn one(paths: &Paths, base: &mut Base, id: &str) -> Result<PathBuf> {
    let result = one_with(paths, base, id, Policy::Original, false)?;
    ensure!(
        result.destination != Destination::Existing,
        "原件仍在，已保留盒内副本，请明确选择是否另存"
    );
    Ok(result.path)
}

/// 明确确认后才允许把已核验的复制项另存到个人桌面，永不移除外部原件。
pub fn one_with(
    paths: &Paths,
    base: &mut Base,
    id: &str,
    policy: Policy,
    confirm_copy: bool,
) -> Result<Outcome> {
    paths.check()?;
    base.validate()?;
    let item = base
        .boxes
        .iter()
        .flat_map(|b| &b.items)
        .find(|i| i.id == id)
        .context("条目已不在盒内")?
        .clone();
    let source = {
        let reader = crate::db::Database::reader(paths)?;
        Source::read(&reader, &item)?
    };
    let mut result = target::decide(paths, base, &item, &source, policy, confirm_copy)?;
    if result.destination == Destination::Existing {
        return Ok(result);
    }
    if item.target.is_some() {
        crate::vault::restore(paths, base, item, &source, &mut result)?;
        return Ok(result);
    }
    let drag = transfer::prepare_drag(paths, &item)?;
    source.verify(drag.identity, Some(&drag.hash))?;
    let journal = paths.checked_path(&paths.data.join("Journal").join("Restore"))?;
    fs::create_dir_all(&journal)?;
    let log = paths.checked_path(&journal.join(format!("{id}.json")))?;
    let op = Operation::begin(
        paths,
        OpKind::Restore,
        &item,
        None,
        &drag.path,
        Some(&result.path),
        drag.identity,
        Some(&drag.hash),
    )?;
    let dir = result.path.parent().context("缺少还原目录")?;
    let (actual, _guard) = publish(paths, &drag, &log, &op, dir, base.backup.as_deref())
        .inspect_err(|e| op.fail(e))?;
    result.renamed = actual != result.path;
    result.path = actual;
    op.set(Phase::Verified, None)?;
    checkpoint("restore-published");
    transfer::remove_stored(paths, base, &drag, &op)?;
    if let Err(err) = fs::remove_file(log) {
        eprintln!("已还原，清理还原日志失败：{err}");
    }
    Ok(result)
}
