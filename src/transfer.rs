//! 快捷方式移入事务及启动恢复。

use crate::backup::{self, Decision, Failure, Job, Outcome};
use crate::db::items::{Evidence, Import};
use crate::db::operations::{Kind as OpKind, Operation, Phase as Step, checkpoint as crash};
use crate::links::{self, Action, Identity};
use crate::model::{Base, Item};
use crate::session::Paths;
use crate::store;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    FileDispositionInfo, SetFileInformationByHandle,
};

/// 每项单独返回已提交的条目及提示。提交后的源移除失败不能当作移入失败重试。
#[derive(Debug)]
pub struct Report {
    pub item_id: String,
    /// 仅当原件已由本应用移除时为真，拖放来源不能再执行删除。
    pub moved: bool,
    pub notice: Option<String>,
}

/// 只有明确完成或跳过备份后才可以提交实体。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Planned,
    BackedUp,
    Skipped,
    Published,
    Indexed,
    Removed,
}

/// 操作 ID 也用作条目 ID，唯一目标由 Items、操作 ID 和原名确定。
#[derive(Serialize, Deserialize)]
struct Journal {
    operation_id: String,
    box_id: String,
    name: String,
    source: PathBuf,
    identity: Identity,
    sha256: String,
    zone: Option<String>,
    moving: bool,
    phase: Phase,
    // 旧日志没有落点时继续追加。恢复时同样按格号插入。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot: Option<usize>,
}

impl Journal {
    /// 恢复时先核验 ID 与文件名，禁止直接用日志里的来源路径执行 I/O。
    fn item(&self) -> Item {
        Item {
            id: self.operation_id.clone(),
            name: self.name.clone(),
            slot: None,
            missing: false,
            target: None,
        }
    }

    /// 相邻临时文件写完并刷新后才替换日志，首次创建时不覆盖同 ID 的现场。
    fn record(&mut self, path: &Path, phase: Phase) -> Result<()> {
        self.phase = phase;
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("缺少日志目录")?)?;
        temp.write_all(&serde_json::to_vec(self)?)?;
        temp.as_file().sync_all()?;
        if phase == Phase::Planned {
            backup::publish(&temp.into_temp_path(), path)?;
        } else {
            temp.persist(path)?;
        }
        Ok(())
    }

    /// 使用同一只读句柄核对文件身份和内容，在调用方结束操作前禁止改写或换名。
    fn verify(&self, paths: &Paths, path: &Path, original: bool) -> Result<File> {
        let file = lock_link(paths, path)?;
        let (_, identity) = links::inspect_handle(&file, path, false)?;
        ensure!(!original || identity == self.identity, "来源已被替换");
        ensure!(backup::digest(&file)? == self.sha256, "快捷方式内容已变化");
        ensure!(zone_digest(path)? == self.zone, "快捷方式安全标记不符");
        Ok(file)
    }

    /// 临时目录位于目标卷、Items 之外。断电留下的半份文件不会被识别成孤立条目。
    fn publish(
        &self,
        paths: &Paths,
        copy_link: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        let _source = self.verify(paths, &self.source, true)?;
        let items = paths.checked_path(&paths.data.join("Items"))?;
        fs::create_dir_all(&items)?;
        let stage = tempfile::Builder::new()
            .prefix(".import-")
            .tempdir_in(&paths.data)?;
        let copy = stage.path().join(&self.name);
        copy_link(&self.source, &copy)?;
        File::options().write(true).open(&copy)?.sync_all()?;
        self.verify(paths, &copy, false)?;
        backup::publish(stage.path(), &items.join(&self.operation_id))?;
        let _ = stage.keep();
        Ok(())
    }

    /// 仅在索引与目标均已核实后执行。身份、主数据流和删除标记都使用同一独占句柄。
    fn remove_original(&self, paths: &Paths, base: &Base) -> Result<()> {
        let source = links::classify(paths, base, &self.source)?;
        ensure!(
            self.moving && source.action == Action::Move,
            "来源不再允许移动"
        );
        let file = File::options()
            .access_mode(GENERIC_READ.0 | DELETE.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .share_mode(0)
            .open(&self.source)?;
        let (_, identity) = links::inspect_handle(&file, &self.source, false)?;
        ensure!(identity == self.identity, "来源已被替换");
        ensure!(backup::digest(&file)? == self.sha256, "来源内容已变化");
        ensure!(
            zone_digest(&self.source)? == self.zone,
            "来源安全标记已变化"
        );
        delete_verified(file)
    }
}

