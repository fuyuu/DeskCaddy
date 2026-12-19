//! 拖入来源策略。只判断可执行的操作，绝不在识别阶段删除或启动原件。

use crate::model::Base;
use crate::session::{Paths, shell_path, within};
use crate::win::shell;
use anyhow::{Context, Result, ensure};
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_INFO, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FileIdInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
};

/// 通过检查的对象才有操作建议。拒绝原因通过 Result 返回给拖入界面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Move,
    CopyPublic,
    CopyExternal,
    CreateLink,
}

impl Action {
    /// 公共桌面和外部链接都需向用户说明原件为什么保留。
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::Move => None,
            Self::CopyPublic => Some("公共桌面供多个用户使用，仅复制快捷方式，原件保留。"),
            Self::CopyExternal => Some("快捷方式不在个人桌面，仅复制，原件保留。"),
            Self::CreateLink => Some("仅创建快捷方式，原文件或文件夹保留在原处。"),
        }
    }
}

/// 文件标识只在同卷内唯一，比较时同时核对卷序列号和 128 位文件 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub volume: u64,
    pub id: [u8; 16],
}

/// 识别结果是当前快照，后续移除前仍须重新核对同一文件句柄和内容。
#[derive(Debug)]
pub struct Source {
    pub path: PathBuf,
    pub identity: Identity,
    pub action: Action,
    pub directory: bool,
}

/// 从同一个句柄获取身份、链接数和实际路径，拒绝未知重解析点及文件路径别名。
pub(crate) fn inspect(paths: &Paths, path: &Path, directory: bool) -> Result<(PathBuf, Identity)> {
    let path = paths.checked_path(path)?;
    inspect_checked(&path, directory)
}

/// 图标、映射及启动只核验目标，不允许将返回路径用于写入。
pub(crate) fn inspect_target(paths: &Paths, path: &Path) -> Result<(PathBuf, Identity)> {
    let path = paths.read_target(path)?;
    inspect_checked(&path, path.is_dir())
}
fn inspect_checked(path: &Path, directory: bool) -> Result<(PathBuf, Identity)> {
    let file = File::options()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(&path)
        .with_context(|| format!("无法核实来源 {}", path.display()))?;
    inspect_handle(&file, &path, directory)
}

/// 路径已由 Paths 检查。移入时沿用持有删除权限的句柄，防止检查和移除指向不同文件。
pub(crate) fn inspect_handle(
    file: &File,
    path: &Path,
    directory: bool,
) -> Result<(PathBuf, Identity)> {
    let handle = HANDLE(file.as_raw_handle());
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut identity = FILE_ID_INFO::default();
    let mut buffer = vec![0u16; 32768];
    // 安全：File 在整个查询期间持有句柄，两个输出结构与大小匹配，宽字符切片独占可写。
    let len = unsafe {
        GetFileInformationByHandle(handle, &mut info)?;
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut identity).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )?;
        GetFinalPathNameByHandleW(handle, &mut buffer, FILE_NAME_NORMALIZED) as usize
    };
    ensure!(len > 0 && len < buffer.len(), "无法确认实际路径");
    ensure!(
        identity.FileId.Identifier != [0; 16],
        "文件系统未提供可用身份"
    );
    let attributes = info.dwFileAttributes;
    ensure!(
        attributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DEVICE.0) == 0,
        "拒绝设备或重解析点"
    );
    ensure!(
        (attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0) == directory,
        "文件或目录类型不符"
    );
    ensure!(
        directory || info.nNumberOfLinks == 1,
        "无法唯一确认文件，拒绝硬链接"
    );
    let actual = PathBuf::from(OsString::from_wide(&buffer[..len]));
    let expected = shell_path(path)?;
    ensure!(
        shell_path(&actual)?
            .as_os_str()
            .eq_ignore_ascii_case(expected.as_os_str()),
        "实际路径与输入不符"
    );
    Ok((
        actual,
        Identity {
            volume: identity.VolumeSerialNumber,
            id: identity.FileId.Identifier,
        },
    ))
}

/// 检查自身存储、默认备份和用户指定的备份目录，避免把副本再次收纳。
fn reject_protected(paths: &Paths, base: &Base, path: &Path) -> Result<()> {
    let actual = shell_path(path)?;
    for dir in [Some(&paths.data), Some(&paths.backup), base.backup.as_ref()]
        .into_iter()
        .flatten()
    {
        paths.check_path(dir)?;
        ensure!(
            !within(&actual, &shell_path(dir)?),
            "不能收纳自身存储或备份中的项目"
        );
        if dir.try_exists()? {
            let canonical = shell_path(&fs::canonicalize(dir)?)?;
            ensure!(!within(&actual, &canonical), "不能收纳自身存储或备份的别名");
        }
    }
    Ok(())
}

