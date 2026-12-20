//! 数据根与隔离模式。
//!
//! 正式启动查询系统已知目录，显式指定隔离根时只使用其下的五个测试目录。

use anyhow::{Context, Result, bail};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_LocalAppData, FOLDERID_PublicDesktop,
};

/// 个人桌面目录名。
const DESKTOP: &str = "Desktop";
/// 公共桌面目录名。
const PUBLIC_DESKTOP: &str = "PublicDesktop";
/// 文档目录名，备份根默认挂在其下。
const DOCUMENTS: &str = "Documents";
/// 应用数据目录名，存放主库、迁移凭证、Items 与 Journal。
const DATA: &str = "DeskCaddy";
/// 外部备份目录名，独立于应用数据。
const BACKUP: &str = "Backup";

/// 隔离模式以同一根目录为边界，正式模式以应用数据目录为实例标识。
#[derive(Debug, Clone)]
pub struct Paths {
    /// 同一实例共享最近一次提交的常驻状态，供界面在写入失败时恢复。
    pub(crate) committed: std::sync::Arc<std::sync::Mutex<Option<crate::model::Base>>>,
    pub(crate) writer: std::sync::Arc<std::sync::Mutex<()>>,
    pub(crate) snapshot_warning: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    root: PathBuf,
    /// 只有显式传入的隔离根可以作为规范根的另一种写法。
    sandbox_input: Option<PathBuf>,
    // 仅交互预览可为拖入的外部目标建立只读映射，严格隔离和正式模式均为 false。
    preview: bool,
    /// 个人桌面，收纳时允许移除原件。
    pub desktop: PathBuf,
    /// 公共桌面，收纳时只复制。
    pub public_desktop: PathBuf,
    /// 文档目录。
    pub documents: PathBuf,
    /// 应用数据根。
    pub data: PathBuf,
    /// 外部备份根。
    pub backup: PathBuf,
}

impl Paths {
    /// 显式查询系统已知文件夹，不创建目录。
    pub fn known_folders() -> Result<Self> {
        use crate::win::shell::known_folder;
        Self::from_known(
            known_folder(&FOLDERID_Desktop)?,
            known_folder(&FOLDERID_PublicDesktop)?,
            known_folder(&FOLDERID_Documents)?,
            known_folder(&FOLDERID_LocalAppData)?,
        )
    }

    /// 直接使用系统返回的位置，避免假定桌面与文档位于用户目录下。
    fn from_known(
        desktop: PathBuf,
        public_desktop: PathBuf,
        documents: PathBuf,
        local: PathBuf,
    ) -> Result<Self> {
        let data = local.join(DATA);
        let backup = documents.join(DATA).join(BACKUP);
        let paths = Self {
            root: data.clone(),
            snapshot_warning: Default::default(),
            writer: Default::default(),
            committed: Default::default(),
            sandbox_input: None,
            preview: false,
            desktop,
            public_desktop,
            documents,
            data,
            backup,
        };
        paths.check()?;
        Ok(paths)
    }

    /// 从隔离根派生五个子目录并创建它们。
    ///
    /// 根目录不存在时先创建，保证 `cargo run -- --sandbox .\scratch` 可以直接使用。
    /// 根会被规范化，后续所有子目录都挂在规范化后的根下，避免比较时出现别名。
    pub fn sandbox(root: &Path) -> Result<Self> {
        if root.as_os_str().is_empty() {
            bail!("隔离根不能为空");
        }
        fs::create_dir_all(root).with_context(|| format!("无法创建隔离根 {}", root.display()))?;
        let input = std::path::absolute(root)?;
        let root =
            fs::canonicalize(root).with_context(|| format!("无法访问隔离根 {}", root.display()))?;
        let paths = Self {
            sandbox_input: Some(input),
            snapshot_warning: Default::default(),
            writer: Default::default(),
            committed: Default::default(),
            preview: false,
            desktop: root.join(DESKTOP),
            public_desktop: root.join(PUBLIC_DESKTOP),
            documents: root.join(DOCUMENTS),
            data: root.join(DATA),
            backup: root.join(BACKUP),
            root,
        };
        for dir in paths.dirs() {
            fs::create_dir_all(dir).with_context(|| format!("无法创建目录 {}", dir.display()))?;
        }
        paths.check()?;
        Ok(paths)
    }

    /// 仅无参数时进入正式模式。错误参数不能回退到真实桌面。
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Self> {
        Self::parse_with(args, Self::known_folders)
    }

