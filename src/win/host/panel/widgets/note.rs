//! 分层窗口保留桌面绘制，编辑时才在正文上覆盖可输入的原生多行控件。
use super::*;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;

thread_local! {
    static TEXT:RefCell<String>=const{RefCell::new(String::new())};
    static EDITOR:Cell<Option<HWND>>=const{Cell::new(None)};
    static DIRTY:Cell<bool>=const{Cell::new(false)};
}

pub(super) fn paths() -> Result<crate::session::Paths> {
    APP.with_borrow(|s| s.as_ref().filter(|a| !a.read_only).map(|a| a.paths.clone()))
        .context("数据只读")
}

// 正文独立于布局和场景，停用不删除，插件中心预览不泄露内容。
pub(super) fn load() -> Result<()> {
    use rusqlite::OptionalExtension;
    let db = crate::db::Database::reader(&paths()?)?;
    let value = db
        .query_row(
            "SELECT value FROM settings WHERE key='plugin_note_text'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    TEXT.replace(value.unwrap_or_default());
    DIRTY.set(false);
    Ok(())
}
pub(super) fn text() -> String {
    TEXT.with_borrow(Clone::clone)
}

// 按实际像素宽度换算，与绘制使用同一 320 单位坐标系。
pub(super) fn body(h: HWND) -> Result<RECT> {
    let mut r = RECT::default();
    // 安全：只查询当前消息线程的便签窗口。
    unsafe {
        GetWindowRect(h, &mut r)?;
    }
    let width = r.right - r.left;
    r.left += width / 20;
    r.right -= width / 20;
    r.top += width * 45 / 320;
    r.bottom -= width / 20;
    Ok(r)
}

pub(super) fn open(h: HWND) -> Result<()> {
    let r = body(h)?;
    // 安全：对话框归便签所有，编辑框与选区消息均在当前线程同步处理。
    unsafe {
        if let Some(d) = EDITOR.get() {
            let _ = SetForegroundWindow(d);
            return Ok(());
        }
        let d = CreateDialogParamW(
            Some(instance()),
            PCWSTR(107usize as _),
            Some(h),
            Some(editor_proc),
            LPARAM(0),
        )?;
        let init = || -> Result<()> {
            let edit = GetDlgItem(Some(d), 301)?;
            let (width, height) = (r.right - r.left, r.bottom - r.top);
            SetWindowTextW(edit, &HSTRING::from(text()))?;
            SetWindowPos(edit, None, 0, 0, width, height, SWP_NOZORDER)?;
            SetWindowPos(
                d,
                Some(HWND_TOP),
                r.left,
                r.top,
                width,
                height,
                SWP_SHOWWINDOW,
            )?;
            EDITOR.set(Some(d));
            let _ = SetForegroundWindow(d);
            let _ = SetFocus(Some(edit));
            let end = GetWindowTextLengthW(edit);
            SendMessageW(
                edit,
                ctl::EM_SETSEL,
                Some(WPARAM(end as usize)),
                Some(LPARAM(end as isize)),
            );
            Ok(())
        };
        if let Err(e) = init() {
            EDITOR.set(None);
            let _ = DestroyWindow(d);
            return Err(e);
        }
    }
    Ok(())
}

// 输入停止后合并写入，失焦、停用和退出时立即提交末次输入。
fn save(d: HWND) -> Result<()> {
    if !DIRTY.get() {
        return Ok(());
    }
    // 安全：同一线程同步查询 UTF-16 长度并分配包含终止符的缓冲区。
    let value = unsafe {
        let _ = KillTimer(Some(d), 1);
        let edit = GetDlgItem(Some(d), 301)?;
        let mut buf = vec![0; GetWindowTextLengthW(edit) as usize + 1];
        let n = GetWindowTextW(edit, &mut buf) as usize;
        anyhow::ensure!(n + 1 == buf.len(), "读取便签失败");
        String::from_utf16(&buf[..n])?
    };
    crate::db::delta::write(&paths()?, |tx| {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES('plugin_note_text',?,0,CAST(unixepoch('subsec')*1000 AS INTEGER))
            ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",[&value])?;
        Ok(())
    })?;
    DIRTY.set(false);
    TEXT.replace(value);
    if let Some(h) = slots()[NOTE] {
        paint::widget(h, None, values(NOTE))?;
    }
    Ok(())
}

// 场景切换和停用前先确认落盘，写入失败时保留编辑器和输入内容。
pub(super) fn flush() -> Result<()> {
    if let Some(d) = EDITOR.get() {
        save(d)?;
    }
    Ok(())
}

pub(super) fn finish() {
    if let Some(d) = EDITOR.take() {
        if let Err(e) = save(d) {
            // 安全：同步提示由当前线程编辑器拥有，正文仍留在编辑框。
            unsafe {
                MessageBoxW(
                    Some(d),
                    &HSTRING::from(format!("便签未保存，请复制正文后重试。{e:#}")),
                    w!("DeskCaddy"),
                    MB_ICONERROR,
                );
            }

            EDITOR.set(Some(d));
            return;
        }
        // 安全：先清空句柄，防止销毁期间失焦重入。
        unsafe {
            let _ = DestroyWindow(d);
        }
    }
}

unsafe extern "system" fn editor_proc(d: HWND, msg: u32, w: WPARAM, _: LPARAM) -> isize {
    if EDITOR.get() != Some(d) {
        return 0;
    }
    match msg {
        WM_COMMAND if w.0 as u16 == 301 && (w.0 >> 16) as u32 == EN_CHANGE => {
            DIRTY.set(true);
            // 安全：定时器只在当前对话框有效期间发送消息。
            if unsafe { SetTimer(Some(d), 1, 400, None) } == 0 {
                finish();
            }
            1
        }
        WM_TIMER if w.0 == 1 => {
            if save(d).is_err() {
                finish();
            }
            1
        }
        WM_ACTIVATE if w.0 as u16 == 0 => {
            finish();
            1
        }
        WM_CLOSE => {
            finish();
            1
        }
        WM_COMMAND if w.0 as u16 == 2 => {
            finish();
            1
        }
        WM_DESTROY => {
            EDITOR.set(None);
            0
        }
        _ => 0,
    }
}
