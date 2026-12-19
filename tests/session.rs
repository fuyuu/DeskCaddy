use deskcaddy::session::Paths;
use tempfile::tempdir;

// 验证所有目录都只属于本次测试，确保错误路径会被断言发现。
#[test]
fn p01_session() {
    let root = tempdir().unwrap();
    let paths = Paths::sandbox(root.path()).unwrap();
    let dir = root.path().canonicalize().unwrap();
    let all = [
        &paths.desktop,
        &paths.public_desktop,
        &paths.documents,
        &paths.data,
        &paths.backup,
    ];
    for (i, path) in all.iter().enumerate() {
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert!(path.is_dir());
        assert!(!all[..i].contains(path));
    }
    let mut invalid = paths.clone();
    invalid.data = dir.join("..");
    assert!(invalid.check().is_err());
    invalid.data = paths.desktop.clone();
    assert!(invalid.check().is_err());
    assert!(Paths::parse(["--sandbox"].map(Into::into)).is_err());
    assert!(Paths::parse(["--sandbox", ""].map(Into::into)).is_err());
}

/// 由第二个真实进程通过启动入口通知已存在的隔离宿主，禁止使用无参数启动。
#[test]
fn p23_startup_second_process() -> anyhow::Result<()> {
    use deskcaddy::win::host::{Host, WM_SHOW_ALL};
    use std::os::windows::process::CommandExt;
    use windows::Win32::UI::WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW};
    let dir = tempdir()?;
    let root = dir.path().join("中文 目录");
    let paths = Paths::sandbox(&root)?;
    let host = Host::start(paths.root())?;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_deskcaddy"))
        .arg("--sandbox")
        .arg(&root)
        .creation_flags(0x08000000)
        .spawn()?;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut received = false;
    loop {
        let mut msg = MSG::default();
        // 安全：只从当前线程取本次宿主的唤起消息，不操作桌面窗口。
        received |= unsafe {
            PeekMessageW(
                &mut msg,
                host.control(),
                WM_SHOW_ALL,
                WM_SHOW_ALL,
                PM_REMOVE,
            )
        }
        .as_bool();
        if let Some(status) = child.try_wait()? {
            assert!(status.success());
            break;
        }
        if std::time::Instant::now() >= until {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("第二实例未及时退出");
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert!(received);
    assert!(!paths.data.join("state.json").exists());
    Ok(())
}
