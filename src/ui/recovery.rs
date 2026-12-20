//! 从独立备份选择版本，优先找回到安全的原目录。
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
    caption: Option<&'static str>,
    description: Option<String>,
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
        let title = self.caption.unwrap_or(if self.report {
            "找回结果"
        } else {
            "从备份找回"
        });
        let hint = if let Some(text) = &self.description {
            text.clone()
        } else if self.report {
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
            if self.report {
                // 报告自动换行且可复制，完整显示长路径、回退原因和重试提示。
                let content = self
                    .rows
                    .iter()
                    .map(|row| clean(row))
                    .collect::<Vec<_>>()
                    .join("\r\n\r\n");
                child(
                    w!("EDIT"),
                    &content,
                    11,
                    WS_BORDER
                        | WS_VSCROLL
                        | WS_TABSTOP
                        | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32),
                    8,
                    36,
                    394,
                    148,
                )?;
            } else {
                let style = LBS_MULTIPLESEL;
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
                // 依据当前 DPI 和最长行计算水平范围，完整路径不能被固定宽度截断。
                let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as usize;
                let width = self
                    .rows
                    .iter()
                    .map(|v| v.encode_utf16().count())
                    .max()
                    .unwrap_or(0);
                SendMessageW(
                    list,
                    LB_SETHORIZONTALEXTENT,
                    Some(WPARAM((width + 2) * 18 * dpi / 96)),
                    None,
                );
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
                child(w!("BUTTON"), "全选", 12, WS_TABSTOP, 8, 190, 45, 18)?;
                child(w!("BUTTON"), "清空选择", 13, WS_TABSTOP, 57, 190, 58, 18)?;
                child(w!("BUTTON"), "找回所选", 1, WS_TABSTOP, 244, 190, 95, 18)?;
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
                // 字体由对话框持有到子控件销毁；报告默认聚焦关闭按钮，避免全选遮盖正文。
                use windows::Win32::Graphics::Gdi::*;
                let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96);
                let font = CreateFontW(
                    -((14 * dpi / 96) as i32),
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    Default::default(),
                    Default::default(),
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Microsoft YaHei UI"),
                );
                if !font.0.is_null() {
                    if SetPropW(
                        hwnd,
                        w!("DeskCaddy.DialogFont"),
                        Some(windows::Win32::Foundation::HANDLE(font.0)),
                    )
                    .is_ok()
                    {
                        for id in [1, 2, 10, 11, 12, 13] {
                            SendDlgItemMessageW(
                                hwnd,
                                id,
                                WM_SETFONT,
                                WPARAM(font.0 as usize),
                                LPARAM(1),
                            );
                        }
                    } else {
                        let _ = DeleteObject(font.into());
                    }
                }
                if list.report
                    && let Ok(close) = GetDlgItem(Some(hwnd), 2)
                {
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(close));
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
                if list.report {
                    return 0;
                }
            }
            WM_NCDESTROY => {
                // 安全：仅释放本窗口创建的字体，子控件已经销毁。
                if let Ok(font) = RemovePropW(hwnd, w!("DeskCaddy.DialogFont")) {
                    let _ = windows::Win32::Graphics::Gdi::DeleteObject(
                        windows::Win32::Graphics::Gdi::HGDIOBJ(font.0),
                    );
                }
                return 0;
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
        caption: None,
        description: None,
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
        caption: None,
        description: None,
        rows: results(summary, damaged),
        selected: vec![],
        report: true,
        damaged: 0,
    };
    report.show()?;
    Ok(())
}

/// 同步报告由当前 STA 持有，支持换行和复制完整路径。
pub(crate) fn report(caption: &'static str, description: String, rows: Vec<String>) -> Result<()> {
    List {
        caption: Some(caption),
        description: Some(description),
        rows,
        selected: vec![],
        report: true,
        damaged: 0,
    }
    .show()?;
    Ok(())
}

/// 启动已持有单实例锁。先只读展示现场，用户第二次明确确认才允许切换。
pub(crate) fn damaged(paths: &Paths, error: &anyhow::Error) -> Result<bool> {
    let plan = crate::store::recovery_plan(paths)?;
    let mut rows = vec![format!("启动受限  {error:#}")];
    if let Some(file) = &plan.candidate {
        rows.push(format!("已验证候选快照  {}", file.display()));
    }
    rows.extend(plan.warnings.iter().cloned());
    rows.extend(plan.changes.iter().cloned());
    rows.extend(
        plan.evidence
            .iter()
            .map(|p| format!("待核对  {}", p.display())),
    );
    let hint = if plan.candidate.is_some() {
        "当前禁止移入、还原和删除。关闭此列表后可选择恢复。切换前将保留原库和日志，不移动文件。"
    } else {
        "没有可信快照，当前仅能核对文件和备份。请保留现场，连接原备份盘后重新启动。"
    };
    report("数据库恢复核对", hint.into(), rows)?;
    let Some(path) = &plan.candidate else {
        return Ok(false);
    };
    if !crate::ui::boxes::confirm_action(&format!(
        "确认从以下快照恢复数据库？\n{}\n需核对 {} 项文件变化。当前库和日志将保留在 Recovery 目录。",
        path.display(),
        plan.changes.len()
    )) {
        return Ok(false);
    }
    let archive = crate::store::restore_snapshot(paths, &plan, true)?;
    crate::win::host::notify_user(&format!(
        "已恢复快照，原库和日志保存在 {}",
        archive.display()
    ));
    Ok(true)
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
            caption: None,
            description: None,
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
