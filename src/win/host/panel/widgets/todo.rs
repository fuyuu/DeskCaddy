//! 清单独立于布局。仅显式提交时写入，翻页和日期刷新都不改库。
use super::*;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Item {
    title: String,
    due: String,
    done: bool,
}
thread_local! {
 static ITEMS:RefCell<Vec<Item>>=const{RefCell::new(Vec::new())};
 static EDITOR:Cell<Option<HWND>>=const{Cell::new(None)};
 static PAGE:Cell<usize>=const{Cell::new(0)};
}

// 固定宽度的本地公历日期可直接比较，无需换算 UTC 或夏令时。
pub(super) fn valid(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.len() != 10
        || !s.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return false;
    }
    let y = s[..4].parse::<u32>().unwrap();
    let m = s[5..7].parse::<usize>().unwrap();
    let d = s[8..].parse::<u32>().unwrap();
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    y > 0
        && m <= 12
        && d > 0
        && d <= [
            0,
            31,
            28 + u32::from(leap),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ][m]
}
impl Item {
    fn label(&self, today: &str) -> &str {
        if self.done {
            "已完成"
        } else if self.due.is_empty() {
            ""
        } else if self.due == today {
            "今天到期"
        } else if self.due.as_str() < today {
            "已逾期"
        } else {
            &self.due
        }
    }
    fn urgent(&self, today: &str) -> bool {
        !self.done && !self.due.is_empty() && self.due.as_str() <= today
    }
}

#[test]
fn todo_dates() {
    for s in ["", "2000-02-29", "2024-02-29", "2025-12-31"] {
        assert!(valid(s))
    }
    for s in [
        "1900-02-29",
        "2023-02-29",
        "2025-04-31",
        "2025-01-00",
        "2025-13-01",
        "0000-01-01",
        "2025-1-1",
        "日期日期",
    ] {
        assert!(!valid(s))
    }
    let mut i = Item {
        title: String::new(),
        due: "2025-01-01".into(),
        done: false,
    };
    assert_eq!(i.label("2024-12-31"), "2025-01-01");
    assert_eq!(i.label("2025-01-01"), "今天到期");
    assert_eq!(i.label("2025-01-02"), "已逾期");
    i.done = true;
    assert!(!i.urgent("2025-01-02"));
    assert_eq!(i.label("2025-01-02"), "已完成");
}

pub(super) fn load() -> Result<()> {
    use rusqlite::OptionalExtension;
    let raw = crate::db::Database::reader(&note::paths()?)?
        .query_row(
            "SELECT value FROM settings WHERE key='plugin_todo_items'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let list: Vec<Item> = serde_json::from_str(raw.as_deref().unwrap_or("[]"))?;
    anyhow::ensure!(list.iter().all(|i| valid(&i.due)), "待办日期无效");
    ITEMS.replace(list);
    PAGE.set(0);
    Ok(())
}
fn commit(list: Vec<Item>, page: usize) -> Result<()> {
    crate::db::delta::write(&note::paths()?, |tx| {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES('plugin_todo_items',?,0,CAST(unixepoch('subsec')*1000 AS INTEGER)) ON CONFLICT(key) DO UPDATE SET value=excluded.value,value_type=0,updated_at=excluded.updated_at",[serde_json::to_string(&list)?])?;
        Ok(())
    })?;
    PAGE.set(page.min(list.len().saturating_sub(1) / 4));
    ITEMS.replace(list);
    Ok(())
}

pub(in crate::win::host::panel) struct View {
    pub rows: Vec<(bool, String, String, bool)>,
    pub heading: String,
    pub pages: String,
}
pub(super) fn preview() -> View {
    View {
        heading: "待办清单".into(),
        rows: vec![
            (false, "整理文件".into(), "今天到期".into(), true),
            (true, "查看日程".into(), "已完成".into(), false),
        ],
        pages: "1 / 1".into(),
    }
}
pub(super) fn view() -> View {
    // 安全：系统按值返回当前本地时间。
    let t = unsafe { GetLocalTime() };
    let date = format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay);
    ITEMS.with_borrow(|list| {
        let n = list.iter().filter(|i| i.urgent(&date)).count();
        View {
            heading: if n == 0 {
                "待办清单".into()
            } else {
                format!("待办清单    ·    {n} 项到期或逾期")
            },
            rows: list
                .iter()
                .skip(PAGE.get() * 4)
                .take(4)
                .map(|i| {
                    (
                        i.done,
                        i.title.clone(),
                        i.label(&date).into(),
                        i.urgent(&date),
                    )
                })
                .collect(),
            pages: format!("{} / {}", PAGE.get() + 1, list.len().div_ceil(4).max(1)),
        }
    })
}

