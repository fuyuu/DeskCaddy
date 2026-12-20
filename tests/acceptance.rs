//! 发布前只使用隔离目录、临时链接和测试程序，不执行任何链接。
use anyhow::{Context, Result};
use deskcaddy::{
    backup::{self, Decision},
    model::Base,
    restore,
    session::Paths,
    store, transfer,
};
use std::{fs, os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize, IPersistFile,
        },
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::PCWSTR,
};

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // 安全：在初始化成功的测试线程内，所有快捷方式接口已先释放。
        unsafe { CoUninitialize() }
    }
}

/// 同一个测试程序生成两个文件名相同、参数及工作目录各异的真实快捷方式。
fn sample(exe: &Path, dir: &Path, arg: &str) -> Result<Vec<u8>> {
    use windows::core::Interface;
    // ShellLink 接收普通盘符路径，文件系统操作继续使用规范化的隔离路径。
    let wide = |p: &Path| {
        let raw = p.as_os_str().encode_wide().collect::<Vec<_>>();
        raw.strip_prefix(&[92, 92, 63, 92])
            .unwrap_or(&raw)
            .iter()
            .copied()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let path = dir.join("同名.lnk");
    let (target, folder, output) = (wide(exe), wide(dir), wide(&path));
    let args: Vec<_> = arg.encode_utf16().chain([0]).collect();
    // 安全：仅在已初始化 STA 操作自建链接，宽字符数组在保存完成前存活。
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(target.as_ptr()))
            .context("设置样例目标")?;
        link.SetWorkingDirectory(PCWSTR(folder.as_ptr()))
            .context("设置工作目录")?;
        link.SetArguments(PCWSTR(args.as_ptr()))
            .context("设置启动参数")?;
        link.SetShowCmd(windows::Win32::UI::WindowsAndMessaging::SW_HIDE)?;
        link.cast::<IPersistFile>()?
            .Save(PCWSTR(output.as_ptr()), true)
            .context("保存隔离链接")?;
        let mut actual = [0u16; 128];
        link.GetArguments(&mut actual)?;
        assert_eq!(actual[..args.len()], args);
    }
    Ok(fs::read(path)?)
}

#[test]
fn p25_flow() -> Result<()> {
    // 安全：仅为本测试线程初始化一次 COM，守卫在所有返回路径释放。
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let _sta = Apartment;
    let root = tempfile::tempdir()?;
    let p = Paths::sandbox(root.path())?;
    let mut base = Base::default();
    let a = base.boxes[0].id.clone();
    let b = base.create_box("第二盒")?;
    let exe = p.documents.join("试用目标.exe");
    fs::copy(std::env::current_exe()?, &exe)?;
    let first = sample(&exe, &p.desktop, "--profile first")?;
    let second = sample(&exe, &p.public_desktop, "--profile second")?;
    assert_ne!(first, second);
    let personal = p.desktop.join("同名.lnk");
    let public = p.public_desktop.join("同名.lnk");
    // 模拟备份盘断开，取消后原件和索引均不得变更。
    base.backup = Some(p.documents.join("离线备份盘"));
    let mut prompted = false;
    assert!(
        transfer::import(&p, &mut base, &a, &personal, true, true, |_| {
            prompted = true;
            Decision::Cancel
        })
        .is_err()
    );
    assert!(prompted && base.boxes[0].items.is_empty());
    assert_eq!(fs::read(&personal)?, first);
    base.backup = None;
    let left = transfer::import(&p, &mut base, &a, &personal, true, true, |_| {
        Decision::Cancel
    })?;
    let right = transfer::import(&p, &mut base, &b, &public, true, true, |_| Decision::Cancel)?;
    assert!(left.moved && !right.moved && !personal.exists());
    base.reorder(&left.item_id, &b, 0, |next| store::save(&p, next))?;
    // 丢弃内存状态，改用磁盘索引。跨盒只改顺序，原分类仍在备份内。
    let mut loaded = store::load(&p)?.base;
    assert_eq!(loaded, base);
    let items = &loaded.boxes[1].items;
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, left.item_id);
    assert_eq!(items[1].id, right.item_id);
    assert_eq!(fs::read(store::item_path(&p, &items[0]))?, first);
    assert_eq!(fs::read(store::item_path(&p, &items[1]))?, second);
    let (records, bad) = backup::scan(&p, &p.backup)?;
    assert!(bad.is_empty() && records.len() == 2);
    assert!(records.iter().any(|r| r.box_id == a));
    assert!(records.iter().any(|r| r.box_id == b));
    // 同名冲突必须保留两份不同参数的完整文件，公共原件和独立备份也必须不变。
    let plan = restore::plan(&p, &loaded, None)?;
    assert_eq!(plan.counts.existing, 1);
    assert!(plan.conflicts.is_empty(), "跳过的副本不占用还原路径");
    // 公共原件仍在时必须显式确认才允许另存副本，默认操作不移除它。
    assert!(restore::one(&p, &mut loaded, &right.item_id).is_err());
    let result = restore::batch(&p, &mut loaded, &plan, |_| false);
    assert_eq!(result.skipped, vec!["同名.lnk"]);
    assert_eq!(loaded.boxes[1].items.len(), 1);
    let copy = restore::one_with(
        &p,
        &mut loaded,
        &right.item_id,
        restore::Policy::Original,
        true,
    )?;
    assert!(copy.renamed);
    assert_eq!(copy.path, p.desktop.join("同名 (2).lnk"));
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.saved, vec![personal.clone()]);
    assert_eq!(fs::read(&personal)?, first);
    assert_eq!(fs::read(p.desktop.join("同名 (2).lnk"))?, second);
    assert_eq!(fs::read(public)?, second);
    assert!(
        store::load(&p)?
            .base
            .boxes
            .iter()
            .all(|v| v.items.is_empty())
    );
    assert_eq!(backup::scan(&p, &p.backup)?, (records, vec![]));
    Ok(())
}

