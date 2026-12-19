//! 配置保存与异常恢复。
//!
//! 落盘内容只有版本号与常驻数据（[`Base`]），会话与临时视图永远不写进磁盘。
//! 写入走单写入队列：同目录临时文件写完并刷新，再原子替换主文件，
//! 替换前把上一版留成备份，替换失败时旧版原样保留。
//! 启动时核对磁盘与索引：索引里有而磁盘上没有的条目标记异常，
//! 磁盘上有而索引没有的条目归入可见的“待找回”盒。

use crate::model::{Base, BoxState, Item, RECOVERY_BOX_NAME};
use crate::session::Paths;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 当前配置格式版本。
pub const SCHEMA: u32 = 2;

/// 主配置文件名。
const STATE_FILE: &str = "state.json";
/// 上一版备份文件名。
const BACKUP_FILE: &str = "state.json.bak";
/// 主文件临时文件名，与主文件同目录，保证替换不跨卷。
const TEMP_FILE: &str = "state.json.tmp";
/// 备份临时文件名。
const BACKUP_TEMP_FILE: &str = "state.json.bak.tmp";
/// 条目实体目录名。
const ITEMS_DIR: &str = "Items";

/// 单写入队列：配置提交串行处理，避免两次提交互相覆盖。
static QUEUE: Mutex<()> = Mutex::new(());

/// 落盘的文件结构：版本号加常驻数据。
#[derive(Serialize, Deserialize)]
struct StateFile {
    /// 格式版本，高于本程序支持值时只读打开。
    schema: u32,
    /// 常驻数据；旧文件缺失该字段时按默认值补齐。
    #[serde(default)]
    base: Base,
}

/// 读取配置的结果。
pub struct LoadResult {
    /// 常驻数据。
    pub base: Base,
    /// 只读打开：配置版本比本程序新，或主文件与备份都不可用。
    pub read_only: bool,
    /// 主文件与备份都不可用，需要向用户显示恢复选项。
    pub damaged: bool,
    /// 中断移入及两份并存等需要用户核对的情况。
    pub warnings: Vec<String>,
}

/// 条目实体在磁盘上的路径：`Items/<条目ID>/<原名>`。
pub fn item_path(paths: &Paths, item: &Item) -> PathBuf {
    match &item.target {
        Some(crate::model::Target::Path(path)) => path.clone(),
        Some(crate::model::Target::Stored { .. }) => paths
            .data
            .join("Vault")
            .join(&item.id)
            .join("content")
            .join(&item.name),
        None => paths.data.join(ITEMS_DIR).join(&item.id).join(&item.name),
    }
}

/// 保存常驻配置。
pub fn save(paths: &Paths, base: &Base) -> Result<()> {
    save_with(paths, base, || {})
}

/// 保存常驻配置，提交成功后调用 `notify` 通知界面。
///
/// 窗口拖动结束、折叠定态、设置确认时各提交一次，不逐帧写入。
pub fn save_with(paths: &Paths, base: &Base, notify: impl FnOnce()) -> Result<()> {
    // 非法 ID、重复引用在落盘前拦下。
    base.validate().context("配置校验失败")?;
    if let Some(backup) = &base.backup {
        // 用户选择的备份目录不允许越出隔离根。
        paths.check_path(backup).context("备份目录越界")?;
    }

    // 单写入队列：同一进程内的提交串行执行。
    let _guard = QUEUE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let state = paths.data.join(STATE_FILE);
    let backup = paths.data.join(BACKUP_FILE);
    let existing = read_existing(&state)?;

    // 判定现场是否允许覆盖，并决定要不要保留上一版。
    let previous = match existing {
        Some(bytes) => match parse(&bytes) {
            Some(file) if (1..=SCHEMA).contains(&file.schema) => Some(bytes),
            Some(file) if file.schema > SCHEMA => {
                // 未知新版本只读打开，绝不覆盖。
                bail!(
                    "配置版本 {} 高于本程序支持的 {SCHEMA}，只读打开",
                    file.schema
                );
            }
            // 主文件损坏或版本过旧：备份可用才继续，损坏内容不写进备份。
            _ => {
                if !usable(&backup) {
                    bail!("主配置与备份都不可用，保留现场");
                }
                None
            }
        },
        None => {
            // 主文件不存在：备份损坏时同样保留现场；两者都没有就是首次启动。
            if backup.exists() && !usable(&backup) {
                bail!("备份配置不可用，保留现场");
            }
            None
        }
    };

    let encoded = encode(base)?;
    let temp = paths.data.join(TEMP_FILE);
    let backup_temp = paths.data.join(BACKUP_TEMP_FILE);
    let result = (|| -> Result<()> {
        // 先把新内容写完并刷新，再动任何正式文件。
        write_file(&temp, &encoded)?;
        if let Some(bytes) = &previous {
            // 上一版先落成备份，替换失败时它仍然可用。
            write_file(&backup_temp, bytes)?;
            replace(&backup_temp, &backup)?;
        }
        replace(&temp, &state)?;
        Ok(())
    })();
    if result.is_err() {
        // 失败时清掉临时文件，不能留下半截内容。
        let _ = fs::remove_file(&temp);
        let _ = fs::remove_file(&backup_temp);
    }
    result?;
    notify();
    Ok(())
}