/// 只允许个人桌面直接子项进入可移动分支，目录名相似或位于子目录均不足以授权。
pub fn classify(paths: &Paths, base: &Base, path: &Path) -> Result<Source> {
    paths.check()?;
    // 先检查隔离边界，再判定目标类型。句柄检查会再次核对，目录名后缀不能触发移动。
    let directory = fs::symlink_metadata(paths.checked_path(path)?)?.is_dir();
    let (actual, identity) = inspect(paths, path, directory)?;
    reject_protected(paths, base, &actual)?;
    let action = if !directory && is_shortcut(&actual) {
        let parent = actual.parent().context("无法确认父目录")?;
        let (_, parent_id) = inspect(paths, parent, true)?;
        let (_, desktop) = inspect(paths, &paths.desktop, true)?;
        let (_, public) = inspect(paths, &paths.public_desktop, true)?;
        ensure!(desktop != public, "个人与公共桌面身份重叠");
        if parent_id == desktop {
            Action::Move
        } else if parent_id == public {
            Action::CopyPublic
        } else {
            Action::CopyExternal
        }
    } else {
        Action::CreateLink
    };
    Ok(Source {
        path: actual,
        identity,
        action,
        directory,
    })
}

/// 只有这两种扩展名的普通文件沿用原有快捷方式移入策略。
pub(crate) fn is_shortcut(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("url"))
}

/// 临时链接跟随本次操作存活；失败、取消或后续收纳完成后由守卫清理。
pub struct GeneratedLink {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl GeneratedLink {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// 仅在独占的应用临时目录内生成链接；保存后回读验证目标路径和文件身份。
pub fn create_program_link(paths: &Paths, base: &Base, program: &Path) -> Result<GeneratedLink> {
    let source = classify(paths, base, program)?;
    create_target_link(paths, &source)
}

/// 文件、目录只生成入口，不枚举目录内容。复用已核验的来源，防止两次识别间目标被替换。
pub(crate) fn create_target_link(paths: &Paths, source: &Source) -> Result<GeneratedLink> {
    ensure!(
        source.action == Action::CreateLink,
        "已有快捷方式无需再次创建链接"
    );
    let (data, _) = inspect(paths, &paths.data, true)?;
    let dir = tempfile::Builder::new().prefix("link-").tempdir_in(data)?;
    let mut path = dir
        .path()
        .join(source.path.file_name().context("目标名称为空")?);
    // 程序保持原有命名，文档及带点目录保留完整名称。
    if !source.directory
        && source
            .path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        path.set_extension("lnk");
    } else {
        path.as_mut_os_string().push(".lnk");
    }
    shell::save_program_link(&source.path, &path)?;
    let target = shell::link_target(&path)?;
    let (actual, identity) = inspect(paths, &target, source.directory)?;
    ensure!(
        identity == source.identity && actual == source.path,
        "生成的快捷方式与原目标不一致"
    );
    Ok(GeneratedLink { _dir: dir, path })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 所有样例都写入本次隔离根，扩展名不代表文件可以实际启动。
    fn sample(parent: &Path, name: &str) -> PathBuf {
        let path = parent.join(name);
        fs::write(&path, b"DeskCaddy sample").unwrap();
        path
    }

    #[test]
    fn p12_policy_desktops_and_redirect() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut paths = Paths::sandbox(tmp.path())?;
        let base = Base::default();
        let personal = sample(&paths.desktop, "个人.uRL");
        let public = sample(&paths.public_desktop, "共享.LnK");
        let sibling = tmp.path().join("Desktop.other");
        let child = paths.desktop.join("子目录");
        fs::create_dir(&sibling)?;
        fs::create_dir(&child)?;
        let external = sample(&sibling, "外部.URL");
        let nested = sample(&child, "下级.lnk");
        for (path, action) in [
            (&personal, Action::Move),
            (&public, Action::CopyPublic),
            (&external, Action::CopyExternal),
            (&nested, Action::CopyExternal),
        ] {
            let source = classify(&paths, &base, path)?;
            assert_eq!(source.action, action);
            assert_eq!(source.action.notice().is_some(), action != Action::Move);
            assert_eq!(fs::read(path)?, b"DeskCaddy sample");
        }
        // 模拟系统已知目录重定向，仅当前桌面的直接子项允许移动。
        paths.desktop = paths.root().join("同步文件夹").join("工作桌面");
        fs::create_dir_all(&paths.desktop)?;
        let redirected = sample(&paths.desktop, "中文 空格.LNK");
        assert_eq!(classify(&paths, &base, &redirected)?.action, Action::Move);
        assert_eq!(
            classify(&paths, &base, &personal)?.action,
            Action::CopyExternal
        );
        Ok(())
    }

