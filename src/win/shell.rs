//! Windows 已知目录、快捷方式读写和原始链接启动。

use crate::session::shell_path;
use anyhow::{Context, Result, ensure};
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{
    IShellLinkW, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath, SLGP_RAWPATH, ShellLink,
};
use windows::core::{GUID, Interface, PCWSTR};

/// 跨线程只传递自有条目和会话标识，不传递窗口或 COM 对象。
pub(super) struct Open {
    pub item: crate::model::Item,
    pub token: Option<u64>,
}

pub(super) struct Opened {
    pub request: Open,
    pub result: Result<()>,
}

/// 在独立 Shell STA 直接交给系统打开原链接，沿用链接参数、工作目录及系统确认。
pub(super) fn open(paths: &crate::session::Paths, item: &crate::model::Item) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    ensure!(
        (item.target.is_some() || crate::backup::valid_link_name(&item.name))
            && uuid::Uuid::parse_str(&item.id).is_ok_and(|v| v.to_string() == item.id),
        "无效的快捷方式条目"
    );
    let target = crate::store::item_path(paths, item);
    let path = if matches!(item.target, Some(crate::model::Target::Path(_))) {
        paths.read_target(&target)?
    } else {
        paths.checked_path(&target)?
    };
    // 在系统接收请求前防止同名替换。文件缺失、重解析点或多重链接一律拒绝。
    let directory = item.target.is_some() && path.is_dir();
    let file = std::fs::File::options()
        .read(true)
        // 映射中的文档可能正被其他应用编辑，不阻止其写入。
        .share_mode(
            windows::Win32::Storage::FileSystem::FILE_SHARE_READ.0
                | if item.target.is_some() {
                    windows::Win32::Storage::FileSystem::FILE_SHARE_WRITE.0
                } else {
                    0
                },
        )
        .custom_flags(
            windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0
                | windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS.0,
        )
        .open(&path)
        .context("无法读取收纳的快捷方式")?;
    let (actual, _) = crate::links::inspect_handle(&file, &path, directory)?;
    let name = wide(&actual)?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpFile: PCWSTR(name.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // 安全：当前 STA 已初始化，路径缓冲区和结构体在同步提交期间有效，不请求进程句柄。
    unsafe { ShellExecuteExW(&mut info) }.context("系统未接受启动请求")
}

/// 只查询当前用户的目录映射，不创建或枚举真实桌面内容。
pub(crate) fn known_folder(id: &GUID) -> Result<PathBuf> {
    // 安全：GUID 在调用期间有效；成功后复制完整宽字符串并释放 Shell 分配的缓冲区。
    unsafe {
        let ptr = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None)
            .context("读取 Windows 已知文件夹失败")?;
        let path = OsString::from_wide(ptr.as_wide());
        CoTaskMemFree(Some(ptr.0.cast()));
        Ok(path.into())
    }
}

/// 在调用线程配对管理 STA 初始化，已初始化的 STA 也须平衡引用计数。
struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // 安全：仅在本线程成功初始化 COM 后创建，接口先于守卫释放。
        unsafe { CoUninitialize() };
    }
}

/// COM 接口只在本线程的闭包内使用，不跨线程传递裸指针。
fn with_link<T>(op: impl FnOnce(&IShellLinkW, &IPersistFile) -> Result<T>) -> Result<T> {
    // 安全：保留参数为空，若当前线程已是 MTA 则停止操作。
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .context("初始化 Shell STA 失败")?;
    let _apartment = Apartment;
    // 安全：当前 STA 已初始化，创建系统 ShellLink 的进程内实例。
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }?;
    let persist: IPersistFile = link.cast()?;
    op(&link, &persist)
}

/// 使用宽字符保留中文、空格及非 UTF-8 文件名，拒绝内嵌空字符。
fn wide(path: &Path) -> Result<Vec<u16>> {
    let mut units: Vec<_> = shell_path(path)?.as_os_str().encode_wide().collect();
    ensure!(!units.contains(&0), "路径含空字符");
    units.push(0);
    Ok(units)
}

