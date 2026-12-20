//! 本地公历倒计时。场景只控制显示，事件独立保存在 settings。
use super::*;
use rusqlite::OptionalExtension;
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Event {
    name: String,
    date: String,
}
thread_local! {
 static EVENT:RefCell<Option<Event>>=const{RefCell::new(None)};
 pub(super) static EDIT:Cell<Option<HWND>>=const{Cell::new(None)};
}

// 以 3 月为年首，将闰日移至年末。只减日序，避免夏令时造成一天偏差。
fn day(date: &str) -> Option<i32> {
    if date.is_empty() || !todo::valid(date) {
        return None;
    }
    let mut y = date[..4].parse::<i32>().ok()?;
    let m = date[5..7].parse::<i32>().ok()?;
    let d = date[8..].parse::<i32>().ok()?;
    y -= i32::from(m <= 2);
    Some(365 * y + y / 4 - y / 100 + y / 400 + (153 * ((m + 9) % 12) + 2) / 5 + d)
}
fn status(date: &str, today: &str) -> Option<String> {
    let n = day(date)? - day(today)?;
    Some(match n.cmp(&0) {
        std::cmp::Ordering::Equal => "今天到期".into(),
        std::cmp::Ordering::Less => format!("已过 {} 天", -n),
        _ => format!("还有 {n} 天"),
    })
}
impl Event {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.name.trim().is_empty() && self.name.chars().count() <= 40,
            "请输入 1 至 40 个字符的名称"
        );
        anyhow::ensure!(day(&self.date).is_some(), "请填写有效日期 YYYY-MM-DD");
        Ok(())
    }
}
pub(super) fn load() -> Result<()> {
    let raw: Option<String> = crate::db::Database::reader(&note::paths()?)?
        .query_row(
            "SELECT value FROM settings WHERE key='plugin_countdown_event'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let event: Option<Event> = raw.as_deref().map(serde_json::from_str).transpose()?;
    if let Some(e) = &event {
        e.validate()?;
    }
    EVENT.replace(event);
    Ok(())
}
pub(super) fn view() -> [String; 3] {
    // 安全：按值读取系统本地时间，不修改时钟。
    let t = unsafe { GetLocalTime() };
    let today = format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay);
    EVENT.with_borrow(|e| match e {
        Some(e) => [
            e.name.clone(),
            status(&e.date, &today).unwrap_or_else(|| "日期无效".into()),
            format!("{}   ·   点击编辑", e.date),
        ],
        None => [
            "倒计时".into(),
            "点击设置日期".into(),
            "考试  ·  生日  ·  纪念日".into(),
        ],
    })
}
pub(super) fn open(h: HWND) -> Result<()> {
    // 安全：编辑框归当前线程组件所有，窗口销毁时清除缓存句柄。
    unsafe {
        if let Some(d) = EDIT.get() {
            let _ = SetForegroundWindow(d);
            return Ok(());
        }
        let d = CreateDialogParamW(
            Some(instance()),
            PCWSTR(110usize as _),
            Some(h),
            Some(editor),
            LPARAM(0),
        )?;
        EDIT.set(Some(d));
        if let Some(e) = EVENT.with_borrow(Clone::clone) {
            SetDlgItemTextW(d, 331, &HSTRING::from(e.name))?;
            SetDlgItemTextW(d, 332, &HSTRING::from(e.date))?;
        }
        let _ = ShowWindow(d, SW_SHOW);
        let _ = SetForegroundWindow(d);
    }
    Ok(())
}
fn save(d: HWND) -> Result<()> {
    // 安全：仅同步读取本线程编辑框，拒绝截断输入。
    let read = |id| -> Result<String> {
        unsafe {
            let h = GetDlgItem(Some(d), id)?;
            let mut buf = [0; 128];
            let n = GetWindowTextW(h, &mut buf) as usize;
            anyhow::ensure!(n == GetWindowTextLengthW(h) as usize, "输入过长");
            Ok(String::from_utf16(&buf[..n])?.trim().into())
        }
    };
    let e = Event {
        name: read(331)?,
        date: read(332)?,
    };
    e.validate()?;
    // 先提交，再替换当前显示，失败保留草稿。
    crate::db::delta::write(&note::paths()?, |tx| {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES('plugin_countdown_event',?,0,CAST(unixepoch('subsec')*1000 AS INTEGER)) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",[serde_json::to_string(&e)?])?;
        Ok(())
    })?;
    EVENT.replace(Some(e));
    if let Some(h) = slots()[COUNT] {
        paint::widget(h, None, values(COUNT))?;
    }
    Ok(())
}
unsafe extern "system" fn editor(d: HWND, msg: u32, w: WPARAM, _: LPARAM) -> isize {
    match msg {
        WM_DESTROY => {
            EDIT.set(None);
            0
        }
        WM_CLOSE | WM_COMMAND if msg == WM_CLOSE || matches!(w.0, 1 | 2) => {
            if msg == WM_COMMAND
                && w.0 == 1
                && let Err(e) = save(d)
            {
                message(d, &format!("{e:#}"));
                return 1;
            }
            // 安全：仅销毁当前回调所属的非模态编辑窗口。
            unsafe {
                let _ = DestroyWindow(d);
            }
            1
        }
        _ => 0,
    }
}
#[test]
fn p2_dates() {
    for bad in [
        "",
        "1900-02-29",
        "2100-02-29",
        "2026-04-31",
        "0000-01-01",
        "2026-00-01",
        "2025-1-02",
        "2025-12-32",
    ] {
        assert_eq!(day(bad), None);
    }
    for (date, today, label) in [
        ("2000-03-01", "2000-02-28", "还有 2 天"),
        ("2100-03-01", "2100-02-28", "还有 1 天"),
        ("2027-01-01", "2026-12-31", "还有 1 天"),
        ("2024-02-29", "2024-02-29", "今天到期"),
        ("2024-02-29", "2024-03-01", "已过 1 天"),
    ] {
        assert_eq!(status(date, today).as_deref(), Some(label));
    }
}
