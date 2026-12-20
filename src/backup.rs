//! 移入前备份。只复制和校验快捷方式，不移动、删除或执行来源。

use crate::links::{self, Action, GeneratedLink, Identity};
use crate::model::{self, Base};
use crate::session::{Paths, shell_path, within};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Storage::FileSystem::{
    CopyFileW, FILE_SHARE_READ, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::core::PCWSTR;

/// 只有明确选择跳过才允许上层继续；关闭、未知按钮或提示失败一律取消。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Decision {
    Retry,
    Skip,
    #[default]
    Cancel,
}

/// 上层必须区分已校验、副本缺失但用户主动跳过、取消三种结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    BackedUp(Record),
    Skipped,
    Cancelled,
}

/// 失败通知只含当前条目的上下文，不携带窗口或 COM 接口。
pub struct Failure<'a> {
    pub operation_id: &'a str,
    pub source: &'a Path,
    pub root: &'a Path,
    pub error: anyhow::Error,
}

/// 独立记录移入时的分类与来源。副本路径由实际记录目录派生，不信任 JSON 中的路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub operation_id: String,
    pub name: String,
    pub source: PathBuf,
    pub box_id: String,
    pub box_name: String,
    pub created_ms: u64,
    pub sha256: String,
    #[serde(skip)]
    pub path: PathBuf,
}

/// 每次移入只创建一个任务。生成的快捷方式由任务持有，重试不会重复生成。
pub struct Job<'a> {
    paths: &'a Paths,
    root: PathBuf,
    operation_id: String,
    source: PathBuf,
    generated: Option<GeneratedLink>,
    pub(crate) identity: Identity,
    /// 移入必须沿用本次识别的来源策略，尤其不能移动生成链接所指向的程序。
    pub(crate) action: Action,
    box_id: String,
    box_name: String,
}

impl<'a> Job<'a> {
    /// 先识别来源，无效来源不能通过“跳过备份”变成允许收纳的项目。
    pub fn new(paths: &'a Paths, base: &Base, box_id: &str, input: &Path) -> Result<Self> {
        let state = base.box_by_id(box_id).context("找不到目标收纳盒")?;
        let source = links::classify(paths, base, input)?;
        let (generated, identity) = if source.action == Action::CreateLink {
            let link = links::create_target_link(paths, &source)?;
            let (_, identity) = links::inspect(paths, link.path(), false)?;
            (Some(link), identity)
        } else {
            (None, source.identity)
        };
        Ok(Self {
            paths,
            root: base.backup.as_ref().unwrap_or(&paths.backup).clone(),
            operation_id: model::id(),
            source: source.path,
            action: source.action,
            generated,
            identity,
            box_id: state.id.clone(),
            box_name: state.name.clone(),
        })
    }

    /// 后续移入日志可复用本次操作 ID。
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    /// 生成的 .lnk 只在临时目录存活，来源记录保留用户选择的原始对象。
    pub(crate) fn original(&self) -> &Path {
        &self.source
    }

    /// 普通文件和文件夹只备份已生成的 .lnk，其他链接保留原始文件和启动参数。
    pub fn link_path(&self) -> &Path {
        self.generated
            .as_ref()
            .map(GeneratedLink::path)
            .unwrap_or(&self.source)
    }

    /// 文件线程只返回结果，所有决策都在发起任务的线程执行，跳过不产生全局状态。
    pub fn run(&self, mut decide: impl FnMut(&Failure<'_>) -> Decision) -> Outcome {
        loop {
            let result = std::thread::scope(|scope| -> Result<Record> {
                let worker = std::thread::Builder::new().spawn_scoped(scope, || self.attempt())?;
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("备份线程意外结束"))?
            });
            let error = match result {
                Ok(record) => return Outcome::BackedUp(record),
                Err(error) => error,
            };
            match decide(&Failure {
                operation_id: &self.operation_id,
                source: &self.source,
                root: &self.root,
                error,
            }) {
                Decision::Retry => continue,
                Decision::Skip => return Outcome::Skipped,
                Decision::Cancel => return Outcome::Cancelled,
            }
        }
    }

    /// 用 Windows 原样复制完整链接，目标已存在时拒绝覆盖。
    pub fn attempt(&self) -> Result<Record> {
        self.attempt_with(copy_link)
    }

