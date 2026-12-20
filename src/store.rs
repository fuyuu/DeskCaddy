//! SQLite 常驻状态入口。旧 JSON 仅供首次迁移和只读诊断，启动后沿用实体与日志核对。
pub use crate::db::backups::{
    RecoveryPlan, recovery_plan, restore_snapshot, snapshot, take_warning,
};
use crate::model::{Base, BoxState, Item, RECOVERY_BOX_NAME};
use crate::{db, session::Paths};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

/// 最后支持的旧 JSON 版本。
pub const SCHEMA: u32 = 2;
const ITEMS_DIR: &str = "Items";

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
    save_change(paths, base, base)?;
    notify();
    Ok(())
}

/// 文件队列以操作前模型核对实体集合。成功提交后才能推进界面回滚基线。
pub(crate) fn save_change(paths: &Paths, before: &Base, base: &Base) -> Result<()> {
    save_with_records(paths, before, base, |_| Ok(()))
}

/// 索引和对应的来源、备份或操作进度在同一次提交中生效。
pub(crate) fn save_with_records(
    paths: &Paths,
    before: &Base,
    base: &Base,
    extra: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<()>,
) -> Result<()> {
    base.validate().context("配置校验失败")?;
    if let Some(backup) = &base.backup {
        paths.check_path(backup).context("备份目录越界")?;
    }
    let _guard = paths.writer.lock().unwrap_or_else(|e| e.into_inner());
    let changed = db::delta::save(paths, before, base, extra)?;
    remember(paths, base);
    // 主事务提交后快照失败只能提示，不能把已成功的文件操作报告成失败。
    if changed {
        db::backups::automatic(paths, base, "daily");
    }
    Ok(())
}

pub(crate) fn remember(p: &Paths, b: &Base) {
    *p.committed.lock().unwrap_or_else(|e| e.into_inner()) = Some(b.clone());
}

pub(crate) fn committed(p: &Paths) -> Option<Base> {
    p.committed
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 直接通过文件接口首次导入时，必须在创建日志、备份或实体前建立初始索引。
pub(crate) fn before_import(p: &Paths, b: &Base) -> Result<()> {
    if !p.database()?.try_exists()? {
        save(p, b)?;
    }
    Ok(())
}

pub fn load(paths: &Paths) -> Result<LoadResult> {
    let (mut base, mut warnings) = {
        let _guard = paths.writer.lock().unwrap_or_else(|e| e.into_inner());
        let (mut db, warnings) = match db::migration::prepare(paths, None, |_| Ok(())) {
            Ok(v) => v,
            Err(err) => {
                // 只读保护只适用于尚未切换的旧文件；已有库有问题时绝不加载陈旧 JSON。
                if !paths.database()?.try_exists()? && !paths.data.join("Migration").try_exists()? {
                    let primary = paths.checked_path(&paths.data.join("state.json"))?;
                    let backup = paths.checked_path(&paths.data.join("state.json.bak"))?;
                    if primary.is_file() || backup.is_file() {
                        let value = fs::read(primary)
                            .ok()
                            .and_then(|v| serde_json::from_slice::<serde_json::Value>(&v).ok());
                        let future = value
                            .as_ref()
                            .and_then(|v| v["schema"].as_u64())
                            .is_some_and(|n| n > SCHEMA as u64);
                        return Ok(LoadResult {
                            base: Base::default(),
                            read_only: true,
                            damaged: !future,
                            warnings: vec![format!("旧数据需要核对：{err:#}")],
                        });
                    }
                }
                return Err(err.context("主库未通过验证，保留现场，请从一致快照恢复"));
            }
        };
        let base = db.load_base()?;
        if let Some(root) = &base.backup {
            paths.check_path(root)?;
        }
        remember(paths, &base);
        (base, warnings)
    };
    // 释放写入锁后再恢复；原有恢复流程可能需要再次提交索引。
    warnings.extend(crate::transfer::recover(paths, &mut base)?);
    crate::vault::recover(paths, &mut base, &mut warnings)?;
    db::operations::recover(paths, &mut base, &mut warnings)?;
    let before = base.clone();
    reconcile_items(paths, &mut base);
    if before != base {
        save_change(paths, &before, &base)?;
    }
    if let Some(message) = take_warning(paths) {
        warnings.push(message);
    }
    Ok(LoadResult {
        base,
        read_only: false,
        damaged: false,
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
