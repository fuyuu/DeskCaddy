//! 当前用户登录自启，仅在用户明确更改开关时提交。

use crate::session::{Paths, shell_path};
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
use windows::Win32::{Foundation::ERROR_FILE_NOT_FOUND, System::Registry::*};
use windows::core::{PCWSTR, w};

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: PCWSTR = w!("DeskCaddy");

/// 仅提供对本程序固定值的访问，不能由界面指定任意键名。
trait Registry {
    fn read(&mut self) -> Result<Option<String>>;
    fn write(&mut self, value: Option<&str>) -> Result<()>;
}
struct UserRun;
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // 安全：仅关闭本次成功打开的子键，不关闭预定义根键。
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

impl Registry for UserRun {
    fn read(&mut self) -> Result<Option<String>> {
        let mut raw = HKEY::default();
        // 安全：常量路径均以零结尾，查询不创建键，输出缓冲区容量按字节传递。
        unsafe {
            let result = RegOpenKeyExW(HKEY_CURRENT_USER, RUN, None, KEY_QUERY_VALUE, &mut raw);
            if result == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            result.ok()?;
            let key = Key(raw);
            let mut data = [0u16; 1024];
            let mut bytes = size_of_val(&data) as u32;
            let mut kind = REG_VALUE_TYPE::default();
            let result = RegQueryValueExW(
                key.0,
                NAME,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr().cast()),
                Some(&mut bytes),
            );
            if result == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            result.ok()?;
            ensure!(
                kind == REG_SZ && bytes.is_multiple_of(2),
                "同名登录项格式异常，保留原值"
            );
            let units = &data[..bytes as usize / 2];
            let value = units.strip_suffix(&[0]).context("同名登录项未正确结束")?;
            Ok(Some(String::from_utf16(value)?))
        }
    }

    fn write(&mut self, value: Option<&str>) -> Result<()> {
        let mut raw = HKEY::default();
        // 安全：只取得当前用户 Run 子键的设值权限，命令缓冲区在同步写入期间有效。
        unsafe {
            if let Some(command) = value {
                let bytes: Vec<u8> = command
                    .encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect();
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    RUN,
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut raw,
                    None,
                )
                .ok()?;
                let key = Key(raw);
                RegSetValueExW(key.0, NAME, None, REG_SZ, Some(&bytes)).ok()?;
            } else {
                RegOpenKeyExW(HKEY_CURRENT_USER, RUN, None, KEY_SET_VALUE, &mut raw).ok()?;
                let key = Key(raw);
                RegDeleteValueW(key.0, NAME).ok()?;
            }
        }
        Ok(())
    }
}

/// 完整路径作为唯一参数。保留中文与空格，不携带隔离目录或额外命令。
fn command(exe: &Path) -> Result<String> {
    let path = shell_path(exe)?;
    let name = path.to_str().context("程序路径无法编码")?;
    ensure!(!name.contains(['"', '\0']), "程序路径非法");
    let quoted = format!("\"{name}\"");
    ensure!(
        quoted.encode_utf16().count() <= 260,
        "程序路径过长，无法配置登录启动"
    );
    Ok(quoted)
}

fn enabled(reg: &mut impl Registry, cmd: &str) -> Result<bool> {
    match reg.read()? {
        None => Ok(false),
        Some(value) if value == cmd => Ok(true),
        _ => bail!("同名登录项不属于当前程序，已保留原值"),
    }
}

