//! 从独立备份选择版本并找回到个人桌面。
use crate::{
    backup::{self, Record},
    restore,
    session::Paths,
    win::shell,
};
use anyhow::{Result, ensure};
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::Win32::{
    Foundation::{ERROR_CANCELLED, FILETIME, HWND, LPARAM, RECT, SYSTEMTIME, WPARAM},
    System::{
        Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    },
    UI::{
        Shell::{
            FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
            FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
        },
        WindowsAndMessaging::*,
    },
};
use windows::core::{PCWSTR, w};

/// 每次独立选择根目录，关闭选择器等同于取消，不覆盖已配置的备份目录。
fn choose_root() -> Result<Option<PathBuf>> {
    // 安全：当前宿主已初始化 OLE，在同一 STA 使用并释放选择器和系统返回的路径。
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("选择包含备份记录的根目录"))?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_PICKFOLDERS
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_DONTADDTORECENT,
        )?;
        if let Err(err) = dialog.Show(None) {
            if err.code() == windows::core::HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(err.into());
        }
        let ptr = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = OsString::from_wide(ptr.as_wide());
        CoTaskMemFree(Some(ptr.0.cast()));
        Ok(Some(path.into()))
    }
}

/// 备份保存的是 Unix 毫秒，预览换算为当前电脑本地时间。
fn local_time(ms: u64) -> String {
    let Some(ticks) = ms
        .checked_mul(10000)
        .and_then(|n| n.checked_add(116444736000000000))
    else {
        return "时间未知".into();
    };
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // 安全：输入文件时间结构及两个输出均在调用期间有效，空时区表示本机时区。
    unsafe {
        if FileTimeToSystemTime(&file, &mut utc).is_err()
            || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err()
        {
            return "时间未知".into();
        }
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    )
}

/// 只读链接中保存的本地目标，不执行、搜索或访问网址、网络共享及沙箱外路径。
fn target_status(paths: &Paths, record: &Record) -> &'static str {
    if record
        .path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("url"))
    {
        return "网址未访问";
    }
    let Ok(path) = shell::link_target(&record.path) else {
        return "目标未核实";
    };
    if !matches!(path.components().next(),Some(std::path::Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_)|std::path::Prefix::VerbatimDisk(_)))
    {
        return "目标未核实";
    }
    match paths.checked_path(&path).and_then(|p| Ok(p.try_exists()?)) {
        Ok(false) => "目标失效，仍可找回",
        Ok(true) => "目标存在",
        Err(_) => "目标未核实",
    }
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn preview(paths: &Paths, records: &[Record]) -> Vec<String> {
    records
        .iter()
        .map(|r| {
            format!(
                "{}    {}    {}    {}    [{}]",
                local_time(r.created_ms),
                target_status(paths, r),
                clean(&r.box_name),
                clean(&r.name),
                &r.operation_id[..8]
            )
        })
        .collect()
}

/// 动态对话框模板后跟空菜单、默认窗口类、空标题，系统要求起始地址按 DWORD 对齐。
#[repr(C, align(4))]
struct Template {
    header: DLGTEMPLATE,
    extra: [u16; 3],
}

struct List {
    rows: Vec<String>,
    selected: Vec<usize>,
    report: bool,
    damaged: usize,
}

impl List {
    fn show(&mut self) -> Result<bool> {
        let template = Template {
            header: DLGTEMPLATE {
                style: (WS_POPUP | WS_CAPTION | WS_SYSMENU).0
                    | DS_CENTER as u32
                    | DS_MODALFRAME as u32,
                cx: 410,
                cy: 216,
                ..Default::default()
            },
            extra: [0; 3],
        };
        // 安全：模态调用返回之前模板和列表均存活，回调只在本线程访问列表。
        let result = unsafe {
            DialogBoxIndirectParamW(
                None,
                &template.header,
                None,
                Some(proc),
                LPARAM(self as *mut Self as isize),
            )
        };
        ensure!(result >= 0, "无法创建备份预览窗口");
        Ok(result == 1)
    }