/// 只接收已在同一独占句柄上复核过身份和内容的文件，禁止按路径二次打开删除。
fn delete_verified(file: File) -> Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // 安全：file 仍独占已复核的原件，结构类型及大小与 FileDispositionInfo 匹配。
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )?;
    }
    drop(file);
    Ok(())
}

/// 拖出前保存身份和内容摘要，不持有会阻止资源管理器移动文件的锁。
pub struct DragFile {
    pub(crate) operation: Option<Operation>,
    pub path: PathBuf,
    pub(crate) item: Item,
    pub(crate) identity: Identity,
    pub(crate) hash: String,
    pub(crate) zone: Option<String>,
}

pub fn prepare_drag(paths: &Paths, item: &Item) -> Result<DragFile> {
    ensure!(
        item.target.is_none()
            && backup::valid_link_name(&item.name)
            && uuid::Uuid::parse_str(&item.id)?.to_string() == item.id,
        "无效的拖出条目"
    );
    let path = paths.checked_path(&store::item_path(paths, item))?;
    let file = lock_link(paths, &path)?;
    let (_, identity) = links::inspect_handle(&file, &path, false)?;
    Ok(DragFile {
        operation: None,
        item: item.clone(),
        identity,
        hash: backup::digest(&file)?,
        zone: zone_digest(&path)?,
        path,
    })
}

impl DragFile {
    /// 调用 DoDragDrop 之前写意图。外部 Shell 不承诺返回目标路径，不据此猜测去向。
    pub(crate) fn begin_drag(&mut self, p: &Paths) -> Result<()> {
        self.operation = Some(Operation::begin(
            p,
            OpKind::Drag,
            &self.item,
            None,
            &self.path,
            None,
            self.identity,
            Some(&self.hash),
        )?);
        Ok(())
    }
}

/// OLE 松手后先复查原路径。返回需要提示用户的异常或复制说明。
pub fn finish_drag(
    paths: &Paths,
    base: &mut Base,
    mut drag: DragFile,
    ok: bool,
    effect: u32,
    performed: Option<u32>,
) -> Result<Option<String>> {
    use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE};
    if drag.operation.is_none() {
        drag.begin_drag(paths)?;
    }
    let op = drag.operation.as_ref().context("拖出日志缺失")?;
    let path = paths.checked_path(&store::item_path(paths, &drag.item))?;
    ensure!(path == drag.path, "拖出路径已变化");
    let exists = path.try_exists()?;
    base.validate()?;
    let state = base
        .boxes
        .iter_mut()
        .find(|b| b.items.contains(&drag.item))
        .context("拖出条目已变更，保留现场")?;
    let moving = ok && effect == DROPEFFECT_MOVE.0;
    let confirmed = performed == Some(DROPEFFECT_MOVE.0);
    // 优化移动由 Shell 移走实体，仅移除索引。取消或矛盾信号下保留索引供核对。
    // 系统文件夹也可能返回 NONE 并回写 MOVE，只有实体已经移走才认可此组合。
    let optimized = (moving && (confirmed || performed == Some(DROPEFFECT_NONE.0)))
        || (ok && effect == DROPEFFECT_NONE.0 && confirmed);
    if !exists && !optimized {
        op.set(Step::Review, Some("原件不在，Shell 效果不明确"))?;
        if let Some(item) = state.items.iter_mut().find(|i| i.id == drag.item.id) {
            item.missing = true;
        }
        return Ok(Some(
            "原文件已不在收纳区，拖出结果不明，已保留条目，请核对目标位置。".into(),
        ));
    }
    if exists {
        if !ok {
            op.set(Step::Cancelled, None)?;
            return Ok(None);
        }
        if effect == DROPEFFECT_COPY.0 && performed != Some(DROPEFFECT_MOVE.0) {
            op.set(Step::Completed, Some("Shell 复制，保留原件"))?;
            return Ok(Some("目标执行了复制，盒内原件已保留。".into()));
        }
        if !moving || !confirmed {
            op.set(Step::Review, Some("Shell 移除责任不明，已保留原件"))?;
            return Ok(Some(
                "移动结果未得到双方确认，已保留盒内原件，请核对目标位置。".into(),
            ));
        }
        return remove_stored(paths, base, &drag, op)
            .inspect_err(|e| op.fail(e))
            .map(|_| None);
    }
    let owner = state.id.clone();
    commit_removal(paths, base, &owner, &drag.item.id, None, op)?;
    Ok(None)
}