/// 先回读验证，再提交其他设置。回滚只撤销本次修改，保留其他程序的并发变更。
fn change(
    reg: &mut impl Registry,
    cmd: &str,
    want: bool,
    save: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let before = enabled(reg, cmd)?;
    if before == want {
        return save();
    }
    reg.write(want.then_some(cmd))
        .context("写入登录启动项失败")?;
    let result = (|| {
        ensure!(enabled(reg, cmd)? == want, "登录启动项回读不一致");
        save()
    })();
    if let Err(err) = result {
        let rollback = (|| -> Result<()> {
            if enabled(reg, cmd)? != before {
                reg.write(before.then_some(cmd))?;
            }
            ensure!(enabled(reg, cmd)? == before, "回滚后状态不一致");
            Ok(())
        })();
        return match rollback {
            Ok(()) => Err(err.context("已回滚登录启动设置")),
            Err(reason) => {
                Err(err.context(format!("登录项回滚未能确认，请检查系统设置。{reason:#}")))
            }
        };
    }
    Ok(())
}

/// None 表示隔离模式。开关表示注册表配置，系统启动应用列表仍可能禁止实际启动。
pub(crate) fn status(paths: &Paths) -> Result<Option<bool>> {
    if paths.is_sandbox() {
        return Ok(None);
    }
    Ok(Some(enabled(
        &mut UserRun,
        &command(&std::env::current_exe()?)?,
    )?))
}

/// 开关未经修改时完全跳过注册表，其他设置可独立保存。
pub(crate) fn apply(
    paths: &Paths,
    requested: Option<bool>,
    save: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Some(want) = requested else { return save() };
    ensure!(!paths.is_sandbox(), "隔离模式禁止配置系统自启");
    change(
        &mut UserRun,
        &command(&std::env::current_exe()?)?,
        want,
        save,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟注册表仅表示当前应用的值，不访问真实用户的启动配置。
    #[derive(Default)]
    struct Fake {
        value: Option<String>,
        writes: usize,
        fail_write: bool,
        fail_verify: bool,
    }
    impl Registry for Fake {
        fn read(&mut self) -> Result<Option<String>> {
            if self.fail_verify && self.writes == 1 {
                self.fail_verify = false;
                bail!("模拟一次回读失败");
            }
            Ok(self.value.clone())
        }
        fn write(&mut self, value: Option<&str>) -> Result<()> {
            self.writes += 1;
            if self.fail_write {
                bail!("模拟拒绝写入");
            }
            self.value = value.map(str::to_owned);
            Ok(())
        }
    }

    #[test]
    fn p23_startup_quote_toggle_and_ownership() -> Result<()> {
        let exe = Path::new(r"D:\中文 工具\DeskCaddy.exe");
        let cmd = command(exe)?;
        assert_eq!(cmd, "\"D:\\中文 工具\\DeskCaddy.exe\"");
        let mut fake = Fake::default();
        assert!(!enabled(&mut fake, &cmd)?);
        for flag in [false, true, true, false, false] {
            change(&mut fake, &cmd, flag, || Ok(()))?;
            assert_eq!(enabled(&mut fake, &cmd)?, flag);
        }
        assert_eq!(fake.writes, 2);
        fake.value = Some("其他应用".into());
        for flag in [true, false] {
            assert!(change(&mut fake, &cmd, flag, || Ok(())).is_err());
        }
        assert_eq!(fake.value.as_deref(), Some("其他应用"));
        Ok(())
    }

    #[test]
    fn p23_startup_rollback_and_sandbox() -> Result<()> {
        let cmd = command(Path::new(r"C:\测试\DeskCaddy.exe"))?;
        for mut fake in [
            Fake {
                fail_write: true,
                ..Default::default()
            },
            Fake {
                fail_verify: true,
                ..Default::default()
            },
        ] {
            assert!(change(&mut fake, &cmd, true, || panic!("失败不能提交配置")).is_err());
            assert_eq!(fake.value, None);
        }
        let mut fake = Fake {
            value: Some(cmd.clone()),
            ..Default::default()
        };
        assert!(change(&mut fake, &cmd, false, || bail!("模拟配置保存失败")).is_err());
        assert_eq!(fake.value, Some(cmd));
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        assert_eq!(status(&paths)?, None);
        assert!(apply(&paths, Some(true), || panic!("隔离模式不允许写入")).is_err());
        Ok(())
    }
}