    fn init(&self, hwnd: HWND) -> Result<()> {
        let title = if self.report {
            "找回结果"
        } else {
            "从备份找回"
        };
        let hint = if self.report {
            "下列为成功、跳过、损坏及失败清单。原始备份和收纳盒均保留。".to_owned()
        } else {
            format!(
                "可选 {} 项，损坏 {} 项。单击可多选。按原分类、时间、文件名排列。\n仅找回可信来源的链接。校验只能确认内容一致，不能证明来源可信。",
                self.rows.len(),
                self.damaged
            )
        };
        // 安全：所有控件归本模态窗口所有，字符串在同步创建或发送时保持有效。
        unsafe {
            let caption: Vec<u16> = format!("DeskCaddy · {title}")
                .encode_utf16()
                .chain([0])
                .collect();
            SetWindowTextW(hwnd, PCWSTR(caption.as_ptr()))?;
            let child = |class: PCWSTR,
                         label: &str,
                         id: usize,
                         style: WINDOW_STYLE,
                         x,
                         y,
                         width,
                         height|
             -> Result<HWND> {
                let text: Vec<u16> = label.encode_utf16().chain([0]).collect();
                let mut area = RECT {
                    left: x,
                    top: y,
                    right: x + width,
                    bottom: y + height,
                };
                MapDialogRect(hwnd, &mut area)?;
                Ok(CreateWindowExW(
                    Default::default(),
                    class,
                    PCWSTR(text.as_ptr()),
                    style | WS_CHILD | WS_VISIBLE,
                    area.left,
                    area.top,
                    area.right - area.left,
                    area.bottom - area.top,
                    Some(hwnd),
                    Some(HMENU(id as _)),
                    None,
                    None,
                )?)
            };
            child(w!("STATIC"), &hint, 10, WINDOW_STYLE(0), 8, 6, 394, 29)?;
            let style = if self.report {
                LBS_NOSEL
            } else {
                LBS_MULTIPLESEL
            };
            let list = child(
                w!("LISTBOX"),
                "",
                11,
                WS_BORDER
                    | WS_VSCROLL
                    | WS_HSCROLL
                    | WS_TABSTOP
                    | WINDOW_STYLE((style | LBS_NOINTEGRALHEIGHT) as u32),
                8,
                36,
                394,
                148,
            )?;
            SendMessageW(list, LB_SETHORIZONTALEXTENT, Some(WPARAM(6000)), None);
            for row in &self.rows {
                let text: Vec<u16> = clean(row).encode_utf16().chain([0]).collect();
                ensure!(
                    SendMessageW(
                        list,
                        LB_ADDSTRING,
                        None,
                        Some(LPARAM(text.as_ptr() as isize))
                    )
                    .0 >= 0,
                    "预览列表写入失败"
                );
            }
            if !self.report {
                child(w!("BUTTON"), "全选", 12, WS_TABSTOP, 8, 190, 45, 18)?;
                child(w!("BUTTON"), "清空选择", 13, WS_TABSTOP, 57, 190, 58, 18)?;
                child(
                    w!("BUTTON"),
                    "找回所选到桌面",
                    1,
                    WS_TABSTOP,
                    244,
                    190,
                    95,
                    18,
                )?;
            }
            child(
                w!("BUTTON"),
                if self.report { "关闭" } else { "取消" },
                2,
                WS_TABSTOP,
                344,
                190,
                58,
                18,
            )?;
        }
        Ok(())
    }
}

/// 对话框仅保留本次调用的状态指针，选择记录以行号关联，同名版本互不覆盖。
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    // 安全：WM_INITDIALOG 的参数由 List::show 提供，窗口销毁前一直有效。
    unsafe {
        match msg {
            WM_INITDIALOG => {
                // Win32 的绑定接收 i32，Win64 接收 isize，都与当前进程指针等宽。
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, l.0 as _);
                let list = &*(l.0 as *const List);
                if list.init(hwnd).is_err() {
                    let _ = EndDialog(hwnd, -1);
                    return 1;
                }
                // 隔离窗口测试仅向本次对话框发送选择与确认，不模拟全局鼠标输入。
                #[cfg(test)]
                if tests::AUTO.get() {
                    if !list.report {
                        SendDlgItemMessageW(hwnd, 11, LB_SETSEL, WPARAM(1), LPARAM(1));
                    }
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_COMMAND,
                        WPARAM(if list.report { 2 } else { 1 }),
                        LPARAM(0),
                    );
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            WM_CLOSE => {
                let _ = EndDialog(hwnd, 0);
            }
            WM_COMMAND => match w.0 as u16 {
                2 => {
                    let _ = EndDialog(hwnd, 0);
                }
                12 | 13 => {
                    SendDlgItemMessageW(
                        hwnd,
                        11,
                        LB_SETSEL,
                        WPARAM(usize::from(w.0 as u16 == 12)),
                        LPARAM(-1),
                    );
                }
                1 => {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut List;
                    if ptr.is_null() {
                        return 0;
                    }
                    let len = (*ptr).rows.len();
                    let selected: Vec<_> = (0..len)
                        .filter(|&i| {
                            SendDlgItemMessageW(hwnd, 11, LB_GETSEL, WPARAM(i), LPARAM(0)).0 > 0
                        })
                        .collect();
                    if selected.is_empty() {
                        return 1;
                    }
                    (*ptr).selected = selected;
                    let _ = EndDialog(hwnd, 1);
                }
                _ => return 0,
            },
            _ => return 0,
        }
    }
    1
}