    /// 注入已知目录查询，便于测试正式启动而不接触真实用户目录。
    fn parse_with<I: IntoIterator<Item = String>>(
        args: I,
        known: impl FnOnce() -> Result<Self>,
    ) -> Result<Self> {
        let mut args = args.into_iter();
        let preview = match args.next().as_deref() {
            Some("--sandbox") => false,
            Some("--preview") => true,
            Some(other) => bail!("未知参数 {other}，请指定 --sandbox 或 --preview 及目录"),
            None => {
                let mut paths = known()?;
                paths.check_path(&paths.data)?;
                fs::create_dir_all(&paths.data).context("无法创建本地收纳数据目录")?;
                paths.root = paths.data.canonicalize()?;
                return Ok(paths);
            }
        };
        let dir = match args.next() {
            Some(dir) if !dir.trim().is_empty() => dir,
            _ => bail!("--sandbox 需要一个隔离目录参数"),
        };
        if let Some(extra) = args.next() {
            bail!("多余参数 {extra}");
        }
        let mut paths = Self::sandbox(Path::new(&dir))?;
        paths.preview = preview;
        Ok(paths)
    }

    /// 隔离根或正式应用的数据根，供单实例锁使用。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 模式由构造入口决定，不能按目录名称猜测。
    pub fn is_sandbox(&self) -> bool {
        self.sandbox_input.is_some()
    }

    /// 校验完整路径而非最后一级目录名。隔离根允许模拟重定向到根内的子目录。
    pub fn check(&self) -> Result<()> {
        let mut seen = Vec::new();
        let mut dirs = vec![
            &self.desktop,
            &self.public_desktop,
            &self.data,
            &self.backup,
        ];
        // 正式备份默认位于文档目录下；隔离模式的五个目录才需要全部互斥。
        if self.sandbox_input.is_some() {
            dirs.push(&self.documents);
        }
        for path in dirs {
            let plain = if self.sandbox_input.is_some() {
                let checked = self.checked_path(path)?;
                if checked == self.root {
                    bail!("子目录不能等于隔离根");
                }
                shell_path(&checked)?
            } else {
                shell_path(path)?
            };
            if seen
                .iter()
                .any(|other: &PathBuf| within(&plain, other) || within(other, &plain))
            {
                bail!("目录重叠：{}", path.display());
            }
            seen.push(plain);
        }
        Ok(())
    }

    /// 创建隔离环境时需要的五个目录。
    fn dirs(&self) -> [&Path; 5] {
        [
            &self.desktop,
            &self.public_desktop,
            &self.documents,
            &self.data,
            &self.backup,
        ]
    }

    /// 先检查隔离边界，再从根向下检查已存在的路径，遇到重解析点立即停止。
    pub fn check_path(&self, path: &Path) -> Result<()> {
        self.checked_path(path).map(|_| ())
    }

    pub(crate) fn is_preview(&self) -> bool {
        self.preview
    }

    /// 预览根外的路径只用于显式映射。禁止将此方法用于复制、移动、删除和备份。
    pub(crate) fn external_mapping(&self, path: &Path) -> bool {
        self.preview && shell_path(path).is_ok_and(|plain|{
            matches!(plain.components().next(),Some(Component::Prefix(prefix)) if matches!(prefix.kind(),Prefix::Disk(_)))
            && shell_path(self.root()).is_ok_and(|root|!within(&plain,&root))
        })
    }
    pub(crate) fn read_target(&self, path: &Path) -> Result<PathBuf> {
        if self.external_mapping(path) {
            let plain = shell_path(path)?;
            Self::check_components(&plain, None)?;
            Ok(plain)
        } else {
            self.checked_path(path)
        }
    }