    #[test]
    #[ignore = "Windows 沙箱限制创建硬链接，需在沙箱外的临时目录单独验证"]
    fn p12_policy_native_hard_link() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let base = Base::default();
        let external = sample(&paths.documents, "外部.url");
        let alias = paths.desktop.join("别名.lnk");
        fs::hard_link(&external, &alias)?;
        for path in [&external, &alias] {
            assert!(
                classify(&paths, &base, path)
                    .unwrap_err()
                    .to_string()
                    .contains("硬链接")
            );
            assert_eq!(fs::read(path)?, b"DeskCaddy sample");
        }
        Ok(())
    }

    #[test]
    #[ignore = "需要 Windows 支持创建目录联接，单独使用临时测试目录验证"]
    fn p12_policy_native_junction() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let target = sample(&paths.desktop, "联接目标.lnk");
        let junction = tmp.path().join("目录联接");
        // 仅为测试创建根内联接。固定脚本通过环境变量读取目录，路径不会被解释为命令。
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "New-Item -ItemType Junction -Path $env:DESKCADDY_TEST_ALIAS -Target $env:DESKCADDY_TEST_DESKTOP -ErrorAction Stop | Out-Null"])
            .env("DESKCADDY_TEST_ALIAS", &junction)
            .env("DESKCADDY_TEST_DESKTOP", shell_path(&paths.desktop)?)
            .output()?;
        ensure!(
            output.status.success(),
            "创建测试联接失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let alias = junction.join("联接目标.lnk");
        assert!(alias.is_file());
        let err = classify(&paths, &Base::default(), &alias).unwrap_err();
        assert!(err.to_string().contains("重解析点"), "{err}");
        assert_eq!(fs::read(target)?, b"DeskCaddy sample");
        Ok(())
    }

    #[test]
    fn p12_policy_reject_alias_storage_and_escape() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let mut base = Base::default();
        let items = paths.data.join("Items").join("test");
        let backup = paths.documents.join("自定义备份");
        fs::create_dir_all(&items)?;
        fs::create_dir(&backup)?;
        base.backup = Some(backup.clone());
        let other = tempfile::tempdir()?;
        let outside = sample(other.path(), "越界.url");
        // 新增的文件与目录只能创建链接，伪装成快捷方式的文件同样不可移动。
        for path in [
            sample(&paths.desktop, "文档.txt"),
            sample(&paths.desktop, "伪装.lnk.txt"),
            paths.desktop.clone(),
        ] {
            assert_eq!(classify(&paths, &base, &path)?.action, Action::CreateLink);
            assert!(path.exists());
        }
        for path in [
            sample(&items, "文档.txt"),
            sample(&backup, "伪装.lnk.txt"),
            sample(&items, "已收纳.lnk"),
            sample(&paths.backup, "已备份.url"),
            sample(&backup, "副本.exe"),
            outside,
            items.clone(),
        ] {
            assert!(classify(&paths, &base, &path).is_err(), "不应接受 {path:?}");
            assert!(path.exists());
        }
        let personal = sample(&paths.desktop, "保留.lnk");
        assert!(
            classify(
                &paths,
                &base,
                // 普通盘符路径保留 ..，扩展路径在 join 时会提前消去该成分。
                &shell_path(&paths.documents)?
                    .join("..")
                    .join("Desktop")
                    .join("保留.lnk")
            )
            .is_err()
        );
        assert!(classify(&paths, &base, Path::new("保留.lnk")).is_err());
        assert!(classify(&paths, &base, &paths.desktop.join("缺失.lnk")).is_err());
        // 同名替换后即使内容相同，也要能发现文件身份已变化。
        let first = classify(&paths, &base, &personal)?;
        fs::rename(&personal, paths.desktop.join("原件.lnk"))?;
        let second = classify(&paths, &base, &sample(&paths.desktop, "保留.lnk"))?;
        assert_ne!(first.identity, second.identity);
        Ok(())
    }

    #[test]
    fn p12_policy_program_shell_link() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let base = Base::default();
        let exe = sample(&paths.desktop, "测试 工具.ExE");
        let source = classify(&paths, &base, &exe)?;
        assert_eq!(source.action, Action::CreateLink);
        let generated = create_program_link(&paths, &base, &exe)?;
        assert!(generated.path().starts_with(&paths.data));
        assert_eq!(generated.path().file_name().unwrap(), "测试 工具.lnk");
        assert_eq!(
            shell::link_target(generated.path())?.canonicalize()?,
            exe.canonicalize()?
        );
        assert_eq!(fs::read(&exe)?, b"DeskCaddy sample");
        let path = generated.path().to_owned();
        drop(generated);
        assert!(!path.exists());
        assert!(exe.exists());
        Ok(())
    }
}