fn results(summary: restore::Recovery, damaged: Vec<PathBuf>) -> Vec<String> {
    let mut rows = vec![format!(
        "成功 {} 项    跳过 {} 项    损坏 {} 项    失败 {} 项",
        summary.saved.len(),
        summary.skipped.len(),
        damaged.len(),
        summary.failed.len()
    )];
    rows.extend(
        summary
            .saved
            .iter()
            .map(|p| format!("成功    {}", p.display())),
    );
    rows.extend(summary.skipped.iter().map(|s| format!("跳过    {s}")));
    rows.extend(damaged.iter().map(|p| format!("损坏    {}", p.display())));
    rows.extend(summary.failed.iter().map(|s| format!("失败    {s}")));
    rows
}

/// 预览和恢复都不依赖原配置。关闭预览即取消，损坏目录只进入报告。
pub(crate) fn open(paths: &Paths) -> Result<()> {
    let Some(root) = choose_root()? else {
        return Ok(());
    };
    let (records, damaged) = backup::scan(paths, &root)?;
    let mut list = List {
        rows: preview(paths, &records),
        selected: vec![],
        report: false,
        damaged: damaged.len(),
    };
    if !records.is_empty() && !list.show()? {
        return Ok(());
    }
    let summary = restore::recover_selected(paths, &records, &list.selected)?;
    let mut report = List {
        rows: results(summary, damaged),
        selected: vec![],
        report: true,
        damaged: 0,
    };
    report.show()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Base, transfer};
    use std::fs;
    thread_local! {pub(super) static AUTO:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}

    /// 实际创建模态列表，核对选择第二行不会连带选择同名的第一行。
    #[test]
    fn p21_recover_dialog_selection() -> Result<()> {
        let mut list = List {
            rows: vec!["版本一  相同.lnk".into(), "版本二  相同.lnk".into()],
            selected: vec![],
            report: false,
            damaged: 1,
        };
        AUTO.set(true);
        assert!(list.show()?);
        assert_eq!(list.selected, [1]);
        list.report = true;
        assert!(!list.show()?);
        AUTO.set(false);
        Ok(())
    }

    /// 仅生成指向隔离样例的链接，移走程序后可提示失效并原样恢复。
    #[test]
    fn p21_recover_missing_target_and_report() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        let exe = paths.documents.join("已移走.exe");
        fs::write(&exe, b"sample")?;
        let link = paths.desktop.join("测试.lnk");
        shell::save_program_link(&exe, &link)?;
        let original = fs::read(&link)?;
        transfer::import(&paths, &mut base, &id, &link, true, true, |_| {
            backup::Decision::Cancel
        })?;
        fs::rename(&exe, paths.documents.join("不再可用"))?;
        let (records, _) = backup::scan(&paths, &paths.backup)?;
        let lines = preview(&paths, &records);
        assert!(lines[0].contains("目标失效"), "{lines:?}");
        assert!(lines[0].contains("测试.lnk") && lines[0].contains("常用"));
        assert!(!link.exists());
        let recovered = restore::recover_selected(&paths, &records, &[0])?;
        assert_eq!(fs::read(link)?, original);
        let rows = results(recovered, vec![paths.backup.join("损坏项")]);
        assert!(rows[0].contains("成功 1 项") && rows[0].contains("损坏 1 项"));
        Ok(())
    }
}