    /// 仅信任用户指定的根映射。先验证原始路径成分，再拼接到规范根，防止提前折叠 ..。
    pub(crate) fn checked_path(&self, path: &Path) -> Result<PathBuf> {
        let plain = shell_path(path)?;
        let checked = if let Some(input) = &self.sandbox_input {
            let root = shell_path(&self.root)?;
            let relative = if let Ok(relative) = plain.strip_prefix(&root) {
                relative
            } else {
                let relative = plain
                    .strip_prefix(shell_path(input)?)
                    .context("路径不在隔离根下")?;
                if fs::canonicalize(input)? != self.root {
                    bail!("隔离根映射已发生变化");
                }
                relative
            };
            self.root.join(relative)
        } else {
            path.to_owned()
        };
        Self::check_components(&checked, self.is_sandbox().then_some(&self.root))?;
        Ok(checked)
    }
    fn check_components(checked: &Path, root: Option<&PathBuf>) -> Result<()> {
        let ancestors: Vec<_> = checked
            .ancestors()
            .take_while(|p| root.is_none_or(|r| p.starts_with(r)))
            .collect();
        for parent in ancestors.into_iter().rev() {
            match fs::symlink_metadata(parent) {
                Ok(meta) if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 => {
                    bail!("不能使用重解析点：{}", parent.display());
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }
}

// 所有数据库路径均复用数据根及重解析点检查。
impl Paths {
    pub fn database(&self) -> Result<PathBuf> {
        self.check()?;
        self.checked_path(&self.data.join("deskcaddy.db"))
    }

    /// 迁移候选库与正式库同目录，后续可以在同一卷内发布。
    pub fn temporary_database(&self) -> Result<PathBuf> {
        self.check()?;
        self.checked_path(&self.data.join("deskcaddy.tmp.db"))
    }

    /// 快照跟随用户选定的备份根，独立于主库。
    pub fn database_snapshots(&self) -> Result<PathBuf> {
        self.check()?;
        self.checked_path(&self.backup.join("Database"))
    }
}

/// 组件级比较避免把 Desktop.other 误判成 Desktop 的子目录。
pub(crate) fn within(path: &Path, dir: &Path) -> bool {
    path.ancestors()
        .any(|p| p.as_os_str().eq_ignore_ascii_case(dir.as_os_str()))
}

/// 兼容规范化路径和资源管理器的普通盘符、UNC 路径，不做有损字符转换。
pub(crate) fn shell_path(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("必须提供绝对路径");
    }
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        bail!("缺少路径前缀");
    };
    let mut plain = match prefix.kind() {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => PathBuf::from(format!("{}:\\", d as char)),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            PathBuf::from(r"\\").join(server).join(share).join("")
        }
        _ => bail!("不支持设备路径"),
    };
    for part in parts {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => {
                let bytes = name.as_encoded_bytes();
                if bytes.contains(&b':')
                    || bytes.contains(&0)
                    || bytes.contains(&b'/')
                    || bytes.ends_with(b" ")
                    || bytes.ends_with(b".")
                {
                    bail!("不接受路径别名或备用数据流");
                }
                plain.push(name);
            }
            _ => bail!("不接受相对路径成分"),
        }
    }
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p23_startup_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let normal = Paths::parse_with(Vec::<String>::new(), || {
            Paths::from_known(
                root.join("个人"),
                root.join("公共"),
                root.join("文档"),
                root.join("本地"),
            )
        })?;
        assert!(!normal.is_sandbox());
        assert!(normal.data.is_dir());
        assert!(!normal.desktop.exists() && !normal.backup.exists());
        let sandbox = Paths::parse_with(
            ["--sandbox".into(), root.join("隔离").display().to_string()],
            || panic!("隔离模式不能查询真实目录"),
        )?;
        assert!(sandbox.is_sandbox());
        assert!(Paths::parse_with(["--bad".into()], || panic!("非法参数禁止回退")).is_err());
        Ok(())
    }

    #[test]
    fn p12_policy_known_folder_mapping() -> Result<()> {
        // 注入独立的已知目录映射，不调用真实用户目录查询或创建目录。
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let paths = Paths::from_known(
            root.join("重定向").join("桌面"),
            root.join("共享桌面"),
            root.join("自定义文档"),
            root.join("本地数据"),
        )?;
        assert_eq!(paths.desktop, root.join("重定向").join("桌面"));
        assert_eq!(paths.public_desktop, root.join("共享桌面"));
        assert_eq!(paths.data, root.join("本地数据").join(DATA));
        assert_eq!(
            paths.backup,
            root.join("自定义文档").join(DATA).join(BACKUP)
        );
        assert!(fs::read_dir(&root)?.next().is_none());
        // 只比较 UNC 字面路径，测试不访问网络共享。
        assert_eq!(
            shell_path(Path::new(r"\\?\UNC\server\share\中文.lnk"))?,
            Path::new(r"\\server\share\中文.lnk")
        );
        assert!(shell_path(Path::new(r"C:\Desktop\文件.txt:别名.lnk")).is_err());
        assert!(shell_path(Path::new(r"\\.\C:\Desktop\别名.lnk")).is_err());
        Ok(())
    }
}
