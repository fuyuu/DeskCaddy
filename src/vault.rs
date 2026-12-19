//! 普通盒保管实体，映射盒仅保留原路径。文件事务均在现有串行写入线程中执行。
use crate::{
    backup::{self, Decision, Failure},
    links,
    model::{Base, Item, Target},
    session::{Paths, shell_path, within},
    store,
    transfer::Report,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// 不跟随目录联接；副本使用独占创建，逐文件核对内容。
fn copy_tree(p: &Paths, src: &Path, dst: &Path) -> Result<()> {
    let src = p.checked_path(src)?;
    let dir = src.is_dir();
    links::inspect(p, &src, dir)?;
    if dir {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let e = entry?;
            copy_tree(p, &e.path(), &dst.join(e.file_name()))?;
        }
    } else {
        backup::copy_link(&src, dst)?;
        ensure!(
            backup::digest(fs::File::open(&src)?)? == backup::digest(fs::File::open(dst)?)?,
            "副本校验失败"
        );
    }
    Ok(())
}

/// 在独占目录备份整个对象，再写索引、复核身份并同卷改名，绝不跨卷复制后删除。
pub(crate) fn insert(
    p: &Paths,
    b: &mut Base,
    id: &str,
    input: &Path,
    slot: Option<usize>,
    managed: bool,
    mut decide: impl FnMut(&Failure<'_>) -> Decision,
) -> Result<Report> {
    // 外部目标始终只保存路径，不进入普通盒的备份和移动事务。
    if p.external_mapping(input) {
        ensure!(!managed, "预览不能移动外部原件");
        let (path, _) = links::inspect_target(p, input)?;
        let mut item = Item::new(
            path.file_name()
                .and_then(|s| s.to_str())
                .context("目标名称无效")?,
        );
        let item_id = item.id.clone();
        item.target = Some(Target::Path(path));
        let mut next = b.clone();
        next.box_mut(id)
            .context("盒子不存在")?
            .insert_at(item, slot)?;
        store::save(p, &next)?;
        *b = next;
        return Ok(Report {
            item_id,
            moved: false,
            notice: None,
        });
    }
    let src = links::classify(p, b, input)?;
    let mut it = Item::new(
        src.path
            .file_name()
            .and_then(|n| n.to_str())
            .context("目标名称无效")?,
    );
    let original = &src.path;
    let key = it.id.clone();
    let mut notice = None;
    it.target = Some(if managed {
        Target::Stored {
            origin: original.clone(),
            identity: src.identity,
        }
    } else {
        Target::Path(original.clone())
    });
    let dst = store::item_path(p, &it);
    let mut next = b.clone();
    next.box_mut(id)
        .context("找不到盒子")?
        .insert_at(it.clone(), slot)?;
    next.validate()?;
    if managed {
        let root = b.backup.as_ref().unwrap_or(&p.backup);
        let plain = shell_path(original)?;
        for protected in [&p.data, root, &p.desktop, &p.public_desktop, &p.documents] {
            ensure!(
                !within(&shell_path(protected)?, &plain),
                "不能移动系统目录、数据目录或其上级目录"
            );
        }
        ensure!(
            src.identity.volume == links::inspect(p, &p.data, true)?.1.volume,
            "跨盘请使用映射收纳盒，原件已保留"
        );
        let parent = p.checked_path(dst.parent().context("无目标目录")?)?;
        fs::create_dir_all(&parent)?;
        let attempt = || -> Result<()> {
            let root = backup::validate_root(p, root)?;
            let stage = tempfile::tempdir_in(&root)?;
            copy_tree(p, original, &stage.path().join(&it.name))?;
            backup::publish(stage.path(), &root.join(format!("Files-{key}")))?;
            Ok(())
        };
        while let Err(error) = attempt() {
            match decide(&Failure {
                operation_id: &key,
                source: original,
                root,
                error,
            }) {
                Decision::Retry => continue,
                Decision::Cancel => bail!("已取消，原件保留"),
                Decision::Skip => {
                    notice = Some("本次已跳过备份".into());
                    break;
                }
            }
        }
        // 操作记录与实体分开。崩溃后只对账，不凭日志删除、移动任何文件。
        let log = parent.parent().context("缺少保管目录")?.join("entry.json");
        let mut file = fs::File::create_new(log)?;
        serde_json::to_writer(&mut file, &(id, &it))?;
        file.sync_all()?;
        store::save(p, &next)?;
        let moved = (|| -> Result<()> {
            ensure!(
                links::inspect(p, original, src.directory)?.1 == src.identity,
                "原件已更换"
            );
            backup::publish(original, &dst)
        })();
        if let Err(e) = moved {
            store::save(p, b)?;
            return Err(e.context("移动失败，原件保留"));
        }
    } else {
        store::save(p, &next)?;
    }
    *b = next;
    Ok(Report {
        item_id: key,
        moved: managed,
        notice,
    })
}

/// 解除映射不操作原件。实体还原到个人桌面，目标同名时使用序号。
pub(crate) fn restore(p: &Paths, b: &mut Base, it: Item) -> Result<PathBuf> {
    let mut next = b.clone();
    for state in &mut next.boxes {
        state.items.retain(|i| i.id != it.id);
    }
    let src = store::item_path(p, &it);
    let mut target = src.clone();
    if let Some(Target::Stored { identity, .. }) = it.target {
        let src = p.checked_path(&src)?;
        ensure!(
            links::inspect(p, &src, src.is_dir())?.1 == identity,
            "保管对象已变更，保留现场"
        );
        let name = Path::new(&it.name);
        target = p.desktop.join(name);
        for n in 2.. {
            if !target.try_exists()? {
                break;
            }
            let stem = name.file_stem().unwrap().to_string_lossy();
            let ext = name
                .extension()
                .map_or(String::new(), |e| format!(".{}", e.to_string_lossy()));
            target = p.desktop.join(format!("{stem} ({n}){ext}"));
        }
        backup::publish(&src, &target)?;
    }
    store::save(p, &next)?;
    *b = next;
    Ok(target)
}

/// 索引与同卷移动之间中断时，根据磁盘实体及身份修复，不用日志中的来源路径执行写入。
pub(crate) fn recover(p: &Paths, b: &mut Base, warnings: &mut Vec<String>) -> Result<()> {
    let root = p.checked_path(&p.data.join("Vault"))?;
    if !root.is_dir() {
        return Ok(());
    }
    let mut changed = false;
    for e in fs::read_dir(root)? {
        let dir = e?.path();
        let log = p.checked_path(&dir.join("entry.json"))?;
        if !log.is_file() {
            continue;
        }
        let Ok((id, it)) = serde_json::from_reader::<_, (String, Item)>(fs::File::open(log)?)
        else {
            warnings.push("保管记录损坏，请核对 Vault 目录".into());
            continue;
        };
        let Some(Target::Stored { identity, .. }) = &it.target else {
            continue;
        };
        if dir.file_name() != Some(std::ffi::OsStr::new(&it.id))
            || uuid::Uuid::parse_str(&it.id).is_err()
            || Path::new(&it.name).file_name() != Some(it.name.as_ref())
            || it.name.contains(':')
        {
            continue;
        }
        let path = p.checked_path(&store::item_path(p, &it))?;
        let indexed = b
            .boxes
            .iter()
            .any(|s| s.items.iter().any(|item| item.id == it.id));
        if path.try_exists()? {
            if !indexed && links::inspect(p, &path, path.is_dir())?.1 == *identity {
                if let Some(state) = b.box_mut(&id) {
                    state.items.push(it);
                } else {
                    // 未知来源的实体单独保管，不能混入仅处理链接的旧盒。
                    let restored = b.create_box("待找回的文件")?;
                    let state = b.box_mut(&restored).context("无法恢复保管记录")?;
                    state.kind = crate::model::Kind::Managed;
                    state.items.push(it);
                }
                changed = true;
            }
        } else if indexed {
            for state in &mut b.boxes {
                state
                    .items
                    .retain(|i| i.id != it.id || i.target != it.target);
            }
            warnings.push(format!(
                "保管位置没有 {}，请核对原位置、桌面和备份",
                it.name
            ));
            changed = true;
        }
    }
    if changed {
        store::save(p, b)?;
    }
    Ok(())
}