pub(super) fn click(h: HWND, l: LPARAM) -> Result<()> {
    // 安全：点击坐标来自本窗口客户区，编辑器归本线程持有。
    unsafe {
        let mut r = windows::Win32::Foundation::RECT::default();
        GetClientRect(h, &mut r)?;
        let x = l.0 as i16 as i32 * 320 / r.right.max(1);
        let y = (l.0 >> 16) as i16 as i32 * 320 / r.right.max(1);
        if y < 45 || x < 12 || x > 308 {
            return Ok(());
        }
        if let Some(popup) = EDITOR.get() {
            let _ = SetForegroundWindow(popup);
            return Ok(());
        }
        let mut list = ITEMS.with_borrow(Clone::clone);
        let page = PAGE.get();
        let index = if y >= 185 {
            if x >= 135 {
                PAGE.set(if x < 210 {
                    page.saturating_sub(1)
                } else {
                    (page + 1).min(list.len().saturating_sub(1) / 4)
                });
                return paint::widget(h, None, values(TODO));
            }
            list.len()
        } else {
            let i = page * 4 + ((y - 45) / 35) as usize;
            if i >= list.len() {
                return Ok(());
            }
            if x < 53 {
                list[i].done = !list[i].done;
                commit(list, page)?;
                return paint::widget(h, None, values(TODO));
            }
            i
        };
        let d = CreateDialogParamW(
            Some(instance()),
            PCWSTR(108usize as _),
            Some(h),
            Some(editor),
            LPARAM(index as isize),
        )?;
        if let Some(i) = list.get(index) {
            SetDlgItemTextW(d, 311, &HSTRING::from(&i.title))?;
            SetDlgItemTextW(d, 312, &HSTRING::from(&i.due))?;
        } else {
            let _ = ShowWindow(GetDlgItem(Some(d), 313)?, SW_HIDE);
        }
        let _ = ShowWindow(d, SW_SHOW);
        let _ = SetForegroundWindow(d);
        let _ =
            windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(GetDlgItem(Some(d), 311)?));
    }
    Ok(())
}

fn apply(d: HWND, delete: bool) -> Result<()> {
    // 安全：同步读取当前对话框，长度包含 UTF-16 终止符。
    let read = |id| -> Result<String> {
        unsafe {
            let h = GetDlgItem(Some(d), id)?;
            let mut buf = vec![0; GetWindowTextLengthW(h) as usize + 1];
            let n = GetWindowTextW(h, &mut buf) as usize;
            anyhow::ensure!(n + 1 == buf.len(), "读取失败");
            Ok(String::from_utf16(&buf[..n])?.trim().to_owned())
        }
    };
    // 安全：初始化时只保存索引，不持有跨消息引用。
    let index = unsafe { GetWindowLongPtrW(d, GWLP_USERDATA) } as usize;
    let mut list = ITEMS.with_borrow(Clone::clone);
    if delete {
        anyhow::ensure!(index < list.len(), "事项不存在");
        list.remove(index);
    } else {
        let title = read(311)?;
        let due = read(312)?;
        anyhow::ensure!(!title.is_empty(), "请填写事项");
        anyhow::ensure!(valid(&due), "请填写有效日期（YYYY-MM-DD）或留空");
        if let Some(i) = list.get_mut(index) {
            i.title = title;
            i.due = due;
        } else {
            list.push(Item {
                title,
                due,
                done: false,
            });
        }
    }
    commit(list, index / 4)
}

unsafe extern "system" fn editor(d: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    // 安全：只响应本线程对话框生命周期及同步按钮消息。
    unsafe {
        match msg {
            WM_INITDIALOG => {
                EDITOR.set(Some(d));
                // LPARAM 与窗口数据等宽，按目标架构匹配 Win32 绑定。
                SetWindowLongPtrW(d, GWLP_USERDATA, l.0 as _);
                1
            }
            WM_DESTROY => {
                EDITOR.set(None);
                0
            }
            WM_COMMAND if matches!(w.0 as u16, 1 | 313) => {
                if let Err(e) = apply(d, w.0 as u16 == 313) {
                    MessageBoxW(
                        Some(d),
                        &HSTRING::from(format!("{e:#}")),
                        w!("待办未保存"),
                        MB_ICONWARNING,
                    );
                } else {
                    let _ = DestroyWindow(d);
                    if let Some(h) = slots()[TODO] {
                        let _ = paint::widget(h, None, values(TODO));
                    }
                }
                1
            }
            _ if msg == WM_CLOSE || (msg == WM_COMMAND && w.0 as u16 == 2) => {
                let _ = DestroyWindow(d);
                1
            }
            _ => 0,
        }
    }
}
