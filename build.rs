use std::{env, path::PathBuf, process::Command};

fn main() {
    // 直接把多尺寸图标链接进程序，移动 exe 后仍可加载窗口和托盘图标。
    println!("cargo:rerun-if-changed=assets/DeskCaddy.rc");
    println!("cargo:rerun-if-changed=assets/DeskCaddy.ico");
    println!("cargo:rerun-if-env-changed=RC");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("DeskCaddy.res");
    // 普通终端未加载 VS 环境时，从 Windows SDK 的版本目录定位资源编译器。
    let rc = env::var_os("RC")
        .map(PathBuf::from)
        .or_else(|| {
            let root = PathBuf::from(env::var_os("ProgramFiles(x86)")?).join("Windows Kits/10/bin");
            root.read_dir()
                .ok()?
                .flatten()
                .map(|e| e.path().join("x64/rc.exe"))
                .filter(|p| p.is_file())
                .max()
        })
        .unwrap_or_else(|| "rc.exe".into());
    let status = Command::new(rc)
        .args(["/nologo", "/fo"])
        .arg(&output)
        .arg("assets/DeskCaddy.rc")
        .status()
        .expect("找不到 Windows SDK 资源编译器，请设置 RC 路径");
    assert!(status.success(), "编译 DeskCaddy 图标失败");
    println!("cargo:rustc-link-arg={}", output.display());
}