/// 将程序、普通文件或文件夹的实际路径写入独立快捷方式，不覆盖已有链接。
pub(crate) fn save_program_link(target_path: &Path, output: &Path) -> Result<()> {
    ensure!(!output.try_exists()?, "不能覆盖已有快捷方式");
    let target = wide(target_path)?;
    let folder = wide(target_path.parent().context("目标没有父目录")?)?;
    let file = wide(output)?;
    with_link(|link, persist| {
        // 安全：三个缓冲区均以零结尾，并在所有同步调用完成之前保持存活。
        unsafe {
            link.SetPath(PCWSTR(target.as_ptr()))?;
            link.SetWorkingDirectory(PCWSTR(folder.as_ptr()))?;
            persist
                .Save(PCWSTR(file.as_ptr()), true)
                .context("保存快捷方式失败")?;
        }
        Ok(())
    })
}

/// 使用独立实例只读回验原始目标，避免 Resolve 搜索文件、联网或弹出交互界面。
pub(crate) fn link_target(path: &Path) -> Result<PathBuf> {
    let file = wide(path)?;
    with_link(|link, persist| {
        let mut buf = vec![0u16; 32768];
        // 安全：文件名宽字符串有效，GetPath 按可写切片容量填充，不请求附加信息。
        unsafe {
            persist.Load(PCWSTR(file.as_ptr()), STGM_READ)?;
            link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
        }
        let end = buf
            .iter()
            .position(|&unit| unit == 0)
            .context("快捷方式目标过长")?;
        ensure!(end > 0, "快捷方式没有目标");
        Ok(OsString::from_wide(&buf[..end]).into())
    })
}

/// 仅构造隔离测试使用的链接，让同一个测试程序回报不同参数及工作目录。
#[cfg(test)]
pub(super) fn probe_link(exe: &Path, dir: &Path, output: &Path, index: u32) -> Result<()> {
    let target = wide(exe)?;
    let folder = wide(dir)?;
    let file = wide(output)?;
    let icon =
        wide(&PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/shell32.dll"))?;
    let args: Vec<_> = format!("--exact win::shell::tests::probe --test-threads={index}")
        .encode_utf16()
        .chain([0])
        .collect();
    with_link(|link, persist| {
        // 安全：本测试创建的所有宽字符串均以零结尾，直到保存结束仍有效。
        unsafe {
            link.SetPath(PCWSTR(target.as_ptr()))?;
            link.SetWorkingDirectory(PCWSTR(folder.as_ptr()))?;
            link.SetArguments(PCWSTR(args.as_ptr()))?;
            link.SetIconLocation(PCWSTR(icon.as_ptr()), index as i32)?;
            link.SetShowCmd(windows::Win32::UI::WindowsAndMessaging::SW_HIDE)?;
            persist.Save(PCWSTR(file.as_ptr()), true)?;
        }
        Ok(())
    })
}

#[cfg(test)]
pub(super) fn check_icon(path: &Path, index: i32) -> Result<()> {
    let file = wide(path)?;
    with_link(|link, persist| {
        let mut buf = vec![0u16; 32768];
        let mut actual = 0;
        // 安全：在测试 STA 只读打开自建链接，图标路径及索引输出都可写。
        unsafe {
            persist.Load(PCWSTR(file.as_ptr()), STGM_READ)?;
            link.GetIconLocation(&mut buf, &mut actual)?;
        }
        assert_eq!(actual, index);
        assert!(
            String::from_utf16_lossy(&buf)
                .to_lowercase()
                .contains("shell32.dll")
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    /// 只允许临时目录中的专用测试副本在指定工作目录内生成回执。
    #[test]
    fn probe() {
        let exe = std::env::current_exe().unwrap();
        if exe.file_name().unwrap() != "DeskCaddyProbe.exe" {
            return;
        }
        let dir = std::env::current_dir().unwrap();
        assert_eq!(
            dir.canonicalize().unwrap(),
            exe.parent()
                .unwrap()
                .join("工作目录")
                .canonicalize()
                .unwrap()
        );
        for index in [1, 2] {
            if std::env::args().any(|s| s == format!("--test-threads={index}")) {
                std::fs::write(dir.join(format!("ok-{index}")), b"ok").unwrap();
                return;
            }
        }
        panic!("缺少测试参数");
    }
}