#[test]
fn db08_real_link_arguments_and_working_dir() -> Result<()> {
    // 安全：当前隔离测试线程只创建和读取自有 Shell 链接，不启动程序。
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let _sta = Apartment;
    let root = tempfile::tempdir()?;
    let p = Paths::sandbox(root.path())?;
    let mut b = Base::default();
    let owner = b.boxes[0].id.clone();
    let exe = p.documents.join("示例.exe");
    fs::copy(std::env::current_exe()?, &exe)?;
    let bytes = sample(&exe, &p.documents, "--profile Chinese")?;
    let path = p.documents.join("同名.lnk");
    let report = transfer::import(&p, &mut b, &owner, &path, true, true, |_| Decision::Cancel)?;
    fs::rename(&path, p.documents.join("原件留存.lnk"))?;
    let mut loaded = store::load(&p)?.base;
    let actual = restore::one(&p, &mut loaded, &report.item_id)?;
    assert_eq!(actual, path);
    // 对比完整 ShellLink 二进制，覆盖目标、参数、工作目录和显示方式。
    assert_eq!(fs::read(actual)?, bytes);
    assert!(store::load(&p)?.base.boxes[0].items.is_empty());
    Ok(())
}

/// 只允许临时副本为本次隔离实例写启动回执。
#[test]
#[ignore = "由双屏测试的隔离程序副本调用"]
fn launch_receipt() -> Result<()> {
    if std::env::current_exe()?.file_name().unwrap() == "DeskCaddyAcceptance.exe" {
        let dir = std::env::current_dir()?;
        assert_eq!(
            dir.canonicalize()?,
            std::env::current_exe()?
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("Desktop")
                .canonicalize()?
        );
        fs::write(dir.join("started.txt"), b"ok")?;
    }
    Ok(())
}

/// 使用两个真实显示器和独立的全屏编辑控件，不向用户应用发送键盘或鼠标输入。
#[test]
#[ignore = "需要双屏交互环境和 Shell 启动权限"]
fn p25_flow_native_screens() -> Result<()> {
    for resident in [true, false] {
        // 每次重新创建宿主时独立初始化 STA，等待上一轮正常退出。
        std::thread::spawn(move || screen_flow(resident))
            .join()
            .unwrap()?;
    }
    Ok(())
}

