//! 预览和执行共用的路径决策。来源只决定候选位置，删除权限必须另行核验。
use crate::{
    backup,
    db::Database,
    links::{self, Identity},
    model::{Base, Item, Target},
    session::{Paths, shell_path, within},
    store,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, File},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows::Win32::Storage::FileSystem::{
    FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Policy {
    #[default]
    Original,
    Desktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    Original,
    Desktop,
    Unmap,
    Existing,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub destination: Destination,
    pub path: PathBuf,
    pub reason: Option<String>,
    pub renamed: bool,
}

pub(crate) struct Source {
    witchdrawer: bool,
    pub path: Option<PathBuf>,
    pub action: Option<i32>,
    pub identity: Option<Identity>,
    pub hash: Option<Vec<u8>>,
}
impl Source {
    pub fn read(conn: &rusqlite::Connection, it: &Item) -> Result<Self> {
        let (path,action,volume,id,hash,name):(Option<String>,Option<i32>,Option<[u8;8]>,Option<[u8;16]>,Option<Vec<u8>>,String)=conn.query_row(
            "SELECT source_path,import_action,volume_id,file_id,file_hash,original_name FROM items WHERE id=?",
            [&it.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?;
        let path = path.map(PathBuf::from);
        // 迁移副本可使用不同的显示名，只有已提交来源关联的复制项允许此差异。
        let witchdrawer = action == Some(2) && conn.prepare(
            "SELECT 1 FROM settings WHERE key GLOB 'witchdrawer/item/*' AND json_extract(value,'$[0]')=?"
        )?.exists([&it.id])?;
        if action != Some(3)
            && let Some(src) = &path
        {
            ensure!(
                src.file_name() == Some(name.as_ref())
                    && (name == it.name
                        || (witchdrawer
                            && backup::valid_link_name(&name)
                            && backup::valid_link_name(&it.name))),
                "来源文件名与记录不符"
            );
        }
        let identity = volume.zip(id).map(|(v, id)| Identity {
            volume: u64::from_le_bytes(v),
            id,
        });
        Ok(Self {
            witchdrawer,
            path,
            action,
            identity,
            hash,
        })
    }

    pub fn verify(&self, identity: Identity, hash: Option<&str>) -> Result<()> {
        ensure!(
            self.identity.is_none_or(|i| i == identity),
            "保管实体身份已更换"
        );
        ensure!(
            self.hash
                .as_deref()
                .is_none_or(|v| Some(v) == hash.map(str::as_bytes)),
            "保管文件内容已改变"
        );
        Ok(())
    }
}

/// 打开实际目录检查新增权限，持有句柄到发布结束，避免用试写文件探测权限。
pub(crate) fn directory(
    p: &Paths,
    dir: &Path,
    backup: Option<&Path>,
    folder: bool,
) -> Result<File> {
    let dir = p.checked_path(dir)?;
    let plain = shell_path(&dir)?;
    for protected in [
        p.data.as_path(),
        p.public_desktop.as_path(),
        p.backup.as_path(),
    ]
    .into_iter()
    .chain(backup)
    {
        ensure!(
            !within(&plain, &shell_path(protected)?),
            "目标位于受保护目录"
        );
    }
    let file = File::options()
        .access_mode(
            FILE_READ_ATTRIBUTES.0
                | if folder {
                    FILE_ADD_SUBDIRECTORY.0
                } else {
                    FILE_ADD_FILE.0 | FILE_ADD_SUBDIRECTORY.0
                },
        )
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&dir)
        .with_context(|| format!("目标目录不可写 {}", dir.display()))?;
    links::inspect_handle(&file, &dir, true)?;
    Ok(file)
}

/// 同目录按 UTF-16 长度截断文件名，目录和无扩展名文件同样支持编号。
pub(crate) fn numbered(name: &str, n: u32, folder: bool) -> String {
    if n == 1 {
        return name.into();
    }
    let (stem, ext) = if folder {
        (name, "")
    } else {
        name.rfind('.')
            .filter(|&i| i > 0)
            .map_or((name, ""), |i| name.split_at(i))
    };
    let suffix = format!(" ({n}){ext}");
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

pub(crate) fn free(
    dir: &Path,
    name: &str,
    folder: bool,
    mut reserved: impl FnMut(&Path) -> bool,
) -> Result<PathBuf> {
    for n in 1..=u32::MAX {
        let candidate = dir.join(numbered(name, n, folder));
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if !reserved(&candidate) {
            return Ok(candidate);
        }
    }
    bail!("无法分配安全的目标名称")
}

pub(crate) fn desktop(
    p: &Paths,
    root: Option<&Path>,
    name: &str,
    folder: bool,
    reason: String,
) -> Result<Outcome> {
    directory(p, &p.desktop, root, folder).context("个人桌面不可用，保留收纳记录")?;
    Ok(Outcome {
        destination: Destination::Desktop,
        path: p.desktop.join(name),
        reason: Some(reason),
        renamed: false,
    })
}

/// 生成链接从不写回程序路径。来源缺失或目录不可用时才尝试当前个人桌面。
fn choose(
    p: &Paths,
    root: Option<&Path>,
    name: &str,
    folder: bool,
    source: &Source,
    policy: Policy,
) -> Result<Outcome> {
    ensure!(
        Path::new(name).file_name() == Some(name.as_ref())
            && !name.contains([':', '\0', '/', '\\']),
        "还原名称无效"
    );
    let reason = if policy == Policy::Desktop {
        "本次统一还原到个人桌面".into()
    } else if source.witchdrawer {
        // 源应用可能已删除或重新整理该项，永不向其目录补写文件。
        "WitchDrawer 副本仅还原到个人桌面".into()
    } else if source.action == Some(3) {
        "自动生成的快捷方式".into()
    } else if let Some(path) = &source.path {
        let dir = path.parent().context("缺少来源目录")?;
        // 复制后移除仅用于个人桌面链接，重定向后使用当前已知文件夹。
        let dest = if source.action == Some(4) {
            p.desktop.as_path()
        } else {
            dir
        };
        match directory(p, dest, root, folder) {
            Ok(_) => {
                return Ok(Outcome {
                    destination: Destination::Original,
                    path: dest.join(name),
                    renamed: false,
                    reason: None,
                });
            }
            Err(e) => format!("原目录不可用，{e:#}"),
        }
    } else {
        "来源未知".into()
    };
    desktop(p, root, name, folder, reason)
}

pub(crate) fn decide(
    p: &Paths,
    b: &Base,
    it: &Item,
    source: &Source,
    policy: Policy,
    confirmed: bool,
) -> Result<Outcome> {
    if let Some(Target::Path(path)) = &it.target {
        return Ok(Outcome {
            destination: Destination::Unmap,
            path: path.clone(),
            reason: None,
            renamed: false,
        });
    }
    let stored = p.checked_path(&store::item_path(p, it))?;
    let folder = stored.is_dir();
    let root = b.backup.as_deref();
    // 复制原件仍在时任何策略都不能隐式清理。明确选择也必须先核对两份内容。
    if source.action == Some(2)
        && let Some(path) = &source.path
    {
        let original = p.checked_path(path)?;
        if original.try_exists()? {
            if !confirmed {
                return Ok(Outcome {
                    destination: Destination::Existing,
                    path: original,
                    reason: Some("原件仍在，已保留盒内副本".into()),
                    renamed: false,
                });
            }
            ensure!(!folder, "目录副本需人工核对，已保留");
            let file = crate::transfer::lock_link(p, &original)?;
            links::inspect_handle(&file, &original, false)?;
            ensure!(
                source.hash.as_deref() == Some(backup::digest(&file)?.as_bytes())
                    && crate::transfer::zone_digest(&original)?
                        == crate::transfer::zone_digest(&stored)?,
                "原件已改变，不能移除副本"
            );
            return desktop(
                p,
                root,
                &it.name,
                false,
                "已核验原件，按选择另存副本".into(),
            );
        }
    }
    choose(p, root, &it.name, folder, source, policy)
}

/// 独立备份可在无数据库时找回；只信任与清单中链接名称匹配且通过目录检查的来源。
pub(crate) fn backup_choice(p: &Paths, rec: &backup::Record) -> Result<Outcome> {
    let root = rec.path.parent().and_then(Path::parent);
    let known =
        rec.source.file_name() == Some(rec.name.as_ref()) && backup::valid_link_name(&rec.name);
    let source = Source {
        witchdrawer: false,
        path: known.then(|| rec.source.clone()),
        action: None,
        identity: None,
        hash: None,
    };
    choose(p, root, &rec.name, false, &source, Policy::Original)
}

/// 中断复核只认可当前个人桌面或条目记录中的原目录，不接受任意日志路径。
pub(crate) fn allowed_recovery(p: &Paths, base: &Base, it: &Item, dst: &Path) -> Result<bool> {
    let dir = dst.parent().context("无还原目录")?;
    let reader = Database::reader(p)?;
    let source = Source::read(&reader, it)?;
    let eligible = dir == p.desktop
        || (!source.witchdrawer
            && source.action != Some(3)
            && source.path.as_deref().and_then(Path::parent) == Some(dir));
    if !eligible {
        return Ok(false);
    }
    let plain = shell_path(&p.checked_path(dir)?)?;
    Ok(![&p.data, &p.public_desktop, &p.backup]
        .into_iter()
        .chain(base.backup.as_ref())
        .any(|v| shell_path(v).is_ok_and(|x| within(&plain, &x))))
}