/// 读取常驻配置并核对磁盘实体。
pub fn load(paths: &Paths) -> Result<LoadResult> {
    let state = paths.data.join(STATE_FILE);
    let backup = paths.data.join(BACKUP_FILE);

    let mut base = Base::default();
    let mut read_only = false;
    let mut damaged = false;
    let mut warnings = Vec::new();

    match read_existing(&state)? {
        Some(bytes) => match parse(&bytes) {
            Some(file) if (1..=SCHEMA).contains(&file.schema) => base = file.base,
            Some(file) if file.schema > SCHEMA => {
                // 未知新版本：只读打开，不核对实体，也不碰任何文件。
                return Ok(LoadResult {
                    base: file.base,
                    read_only: true,
                    damaged: false,
                    warnings,
                });
            }
            // 主文件损坏或版本过旧：先读备份。
            _ => match read_existing(&backup)? {
                Some(bytes) => match parse(&bytes) {
                    Some(file) if (1..=SCHEMA).contains(&file.schema) => base = file.base,
                    _ => damaged = true,
                },
                None => damaged = true,
            },
        },
        None => {
            // 主文件缺失时尝试备份，两者都不存在则沿用首次启动的默认值。
            if let Some(bytes) = read_existing(&backup)? {
                match parse(&bytes) {
                    Some(file) if (1..=SCHEMA).contains(&file.schema) => base = file.base,
                    _ => damaged = true,
                }
            }
        }
    }

    if damaged {
        // 二者均坏：保留现场，等待用户选择恢复方式。
        read_only = true;
    } else {
        // 先按持久日志恢复原分类，再把剩余未知实体放入待找回盒。
        warnings = crate::transfer::recover(paths, &mut base)?;
        crate::vault::recover(paths, &mut base, &mut warnings)?;
        reconcile_items(paths, &mut base);
    }
    Ok(LoadResult {
        base,
        read_only,
        damaged,
        warnings,
    })
}

/// 启动核对磁盘与索引。
///
/// 索引里有而磁盘上没有的条目标记 `missing`；
/// 磁盘上有而索引没有的条目归入可见的“待找回”盒。
fn reconcile_items(paths: &Paths, base: &mut Base) {
    for state in &mut base.boxes {
        for item in &mut state.items {
            item.missing = !paths
                .read_target(&item_path(paths, item))
                .is_ok_and(|p| p.exists());
        }
    }

    let known: BTreeSet<String> = base
        .boxes
        .iter()
        .flat_map(|state| state.items.iter().map(|item| item.id.clone()))
        .collect();
    let items_dir = paths.data.join(ITEMS_DIR);
    if paths.check_path(&items_dir).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(&items_dir) else {
        return;
    };
    let mut orphans: Vec<Item> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if paths.check_path(&dir).is_err() || !dir.is_dir() {
            continue;
        }
        let Some(dir_id) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if known.contains(dir_id) {
            continue;
        }
        // 仍有日志意味着恢复尚未完成，不能把校验失败的文件当作普通孤立项收纳。
        let journal = paths.data.join("Journal").join(format!("{dir_id}.json"));
        if journal.try_exists().unwrap_or(true) {
            continue;
        }
        // 目录名就是原条目 ID；只恢复排序后的第一个实体，保持 ID 唯一。
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = files
            .flatten()
            .filter(|file| crate::links::inspect(paths, &file.path(), false).is_ok())
            .filter_map(|file| file.file_name().to_str().map(|name| name.to_string()))
            .filter(|name| crate::backup::valid_link_name(name))
            .collect();
        names.sort();
        if let Some(name) = names.first() {
            orphans.push(Item {
                id: dir_id.to_string(),
                name: name.clone(),
                slot: None,
                missing: false,
                target: None,
            });
        }
    }
    add_orphans(base, orphans);
}

/// 日志中的目标盒丢失时与普通孤立项共用一个待找回盒。
pub(crate) fn add_orphans(base: &mut Base, orphans: Vec<Item>) {
    if orphans.is_empty() {
        return;
    }
    match base
        .boxes
        .iter_mut()
        .find(|state| state.name == RECOVERY_BOX_NAME)
    {
        Some(state) => state.items.extend(orphans),
        None => {
            let mut state = BoxState::new(RECOVERY_BOX_NAME);
            state.items = orphans;
            base.boxes.push(state);
        }
    }
}

/// 读文件；不存在返回 `None`，被占用等错误直接失败，交给调用方保留旧版。
fn read_existing(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("读取配置失败：{}", path.display())),
    }
}

/// 解析配置内容，损坏时返回 `None`。
fn parse(bytes: &[u8]) -> Option<StateFile> {
    serde_json::from_slice(bytes).ok()
}

/// 备份是否可用：能解析且版本与本程序一致。
fn usable(path: &Path) -> bool {
    match fs::read(path) {
        Ok(bytes) => matches!(parse(&bytes), Some(file) if (1..=SCHEMA).contains(&file.schema)),
        Err(_) => false,
    }
}

/// 序列化常驻数据。
fn encode(base: &Base) -> Result<Vec<u8>> {
    let file = StateFile {
        schema: SCHEMA,
        base: base.clone(),
    };
    serde_json::to_vec_pretty(&file).context("序列化配置失败")
}

/// 写文件并刷新到磁盘，保证替换前内容已经完整落盘。
fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file =
        fs::File::create(path).with_context(|| format!("创建临时文件失败：{}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("写入临时文件失败：{}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("刷新临时文件失败：{}", path.display()))?;
    Ok(())
}

/// 原子替换目标文件。Windows 上 `rename` 走 MoveFileExW 的替换语义。
fn replace(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).with_context(|| format!("替换 {} 失败", to.display()))
}