/// 还原和普通移动共用此入口。调用方已核实目标，移除前独占复核原实体。
pub(crate) fn remove_stored(
    paths: &Paths,
    base: &mut Base,
    drag: &DragFile,
    op: &Operation,
) -> Result<()> {
    let path = paths.checked_path(&store::item_path(paths, &drag.item))?;
    ensure!(path == drag.path, "来源路径已变化");
    let owner = base
        .boxes
        .iter()
        .find(|b| b.items.contains(&drag.item))
        .context("收纳条目已变化")?
        .id
        .clone();
    let file = File::options()
        .access_mode(GENERIC_READ.0 | DELETE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode(0)
        .open(&path)?;
    let (_, identity) = links::inspect_handle(&file, &path, false)?;
    ensure!(
        identity == drag.identity
            && backup::digest(&file)? == drag.hash
            && zone_digest(&path)? == drag.zone,
        "原件已被替换或改写，未移除，请核对两份文件"
    );
    commit_removal(paths, base, &owner, &drag.item.id, Some(file), op)
}

fn commit_removal(
    paths: &Paths,
    base: &mut Base,
    owner: &str,
    id: &str,
    file: Option<File>,
    op: &Operation,
) -> Result<()> {
    // 先提交索引，写入失败时普通移动的原件仍在；删除被拒时恢复旧版索引。
    let mut next = base.clone();
    next.remove_item(owner, id)?;
    store::save_with_records(paths, base, &next, |tx| op.mark(tx, Step::Indexed, None))?;
    crash("before-cleanup");
    if let Some(file) = file
        && let Err(err) = delete_verified(file)
    {
        store::save_change(paths, &next, base).context("原件保留，恢复索引失败，请核对收纳区")?;
        return Err(err.context("移除被拒，已恢复原条目"));
    }
    *base = next;
    crash("after-cleanup");
    op.finish()?;
    Ok(())
}

/// 打开前拒绝不可信路径，打开后由调用方按句柄核实真实路径及链接数。
pub(crate) fn lock_link(paths: &Paths, path: &Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(paths.checked_path(path)?)?)
}

