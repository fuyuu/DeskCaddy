//! 普通盒保管实体，映射盒仅保留原路径。文件事务均在现有串行写入线程中执行。
use crate::db::items::{Evidence, Import};
use crate::db::operations::{Kind as OpKind, Operation, Phase, checkpoint};
use crate::{
    backup::{self, Decision, Failure},
    links,
    model::{Base, Item, Target},
    session::{Paths, shell_path, within},
    store,
    transfer::Report,
};
use anyhow::{Context, Result, bail, ensure};
use std::{fs, path::Path};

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
    allow_move: bool,
    allow_copy: bool,
    mut decide: impl FnMut(&Failure<'_>) -> Decision,
) -> Result<Report> {
    ensure!(managed || allow_copy, "映射需要复制或链接授权");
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
        store::save_change(p, b, &next)?;
        *b = next;
        return Ok(Report {
            item_id,
            moved: false,
            notice: None,
        });
    }
    let src = links::classify(p, b, input)?;
    // 公共桌面及其子目录一律保留原件，Ctrl 或来源仅允许复制时同样禁止移动。
    let public = within(&shell_path(&src.path)?, &shell_path(&p.public_desktop)?);
    let moving = managed && allow_move && !public;
    ensure!(moving || allow_copy, "来源没有授权复制，原件保留");
    let mut it = Item::new(
        src.path
            .file_name()
            .and_then(|n| n.to_str())
            .context("目标名称无效")?,
    );
    let original = &src.path;
    let key = it.id.clone();
    let mut notice = (managed && !moving).then(|| {
        if public {
            "公共桌面仅复制，原件保留。".into()
        } else {
            "来源仅允许复制，原件保留。".into()
        }
    });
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
    let mut staged = None;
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
        let hash = if src.directory {
            None
        } else {
            Some(backup::digest(fs::File::open(original)?)?)
        };
        let op = Operation::begin(
            p,
            OpKind::Import,
            &it,
            Some(id),
            original,
            Some(&dst),
            src.identity,
            hash.as_deref(),
        )?;
        fs::create_dir_all(&parent)?;
        let mut saved_backup = None;
        let attempt = || -> Result<()> {
            let root = backup::validate_root(p, root)?;
            let stage = tempfile::tempdir_in(&root)?;
            copy_tree(p, original, &stage.path().join(&it.name))?;
            backup::publish(stage.path(), &root.join(format!("Files-{key}")))?;
            Ok(())
        };
        loop {
            let Err(error) = attempt() else {
                saved_backup = Some(root.join(format!("Files-{key}")).join(&it.name));
                break;
            };
            match decide(&Failure {
                operation_id: &key,
                source: original,
                root,
                error,
            }) {
                Decision::Retry => continue,
                Decision::Cancel => {
                    op.set(Phase::Cancelled, Some("用户取消备份"))?;
                    bail!("已取消，原件保留")
                }
                Decision::Skip => {
                    notice = Some("本次已跳过备份".into());
                    break;
                }
            }
        }
        op.backup(saved_backup.as_deref())?;
        ensure!(
            links::inspect(p, original, src.directory)?.1 == src.identity,
            "备份期间原件已更换"
        );
        // 复制到独立同卷暂存目录，索引记录副本身份，发布时以独占改名保持身份不变。
        let mut identity = src.identity;
        if !moving {
            let stage = tempfile::tempdir_in(&p.data)?;
            let copy = stage.path().join(&it.name);
            copy_tree(p, original, &copy)?;
            identity = links::inspect(p, &copy, src.directory)?.1;
            it.target = Some(Target::Stored {
                origin: original.clone(),
                identity,
            });
            staged = Some((stage, copy));
        }
        let publish_from = staged.as_ref().map_or(original, |(_, copy)| copy);
        if let Some(expected) = &hash {
            ensure!(
                &backup::digest(fs::File::open(publish_from)?)? == expected,
                "待发布文件内容改变"
            );
        }
        op.target(&dst, identity)?;
        next.box_mut(id)
            .context("找不到盒子")?
            .insert_at(it.clone(), slot)?;
        // 操作记录与实体分开。崩溃后只对账，不凭日志删除、移动任何文件。
        let log = parent.parent().context("缺少保管目录")?.join("entry.json");
        let mut file = fs::File::create_new(log)?;
        serde_json::to_writer(&mut file, &(id, &it))?;
        file.sync_all()?;
        let evidence = Evidence {
            item: &it,
            source: original,
            action: if moving { Import::Move } else { Import::Copy },
            identity,
            directory: src.directory,
            hash: hash.as_deref(),
            backup: saved_backup.as_deref(),
        };
        store::save_with_records(p, b, &next, |tx| {
            evidence.record(tx)?;
            op.mark(tx, Phase::Indexed, None)
        })?;
        checkpoint("vault-indexed");
        let moved = (|| -> Result<()> {
            ensure!(
                links::inspect(p, original, src.directory)?.1 == src.identity,
                "原件已更换"
            );
            ensure!(
                links::inspect(p, publish_from, src.directory)?.1 == identity,
                "待发布对象身份不符"
            );
            backup::publish(publish_from, &dst)
        })();
        if let Err(e) = moved {
            op.fail(&e);
            store::save_change(p, &next, b)?;
            return Err(e.context("移动失败，原件保留"));
        }
        checkpoint("vault-published");
        if links::inspect(p, &dst, src.directory).is_ok_and(|(_, actual)| actual == identity) {
            if let Err(e) = op.finish() {
                notice = Some(format!("已发布，操作待核对。{e:#}"));
            }
        } else {
            let _ = op.set(Phase::Review, Some("发布后身份不符"));
            notice = Some("保管对象身份异常，请核对原件和备份。".into());
        }
    } else {
        next.box_mut(id)
            .context("找不到盒子")?
            .insert_at(it.clone(), slot)?;
        store::save_change(p, b, &next)?;
    }
    *b = next;
    Ok(Report {
        item_id: key,
        moved: moving,
        notice,
    })
}