    /// 先在目标卷独占目录中写入并校验，最后整体发布。中断时不会暴露半成品记录。
    fn attempt_with(&self, copy: impl FnOnce(&Path, &Path) -> Result<()>) -> Result<Record> {
        let root = validate_root(self.paths, &self.root)?;
        let final_dir = root.join(&self.operation_id);
        ensure!(!final_dir.try_exists()?, "该操作已有备份，不能覆盖");
        let link = self.link_path();
        let name = link
            .file_name()
            .and_then(|n| n.to_str())
            .context("快捷方式名称无法写入记录")?;
        // 校验到复制结束期间阻止写入和替换，避免同名替换被当成同一次移入。
        let file = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(link)?;
        let (_, identity) = links::inspect(self.paths, link, false)?;
        ensure!(identity == self.identity, "来源已被替换，请重新选择");
        let sha256 = digest(&file)?;
        let stage = tempfile::Builder::new()
            .prefix(".pending-")
            .tempdir_in(&root)?;
        let target = stage.path().join(name);
        copy(link, &target)?;
        let record = Record {
            operation_id: self.operation_id.clone(),
            name: name.to_owned(),
            source: self.source.clone(),
            box_id: self.box_id.clone(),
            box_name: self.box_name.clone(),
            created_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
            sha256,
            path: final_dir.join(name),
        };
        {
            let mut json = File::create_new(stage.path().join("record.json"))?;
            json.write_all(&serde_json::to_vec_pretty(&record)?)?;
            json.sync_all()?;
        }
        // 发布前走与日后扫描相同的读回流程，同时核验记录字段和副本内容。
        // 不允许仅凭临时目录里存在 record.json 就把备份标记成已完成。
        let mut verified = read_record(self.paths, stage.path(), &self.operation_id)?;
        verified.path = record.path.clone();
        ensure!(verified == record, "读回的备份记录与本次操作不符");
        publish(stage.path(), &final_dir).context("提交备份目录失败")?;
        let _ = stage.keep();
        Ok(record)
    }
}

/// 原样复制链接及其附加数据流，拒绝覆盖任何已存在的文件。
pub(crate) fn copy_link(source: &Path, target: &Path) -> Result<()> {
    let src = wide(source);
    let dst = wide(target);
    // 安全：两条已校验路径对应的宽字符缓冲区以零结尾，在复制期间保持有效。
    unsafe { CopyFileW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr()), true) }
        .context("复制快捷方式失败")
}