/// 网络来源标记存放于独立的 NTFS 流。访问被拒时不能误判成没有标记。
pub(crate) fn zone_digest(path: &Path) -> Result<Option<String>> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    match File::open(stream) {
        Ok(file) => Ok(Some(backup::digest(file)?)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// 串行处理每个来源，逐项返回同序结果，单项失败不回滚其他已提交的条目。
pub fn import_batch(
    paths: &Paths,
    base: &mut Base,
    box_id: &str,
    inputs: &[PathBuf],
    allow_move: bool,
    allow_copy: bool,
    decide: impl FnMut(&Failure<'_>) -> Decision,
) -> Vec<Result<Report>> {
    import_batch_at(
        paths, base, box_id, inputs, allow_move, allow_copy, None, decide,
    )
}

/// 同批文件从松手格连续插入，取消或失败的文件不占格。
pub(crate) fn import_batch_at(
    paths: &Paths,
    base: &mut Base,
    box_id: &str,
    inputs: &[PathBuf],
    allow_move: bool,
    allow_copy: bool,
    mut slot: Option<usize>,
    mut decide: impl FnMut(&Failure<'_>) -> Decision,
) -> Vec<Result<Report>> {
    inputs
        .iter()
        .map(|input| {
            let result = execute(
                paths,
                base,
                box_id,
                input,
                Permissions {
                    origin: None,
                    allow_move,
                    allow_copy,
                    slot,
                },
                &mut decide,
                |_| Ok(()),
            );
            if result.is_ok() {
                slot = slot.map(|s| s + 1);
            }
            result
        })
        .collect()
}

/// 源仅允许复制时，个人桌面也保留原件。程序只处理新生成的链接。
pub fn import(
    paths: &Paths,
    base: &mut Base,
    box_id: &str,
    input: &Path,
    allow_move: bool,
    allow_copy: bool,
    decide: impl FnMut(&Failure<'_>) -> Decision,
) -> Result<Report> {
    execute(
        paths,
        base,
        box_id,
        input,
        Permissions {
            origin: None,
            slot: None,
            allow_move,
            allow_copy,
        },
        decide,
        |_| Ok(()),
    )
}

/// 迁移入口不接受移动授权，也不允许映射或生成程序链接。
pub(crate) fn copy_witchdrawer(
    paths: &Paths,
    base: &mut Base,
    owner: &str,
    entry: &crate::witchdrawer::Entry,
    slot: Option<usize>,
    decide: impl FnMut(&Failure<'_>) -> Decision,
) -> Result<Report> {
    ensure!(
        base.box_by_id(owner)
            .is_some_and(|b| b.kind == crate::model::Kind::Legacy)
            && links::is_shortcut(&entry.path)
            && backup::valid_link_name(&entry.name),
        "迁移仅支持快捷方式盒"
    );
    execute(
        paths,
        base,
        owner,
        &entry.path,
        Permissions {
            origin: Some(entry),
            slot,
            allow_move: false,
            allow_copy: true,
        },
        decide,
        |_| Ok(()),
    )
}

/// 同一次拖放的来源授权。复制和移动必须分别检查。
struct Permissions<'a> {
    origin: Option<&'a crate::witchdrawer::Entry>,
    slot: Option<usize>,
    allow_move: bool,
    allow_copy: bool,
}

/// 阶段回调只用于在测试中精确中断，正式流程按落盘顺序继续。
fn execute(
    paths: &Paths,
    base: &mut Base,
    box_id: &str,
    input: &Path,
    permissions: Permissions,
    decide: impl FnMut(&Failure<'_>) -> Decision,
    mut checkpoint: impl FnMut(Phase) -> Result<()>,
) -> Result<Report> {
    let state = base.box_by_id(box_id).context("目标盒不存在")?;
    let kind = state.kind;
    // 在备份、生成链接和移动原件之前检查容量，批量拖入每一项都重新核对。
    let slot = state.drop_slot(base.appearance.icon_dip, permissions.slot, false)?;
    store::before_import(paths, base)?;
    let external = paths.external_mapping(input);
    if external || kind != crate::model::Kind::Legacy {
        let managed = !external && kind == crate::model::Kind::Managed;
        return crate::vault::insert(
            paths,
            base,
            box_id,
            input,
            slot,
            managed,
            permissions.allow_move,
            permissions.allow_copy,
            decide,
        );
    }
    let job = Job::new(paths, base, box_id, input)?;
    let moving = job.action == Action::Move && permissions.allow_move;
    ensure!(
        moving || permissions.allow_copy,
        "来源未授权所需的移动或复制操作"
    );
    let source = job.link_path();
    let name = source
        .file_name()
        .and_then(|n| n.to_str())
        .context("链接名称无效")?;
    ensure!(backup::valid_link_name(name), "仅能移入快捷方式");
    // 迁移仅替换副本文件名，备份与原始路径保持一致。
    let name = permissions.origin.map_or(name, |entry| &entry.name);
    let file = lock_link(paths, source)?;
    ensure!(
        links::inspect_handle(&file, source, false)?.1 == job.identity,
        "来源已被替换"
    );
    let mut log = Journal {
        operation_id: job.operation_id().into(),
        box_id: box_id.into(),
        name: name.into(),
        source: source.into(),
        identity: job.identity,
        sha256: backup::digest(&file)?,
        zone: zone_digest(source)?,
        moving,
        phase: Phase::Planned,
        slot,
    };
    drop(file);
    let dir = paths.checked_path(&paths.data.join("Journal"))?;
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", log.operation_id));
    let item = log.item();
    let dst = store::item_path(paths, &item);
    let op = Operation::begin(
        paths,
        OpKind::Import,
        &item,
        Some(box_id),
        job.original(),
        Some(&dst),
        log.identity,
        Some(&log.sha256),
    )?;
    log.record(&path, Phase::Planned)?;
    checkpoint(log.phase)?;
    let mut saved_backup = None;
    let phase = match job.run(decide) {
        Outcome::BackedUp(record) => {
            ensure!(record.sha256 == log.sha256, "备份期间来源内容发生变化");
            saved_backup = Some(record.path);
            Phase::BackedUp
        }
        Outcome::Skipped => Phase::Skipped,
        Outcome::Cancelled => {
            op.set(Step::Cancelled, Some("用户取消备份"))?;
            fs::remove_file(path)?;
            bail!("已取消移入，原件保留");
        }
    };
    log.record(&path, phase)?;
    op.backup(saved_backup.as_deref())?;
    crash("backup");
    checkpoint(phase)?;
    if let Err(e) = log.publish(paths, |src, temp| {
        backup::copy_link(src, temp)?;
        op.target(&dst, links::inspect(paths, temp, false)?.1)
    }) {
        op.fail(&e);
        return Err(e);
    }
    log.record(&path, Phase::Published)?;
    crash("published");
    checkpoint(log.phase)?;

    // 保持已发布实体只读锁至源移除结束。索引写失败时内存仍为旧版。
    let _target = log.verify(paths, &store::item_path(paths, &item), false)?;
    op.set(Step::Verified, None)?;
    let stored = links::inspect_handle(&_target, &store::item_path(paths, &item), false)?.1;
    let mut next = base.clone();
    next.box_mut(box_id)
        .context("目标盒已不存在")?
        .insert_at(item.clone(), log.slot)?;
    // 在原件移除确认前只能记为复制。生成链接单独记录原始程序路径及实际保管名。
    let evidence = Evidence {
        item: &item,
        source: job.original(),
        action: if job.action == Action::CreateLink {
            Import::Generated
        } else {
            Import::Copy
        },
        identity: stored,
        directory: false,
        hash: Some(&log.sha256),
        backup: saved_backup.as_deref(),
    };
    store::save_with_records(paths, base, &next, |tx| {
        evidence.record(tx)?;
        // 与索引原子提交，重复导入时按稳定来源 ID 判断。
        if let Some(entry) = permissions.origin {
            entry.record(tx, &item.id)?;
        }
        op.mark(tx, Step::Indexed, None)
    })?;
    crash("indexed");
    *base = next;
    let mut report = Report {
        item_id: log.operation_id.clone(),
        moved: false,
        notice: job.action.notice().map(str::to_owned),
    };
    // 进入已提交状态后，后续失败一律携带条目 ID 和提示，避免调用方误重试。
    if let Err(err) = log.record(&path, Phase::Indexed) {
        report.notice = Some(format!("已收纳，日志更新失败，原件保留。{err}"));
        return Ok(report);
    }
    checkpoint(log.phase)?;
    if moving {
        match log.remove_original(paths, base) {
            Ok(()) => {
                report.moved = true;
                if let Err(error) = crate::db::delta::write(paths, |tx| {
                    tx.execute(
                        "UPDATE items SET import_action=? WHERE id=?",
                        rusqlite::params![Import::Removed as i32, item.id],
                    )?;
                    Ok(())
                }) {
                    report.notice = Some(format!("原件已移除，动作待核对。{error:#}"));
                    return Ok(report);
                }
                if let Err(err) = log.record(&path, Phase::Removed) {
                    report.notice = Some(format!("已移入，完成日志更新失败。{err}"));
                    return Ok(report);
                }
                crash("removed");
                checkpoint(log.phase)?;
            }
            Err(err) => report.notice = Some(format!("已收纳，未移除原件，请核对两份文件。{err}")),
        }
    } else if report.notice.is_none() {
        report.notice = Some("来源仅允许复制，原件保留。".into());
    }
    if let Err(err) = op.set(Step::Completed, report.notice.as_deref()) {
        report.notice = Some(format!("已收纳，日志待核对。{err:#}"));
        return Ok(report);
    }
    if let Err(err) = fs::remove_file(path) {
        report.notice = Some(format!(
            "{}已收纳，日志清理失败。{err}",
            report.notice.unwrap_or_default()
        ));
    }
    Ok(report)
}

/// 在孤立项扫描之前核对日志。恢复不执行任何源删除，校验失败时保留日志与所有文件。
pub(crate) fn recover(paths: &Paths, base: &mut Base) -> Result<Vec<String>> {
    let dir = paths.checked_path(&paths.data.join("Journal"))?;
    let mut warnings = Vec::new();
    if !dir.try_exists()? {
        return Ok(warnings);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        if let Err(err) = recover_one(paths, base, &path, &mut warnings) {
            warnings.push(format!(
                "移入日志 {} 未能核实，已保留现场。{err:#}",
                path.display()
            ));
        }
    }
    Ok(warnings)
}

/// 根据实际文件和已保存索引判断提交情况，允许日志落后一步。先保存补齐的索引再清理日志。
fn recover_one(
    paths: &Paths,
    base: &mut Base,
    path: &Path,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let (actual, _) = links::inspect(paths, path, false)?;
    let log: Journal = serde_json::from_reader(File::open(actual)?)?;
    let id = &log.operation_id;
    ensure!(
        uuid::Uuid::parse_str(id)?.to_string() == *id
            && path.file_stem() == Some(std::ffi::OsStr::new(id))
            && backup::valid_link_name(&log.name),
        "日志目标无效"
    );
    let item = log.item();
    let target = paths.checked_path(&store::item_path(paths, &item))?;
    let indexed = base
        .boxes
        .iter()
        .flat_map(|b| &b.items)
        .find(|it| it.id == *id);
    if !target.try_exists()? {
        ensure!(
            indexed.is_none()
                && matches!(log.phase, Phase::Planned | Phase::BackedUp | Phase::Skipped),
            "收纳文件缺失，请检查原件与备份"
        );
        warnings.push(format!("{} 的移入未完成，请检查原件。", log.name));
    } else {
        ensure!(log.phase != Phase::Planned, "缺少备份决策");
        let _file = log.verify(paths, &target, false)?;
        // 新旧日志共享操作 ID。新日志已记录暂存身份时，即便内容相同也不能接收被替换的副本。
        let identity = links::inspect_handle(&_file, &target, false)?.1;
        crate::db::operations::verify_import(paths, id, &target, identity, &log.sha256)?;
        if let Some(existing) = indexed {
            ensure!(existing.name == log.name, "索引中的文件名不符");
        } else {
            let mut next = base.clone();
            if let Some(state) = next.box_mut(&log.box_id) {
                state.insert_at(item, log.slot)?;
            } else {
                // 首次保存前中断时连盒 ID 都可能尚未落盘，归入待找回，避免重复提示。
                store::add_orphans(&mut next, vec![item]);
            }
            store::save_with_records(paths, base, &next, |tx| {
                crate::db::operations::recover_link(tx, id, identity, &log.sha256)
            })?;
            *base = next;
        }
        // 只检查受信任的个人桌面直接子项，不按日志记录的任意路径访问来源。
        if log.moving
            && paths
                .checked_path(&paths.desktop.join(&log.name))?
                .try_exists()?
        {
            warnings.push(format!("{} 已收纳，桌面与盒内两份文件均已保留。", log.name));
        }
    }
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: Permissions<'static> = Permissions {
        origin: None,
        slot: None,
        allow_move: true,
        allow_copy: true,
    };

    // 发布后内容被改写时，普通孤立项检查也不能绕过日志校验。
    #[test]
    fn p14_recover_unverified_target_stays_pending() -> Result<()> {
        let root = tempfile::tempdir()?;
        let p = Paths::sandbox(root.path())?;
        let mut b = Base::default();
        let id = b.boxes[0].id.clone();
        store::save(&p, &b)?;
        let source = p.desktop.join("未核实.url");
        fs::write(&source, b"original")?;
        let result = execute(
            &p,
            &mut b,
            &id,
            &source,
            BOTH,
            |_| Decision::Cancel,
            |phase| {
                ensure!(phase != Phase::Published, "暂停提交");
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "暂停提交");
        let target = fs::read_dir(p.data.join("Items"))?
            .next()
            .unwrap()?
            .path()
            .join("未核实.url");
        fs::write(&target, b"changed")?;
        for _ in 0..2 {
            let loaded = store::load(&p)?;
            assert!(!loaded.warnings.is_empty());
            assert!(loaded.base.boxes.iter().all(|state| state.items.is_empty()));
            assert_eq!(fs::read(&source)?, b"original");
            assert_eq!(fs::read(&target)?, b"changed");
        }
        Ok(())
    }

    // 覆盖同名同内容替换、同一身份改写和移除时被占用三种情况。
    #[test]
    fn p14_recover_keep_changed_or_locked_source() -> Result<()> {
        for scenario in 0..3 {
            let root = tempfile::tempdir()?;
            let p = Paths::sandbox(root.path())?;
            let source = p.desktop.join("同名.url");
            fs::write(&source, b"original")?;
            let mut b = Base::default();
            let id = b.boxes[0].id.clone();
            let mut lock = None;
            let report = execute(
                &p,
                &mut b,
                &id,
                &source,
                BOTH,
                |_| Decision::Cancel,
                |phase| {
                    if phase == Phase::Indexed {
                        match scenario {
                            0 => {
                                fs::rename(&source, p.desktop.join("原件.url"))?;
                                fs::write(&source, b"original")?;
                            }
                            1 => fs::write(&source, b"modified")?,
                            _ => {
                                lock = Some(File::options().read(true).share_mode(0).open(&source)?)
                            }
                        }
                    }
                    Ok(())
                },
            )?;
            drop(lock);
            assert!(report.notice.unwrap().contains("两份"));
            assert_eq!(
                fs::read(&source)?,
                if scenario == 1 {
                    b"modified"
                } else {
                    b"original"
                }
            );
            let saved = store::load(&p)?.base;
            assert_eq!(saved.boxes[0].items.len(), 1);
            assert_eq!(
                fs::read(store::item_path(&p, &saved.boxes[0].items[0]))?,
                b"original"
            );
        }
        Ok(())
    }

    // 在目标卷只写入部分数据后模拟 ERROR_DISK_FULL。随后验证同名目标不能被覆盖。
    #[test]
    fn p14_recover_disk_full_and_collision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let p = Paths::sandbox(root.path())?;
        let mut b = Base::default();
        let id = b.boxes[0].id.clone();
        let source = p.desktop.join("磁盘.url");
        fs::write(&source, b"complete")?;
        let stopped = execute(
            &p,
            &mut b,
            &id,
            &source,
            BOTH,
            |_| Decision::Cancel,
            |phase| {
                ensure!(phase != Phase::BackedUp, "暂停复制");
                Ok(())
            },
        );
        assert_eq!(stopped.unwrap_err().to_string(), "暂停复制");
        let journal = fs::read_dir(p.data.join("Journal"))?
            .next()
            .unwrap()?
            .path();
        let log: Journal = serde_json::from_reader(File::open(&journal)?)?;
        let err = log
            .publish(&p, |_, target| {
                fs::write(target, b"part")?;
                Err(std::io::Error::from_raw_os_error(112).into())
            })
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(112)
        );
        assert_eq!(fs::read_dir(p.data.join("Items"))?.count(), 0);
        assert!(store::load(&p)?.base.boxes[0].items.is_empty());
        let target = store::item_path(&p, &log.item());
        fs::create_dir(target.parent().unwrap())?;
        fs::write(&target, b"existing")?;
        assert!(log.publish(&p, backup::copy_link).is_err());
        assert_eq!(fs::read(target)?, b"existing");
        assert_eq!(fs::read(source)?, b"complete");
        Ok(())
    }

    // 无法备份时取消，不应有收纳实体、待恢复日志或内存变更。
    #[test]
    fn p14_recover_cancel() -> Result<()> {
        let root = tempfile::tempdir()?;
        let p = Paths::sandbox(root.path())?;
        let mut b = Base {
            backup: Some(p.documents.join("离线")),
            ..Base::default()
        };
        let id = b.boxes[0].id.clone();
        let source = p.desktop.join("取消.url");
        fs::write(&source, b"keep")?;
        let err = import(&p, &mut b, &id, &source, true, true, |_| Decision::Cancel).unwrap_err();
        assert!(err.to_string().contains("取消"));
        assert!(b.boxes[0].items.is_empty());
        assert!(!p.data.join("Items").exists());
        assert_eq!(fs::read_dir(p.data.join("Journal"))?.count(), 0);
        assert_eq!(fs::read(&source)?, b"keep");
        Ok(())
    }

    // 每次中断后丢弃内存状态，仅从持久化文件重建索引。
    #[test]
    fn p14_recover_twice_at_each_boundary() -> Result<()> {
        for stop in [
            Phase::BackedUp,
            Phase::Published,
            Phase::Indexed,
            Phase::Removed,
        ] {
            let root = tempfile::tempdir()?;
            let p = Paths::sandbox(root.path())?;
            let mut b = Base::default();
            let id = b.boxes[0].id.clone();
            store::save(&p, &b)?;
            let source = p.desktop.join("中断.url");
            fs::write(&source, b"complete")?;
            let result = execute(
                &p,
                &mut b,
                &id,
                &source,
                BOTH,
                |_| Decision::Cancel,
                |phase| {
                    ensure!(phase != stop, "模拟中断");
                    Ok(())
                },
            );
            assert_eq!(result.unwrap_err().to_string(), "模拟中断");
            assert_eq!(source.exists(), stop != Phase::Removed);
            for startup in 0..2 {
                let loaded = store::load(&p)?;
                let items = &loaded.base.box_by_id(&id).unwrap().items;
                assert_eq!(loaded.base.boxes.len(), 1);
                assert_eq!(items.len(), usize::from(stop != Phase::BackedUp));
                if let Some(item) = items.first() {
                    assert_eq!(fs::read(store::item_path(&p, item))?, b"complete");
                }
                if stop != Phase::Removed {
                    assert_eq!(fs::read(&source)?, b"complete");
                }
                if startup == 0 && matches!(stop, Phase::Published | Phase::Indexed) {
                    assert!(loaded.warnings.iter().any(|s| s.contains("两份")));
                }
            }
        }
        Ok(())
    }
}