/// 解除映射不操作原件。实体按已核验的目录独占发布，目标被抢占时重新编号。
pub(crate) fn restore(
    p: &Paths,
    b: &mut Base,
    it: Item,
    source: &crate::restore_target::Source,
    result: &mut crate::restore::Outcome,
) -> Result<()> {
    let mut next = b.clone();
    for state in &mut next.boxes {
        state.items.retain(|i| i.id != it.id);
    }
    let src = store::item_path(p, &it);

    if let Some(Target::Stored { identity, .. }) = it.target {
        let src = p.checked_path(&src)?;
        ensure!(
            links::inspect(p, &src, src.is_dir())?.1 == identity,
            "保管对象已变更，保留现场"
        );
        let folder = src.is_dir();
        let dir = result.path.parent().context("缺少还原目标")?;
        let guard = crate::restore_target::directory(p, dir, b.backup.as_deref(), folder)?;
        let (_, dest) = links::inspect_handle(&guard, dir, true)?;
        ensure!(identity.volume == dest.volume, "跨盘无法安全移动，原件保留");
        let mut target = crate::restore_target::free(dir, &it.name, folder, |_| false)?;
        let hash = if src.is_dir() {
            None
        } else {
            Some(backup::digest(fs::File::open(&src)?)?)
        };
        source.verify(identity, hash.as_deref())?;
        let op = Operation::begin(
            p,
            OpKind::Restore,
            &it,
            None,
            &src,
            Some(&target),
            identity,
            hash.as_deref(),
        )?;
        loop {
            op.target(&target, identity)?;
            let _check = crate::restore_target::directory(p, dir, b.backup.as_deref(), folder)?;
            ensure!(
                links::inspect(p, &src, folder)?.1 == identity,
                "还原前身份已变化"
            );
            match backup::publish(&src, &target) {
                Ok(()) => break,
                Err(_) if target.try_exists()? => {
                    target = crate::restore_target::free(dir, &it.name, folder, |_| false)?
                }
                Err(e) => {
                    op.fail(&e);
                    return Err(e);
                }
            }
        }
        result.renamed = target != result.path;
        result.path = target.clone();
        checkpoint("vault-restored");
        ensure!(
            links::inspect(p, &target, target.is_dir())?.1 == identity,
            "还原后目标身份不符"
        );
        op.set(Phase::Verified, None)?;
        store::save_with_records(p, b, &next, |tx| op.mark(tx, Phase::Completed, None))?;
    } else {
        store::save_change(p, b, &next)?;
    }
    *b = next;
    Ok(())
}

/// 索引与同卷移动之间中断时，根据磁盘实体及身份修复，不用日志中的来源路径执行写入。
pub(crate) fn recover(p: &Paths, b: &mut Base, warnings: &mut Vec<String>) -> Result<()> {
    let root = p.checked_path(&p.data.join("Vault"))?;
    if !root.is_dir() {
        return Ok(());
    }
    let mut changed = false;
    let before = b.clone();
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
            // 单凭实体缺失无法确认已还原。保留原索引，由统一核对流程标记 missing。
            warnings.push(format!(
                "保管位置没有 {}，请核对原位置、桌面和备份",
                it.name
            ));
        }
    }
    if changed {
        store::save_change(p, &before, b)?;
    }
    Ok(())
}