fn screen_flow(resident: bool) -> Result<()> {
    use deskcaddy::win::{
        host::{CONTROL, Host, WindowId, summon_token},
        monitor,
    };
    use std::time::{Duration, Instant};
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, RECT, WPARAM},
            UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
        },
        core::w,
    };
    let tmp = tempfile::tempdir()?;
    let p = Paths::sandbox(tmp.path())?;
    let mut base = Base {
        resident,
        hotkey: "Ctrl+Alt+Shift+F22".into(),
        ..Base::default()
    };
    let screens = monitor::enumerate();
    let primary = screens.iter().find(|s| s.primary).context("缺少主屏")?;
    let second = screens.iter().find(|s| !s.primary).context("缺少副屏")?;
    let id = base.create_box("折叠")?;
    base.boxes[1].layout.screen = second.id.clone();
    base.boxes[1].layout.collapsed = true;
    let exe = p.documents.join("DeskCaddyAcceptance.exe");
    fs::copy(std::env::current_exe()?, &exe)?;
    // 安全：仅在样例生成阶段初始化 COM，随后交由宿主接管。
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let sta = Apartment;
    sample(&exe, &p.desktop, "--exact launch_receipt --ignored")?;
    drop(sta);
    transfer::import(
        &p,
        &mut base,
        &id,
        &p.desktop.join("同名.lnk"),
        true,
        true,
        |_| Decision::Cancel,
    )?;
    let host = Host::launch(&p)?;
    let handles = [
        host.hwnd(WindowId(1)).unwrap(),
        host.hwnd(WindowId(2)).unwrap(),
    ];
    struct Editor(HWND);
    impl Drop for Editor {
        fn drop(&mut self) {
            // 安全：仅销毁本测试线程创建的编辑控件。
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    // 安全：所有窗口属于当前线程。只向隔离实例分发消息，不操作其他应用或修改前台焦点。
    unsafe {
        let b = primary.bounds;
        let _editor = Editor(CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("EDIT"),
            w!("DeskCaddy 验收"),
            WS_POPUP | WS_VISIBLE | WINDOW_STYLE(ES_MULTILINE as u32),
            b.left,
            b.top,
            b.width(),
            b.height(),
            None,
            None,
            None,
            None,
        )?);
        let frame = |h| {
            let mut r = RECT::default();
            GetWindowRect(h, &mut r).unwrap();
            (r.left, r.top, r.right, r.bottom)
        };
        let before = handles.map(frame);
        for (screen, h) in [primary, second].into_iter().zip(handles) {
            let (left, top, right, bottom) = frame(h);
            assert!(screen.work.contains(&monitor::Rect {
                left,
                top,
                right,
                bottom
            }));
            assert_eq!(IsWindowVisible(h).as_bool(), resident);
        }
        eprintln!(
            "常驻 {resident}，双屏 DPI {:?}",
            handles.map(|h| GetDpiForWindow(h))
        );
        host.send(CONTROL, WM_HOTKEY, WPARAM(1), LPARAM(0));
        assert!(summon_token().is_some());
        let click = |x, y| {
            let pos = LPARAM(((y << 16) | x) as isize);
            host.send(WindowId(2), WM_LBUTTONDOWN, WPARAM(1), pos);
            host.send(WindowId(2), WM_LBUTTONUP, WPARAM(0), pos);
        };
        let pump = || {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        click(20, 12);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(450) {
            pump();
        }
        assert_ne!(handles.map(frame), before);
        let dpi = GetDpiForWindow(handles[1]) as i32;
        click(44 * dpi / 96, 60 * dpi / 96);
        let receipt = p.desktop.join("started.txt");
        while (summon_token().is_some() || !receipt.exists())
            && start.elapsed() < Duration::from_secs(12)
        {
            pump();
        }
        assert_eq!(fs::read(receipt)?, b"ok");
        assert_eq!(summon_token(), None);
        assert_eq!(handles.map(frame), before);
        for h in handles {
            assert_eq!(IsWindowVisible(h).as_bool(), resident);
        }
    }
    assert_eq!(store::load(&p)?.base, base);
    Ok(())
}

#[test]
fn panel_compact_theme_controls() {
    // 对照原生资源核对主题按钮命中区，避免覆盖左侧说明或下方滑块。
    let rc = include_str!("../assets/DeskCaddy.rc");
    let mut end = 310;
    for id in [121, 120, 122] {
        let line = rc
            .lines()
            .find(|s| s.contains(&format!(", {id}, \"Button\"")))
            .unwrap();
        let bounds: Vec<i32> = line
            .split(',')
            .skip(4)
            .map(|v| v.trim().parse().unwrap())
            .collect();
        let [x, y, w, h] = bounds[..] else {
            panic!("控件坐标缺失")
        };
        assert!(
            x >= end && y >= 66 && y + h <= 90 && w >= 40 && h >= 16 && x + w <= 460,
            "{line}"
        );
        end = x + w + 2;
    }
}
