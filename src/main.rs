//! DeskCaddy 启动入口。
//!
//! 读取配置后为每个收纳盒创建窗口，交给宿主的消息循环运行；
//! 已有实例在跑时不重复启动，而是请求它显示全部界面，避免隐藏后没有入口。
//! 无参数使用当前用户目录，显式 --sandbox 使用独立测试目录。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{Context, Result};
use deskcaddy::session::Paths;
use deskcaddy::win::host::Host;

fn main() {
    if let Err(err) = run() {
        let message = format!(
            "启动失败：{err:#}\n用法：deskcaddy [--panel] [--sandbox <目录> | --preview <目录>]"
        );
        eprintln!("{message}");
        #[cfg(not(debug_assertions))]
        {
            use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
            use windows::core::{PCWSTR, w};
            let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
            // 安全：发布版没有控制台，使用同步弹窗展示仍存活的错误文本。
            unsafe {
                MessageBoxW(
                    None,
                    PCWSTR(text.as_ptr()),
                    w!("DeskCaddy"),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // 跳过程序名，未知参数和不完整的隔离参数均拒绝启动。
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // 桌面快捷方式显式请求控制面板，普通启动和登录启动继续沿用常驻偏好。
    let panel = args.first().is_some_and(|a| a == "--panel");
    if panel {
        args.remove(0);
    }
    let paths = Paths::parse(args)?;

    // 单实例：已有实例时把它的界面唤出来，本次直接退出。
    let launched = if panel {
        Host::launch_panel_or_notify(&paths)?
    } else {
        Host::launch_or_notify(&paths)?
    };
    let Some(mut host) = launched else {
        println!("已有实例在运行，已发送显示请求");
        return Ok(());
    };
    if paths.is_sandbox() {
        println!("隔离模式已启用，根目录：{}", paths.root().display());
    }

    if panel {
        host.show_panel()?;
    }
    let code = host.run().context("消息循环异常退出")?;
    println!("消息循环已退出，退出码 {code}");
    // 宿主在此处析构，退出前保存配置并反向释放全部组件。
    drop(host);
    println!("全部组件已释放");
    Ok(())
}