/// 同卷提交已校验的文件或目录，不允许替换既有目标。
pub(crate) fn publish(source: &Path, target: &Path) -> Result<()> {
    let src = wide(source);
    let dst = wide(target);
    // 安全：宽字符路径在调用期间保持有效，未设置覆盖或跨卷复制标志。
    unsafe {
        MoveFileExW(
            PCWSTR(src.as_ptr()),
            PCWSTR(dst.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }?;
    Ok(())
}

/// Windows 路径只在 API 边界转换，保持原始宽字符。
fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// 流式计算 SHA-256，避免把整份链接读入内存。
pub(crate) fn digest(mut file: impl io::Read) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// 双向检查目录重叠。自定义目录离线时交给用户决定，不擅自创建替代位置。
pub fn validate_root(paths: &Paths, root: &Path) -> Result<PathBuf> {
    let root = paths.checked_path(root)?;
    let is_default = root == paths.backup && root.starts_with(&paths.documents);
    for dir in [&paths.data, &paths.desktop, &paths.public_desktop] {
        let protected = paths.checked_path(dir)?;
        check_separate(&root, &protected)?;
    }
    // 首次使用正式文档目录时才创建默认子目录，隔离模式由 Paths 提供现成根。
    if is_default && !root.try_exists()? && paths.documents.is_dir() {
        fs::create_dir_all(&root)?;
    }
    ensure!(root.is_dir(), "备份目录不可用，请检查目录或重新连接备份盘");
    let actual = root.canonicalize()?;
    paths.check_path(&actual)?;
    for dir in [&paths.data, &paths.desktop, &paths.public_desktop] {
        if dir.try_exists()? {
            check_separate(&actual, &dir.canonicalize()?)?;
        }
    }
    Ok(actual)
}

fn check_separate(root: &Path, protected: &Path) -> Result<()> {
    let root = shell_path(root)?;
    let protected = shell_path(protected)?;
    ensure!(
        !within(&root, &protected) && !within(&protected, &root),
        "备份目录不能与收纳区或桌面重叠"
    );
    Ok(())
}

/// 只读取已发布的操作目录，其他普通文件和未提交的临时目录均不作为备份。
pub fn scan(paths: &Paths, root: &Path) -> Result<(Vec<Record>, Vec<PathBuf>)> {
    let root = validate_root(paths, root)?;
    let mut good = Vec::new();
    let mut damaged = Vec::new();
    for entry in fs::read_dir(root)? {
        let dir = entry?.path();
        let Some(id) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !uuid::Uuid::parse_str(id).is_ok_and(|v| v.to_string() == id) {
            continue;
        }
        match read_record(paths, &dir, id) {
            Ok(record) => good.push(record),
            Err(_) => damaged.push(dir),
        }
    }
    // 分类内优先显示最近的版本。同名、同时间的记录仍以操作 ID 区分。
    good.sort_by(|a, b| {
        a.box_name
            .cmp(&b.box_name)
            .then_with(|| b.created_ms.cmp(&a.created_ms))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.operation_id.cmp(&b.operation_id))
    });
    damaged.sort();
    Ok((good, damaged))
}

/// 恢复前从操作目录重读记录，不按 JSON 中的原始来源路径读取或复制。
pub(crate) fn recheck(paths: &Paths, record: &Record) -> Result<()> {
    let dir = record.path.parent().context("缺少操作目录")?;
    let root = validate_root(paths, dir.parent().context("缺少备份根目录")?)?;
    let id = &record.operation_id;
    ensure!(
        uuid::Uuid::parse_str(id)?.to_string() == *id && root.join(id) == dir,
        "备份目录与操作 ID 不匹配"
    );
    ensure!(
        read_record(paths, dir, id)? == *record,
        "预览后备份已变化，请重新扫描"
    );
    Ok(())
}

/// 记录只允许引用本目录内的单个快捷方式，绝不访问记录中的原始来源路径。
fn read_record(paths: &Paths, dir: &Path, id: &str) -> Result<Record> {
    let (json, _) = links::inspect(paths, &dir.join("record.json"), false)?;
    let mut record: Record = serde_json::from_reader(File::open(json)?)?;
    ensure!(record.operation_id == id, "备份操作 ID 不符");
    ensure!(valid_link_name(&record.name), "无效的备份文件名");
    let name = Path::new(&record.name);
    let (path, _) = links::inspect(paths, &dir.join(name), false)?;
    ensure!(
        digest(File::open(&path)?)? == record.sha256,
        "备份文件已损坏"
    );
    record.path = path;
    Ok(record)
}

/// 备份和移入日志均只接受单个链接名，拒绝路径分隔符、数据流和嵌入的零字符。
pub(crate) fn valid_link_name(value: &str) -> bool {
    let name = Path::new(value);
    name.file_name() == Some(name.as_os_str())
        && !value.contains([':', '\0'])
        && name
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("url"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p13_backup_decisions_and_retry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = Paths::sandbox(tmp.path())?;
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        let file = p.desktop.join("入口.url");
        fs::write(&file, b"one")?;
        let offline = p.documents.join("断开的盘").join("备份");
        base.backup = Some(offline.clone());
        // 缺失的自定义目录不自动重建，取消和跳过均保留原件。
        let first = Job::new(&p, &base, &id, &file)?;
        assert_eq!(first.run(|_| Decision::Cancel), Outcome::Cancelled);
        assert_eq!(first.run(|_| Decision::Skip), Outcome::Skipped);
        assert!(!offline.exists());
        assert_eq!(fs::read(&file)?, b"one");
        let next = Job::new(&p, &base, &id, &file)?;
        assert_ne!(next.operation_id(), first.operation_id());
        let mut retries = 0;
        let caller = std::thread::current().id();
        let result = next.run(|failure| {
            // 决策由调用线程处理，不能让文件线程弹窗。
            assert_eq!(caller, std::thread::current().id());
            assert_eq!(failure.operation_id, next.operation_id());
            retries += 1;
            assert_eq!(retries, 1);
            fs::create_dir_all(&offline).unwrap();
            Decision::Retry
        });
        let Outcome::BackedUp(record) = result else {
            panic!("重试未完成")
        };
        assert_eq!(retries, 1);
        assert_eq!(record.operation_id, next.operation_id());
        assert_eq!(record.source, file);
        assert_eq!(record.box_id, id);
        assert_eq!(record.box_name, base.boxes[0].name);
        assert_eq!(record.name, "入口.url");
        assert!(record.created_ms > 0);
        assert_eq!(record.sha256, format!("{:x}", Sha256::digest(b"one")));
        assert_eq!(scan(&p, &offline)?.0, vec![record]);
        assert_eq!(fs::read(file)?, b"one");
        Ok(())
    }

    #[test]
    fn p13_backup_interrupted_corrupt_and_collision() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = Paths::sandbox(tmp.path())?;
        let base = Base::default();
        let id = &base.boxes[0].id;
        let file = p.desktop.join("同名.LnK");
        fs::write(&file, b"first\0arguments")?;
        let job = Job::new(&p, &base, id, &file)?;
        // 复制中断和复制后损坏不能留下可见的已完成记录。
        assert!(
            job.attempt_with(|_, dst| {
                fs::write(dst, b"partial")?;
                anyhow::bail!("模拟写入中断")
            })
            .is_err()
        );
        assert!(
            job.attempt_with(|_, dst| Ok(fs::write(dst, b"wrong")?))
                .is_err()
        );
        assert!(fs::read_dir(&p.backup)?.next().is_none());
        assert_eq!(fs::read(&file)?, b"first\0arguments");
        let one = job.attempt()?;
        let copy = p.backup.join(&one.operation_id).join(&one.name);
        assert_eq!(fs::read(&copy)?, b"first\0arguments");
        fs::write(&file, b"second")?;
        assert!(job.attempt().is_err());
        let two = Job::new(&p, &base, id, &file)?.attempt()?;
        assert_ne!(one.operation_id, two.operation_id);
        assert_eq!(fs::read(&copy)?, b"first\0arguments");
        assert_eq!(scan(&p, &p.backup)?.0.len(), 2);
        fs::write(copy, b"changed")?;
        let (good, damaged) = scan(&p, &p.backup)?;
        assert_eq!(good, vec![two]);
        assert_eq!(damaged.len(), 1);
        assert_eq!(fs::read(file)?, b"second");
        Ok(())
    }

    #[test]
    fn p13_backup_retry_rejects_replacement_and_unpublished_record() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let base = Base::default();
        let file = paths.desktop.join("入口.url");
        fs::write(&file, b"original")?;
        let job = Job::new(&paths, &base, &base.boxes[0].id, &file)?;
        // 模拟重试前发生同名替换，不允许备份新文件并沿用旧操作身份。
        let old = paths.desktop.join("原件.url");
        fs::rename(&file, &old)?;
        fs::write(&file, b"replacement")?;
        assert!(job.attempt().is_err());
        assert_eq!(fs::read(&file)?, b"replacement");
        assert_eq!(fs::read(&old)?, b"original");
        // 模拟断电时已写出临时记录，但还未完成最后的目录改名。
        let pending = paths.backup.join(".pending-test");
        fs::create_dir(&pending)?;
        fs::write(pending.join("record.json"), b"{")?;
        let (good, damaged) = scan(&paths, &paths.backup)?;
        assert!(good.is_empty() && damaged.is_empty());
        Ok(())
    }

    #[test]
    fn p13_backup_overlap_and_generated_link() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = Paths::sandbox(tmp.path())?;
        let base = Base::default();
        let items = p.data.join("Items");
        fs::create_dir(&items)?;
        for invalid in [
            p.root(),
            &p.desktop,
            &p.public_desktop,
            &p.data,
            &items,
            tmp.path().parent().unwrap(),
        ] {
            assert!(validate_root(&p, invalid).is_err(), "{invalid:?}");
        }
        let exe = p.desktop.join("测试程序.exe");
        fs::write(&exe, b"fake program")?;
        let job = Job::new(&p, &base, &base.boxes[0].id, &exe)?;
        let record = job.attempt()?;
        let copy = p.backup.join(&record.operation_id).join(&record.name);
        assert_eq!(record.name, "测试程序.lnk");
        assert_eq!(fs::read(&copy)?, fs::read(job.link_path())?);
        drop(job);
        assert_eq!(crate::win::shell::link_target(&copy)?.canonicalize()?, exe);
        assert_eq!(fs::read(&exe)?, b"fake program");
        Ok(())
    }
}
