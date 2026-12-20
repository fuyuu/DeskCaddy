//! 只在本次会话中明确授权后监听。隔离模式永远不接入系统剪贴板。
use super::*;
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

#[derive(Default)]
struct History {
    active: bool,
    sequence: Option<u32>,
    entries: VecDeque<String>,
    index: usize,
}
thread_local! {
 static DATA:RefCell<History>=RefCell::new(History::default());
 pub(super) static EDIT:Cell<Option<HWND>>=const{Cell::new(None)};
}
impl History {
    // 空白、过长和重复文本不占用额外历史槽。
    fn push(&mut self, text: String) {
        if !self.active || text.trim().is_empty() || text.encode_utf16().count() > 4096 {
            return;
        }
        self.entries.retain(|v| v != &text);
        self.entries.push_front(text);
        self.entries.truncate(20);
        self.index = 0;
    }
}
pub(super) fn view() -> [String; 3] {
    DATA.with_borrow(|s| {
        [
            "剪贴板".into(),
            if s.active {
                format!("记录中 · {} 条", s.entries.len())
            } else {
                "记录已关闭".into()
            },
            "点击管理  ·  仅本机内存".into(),
        ]
    })
}
fn toggle(h: HWND) -> Result<()> {
    let (on, real) = DATA.with_borrow(|s| (!s.active, s.sequence.is_some()));
    let mut seq = None;
    // 安全：监听器和窗口同属 UI 线程。开启时仅标记序号，不读取已有内容。
    unsafe {
        if on && !cfg!(test) && !note::paths()?.is_sandbox() {
            AddClipboardFormatListener(h)?;
            seq = Some(GetClipboardSequenceNumber());
        } else if real {
            let _ = RemoveClipboardFormatListener(h);
        }
    }
    DATA.with_borrow_mut(|s| {
        s.active = on;
        s.sequence = seq;
    });
    Ok(())
}
pub(super) fn reset() {
    if DATA.with_borrow(|s| s.active)
        && let Some(h) = slots()[CLIP]
    {
        let _ = toggle(h);
    }
    DATA.replace(History::default());
}

// 保守跳过带有历史限制、云同步限制或密码管理器标记的数据。
fn read(h: HWND, previous: u32) -> Option<(u32, String)> {
    // 安全：只在打开期间访问系统所有的句柄。按分配长度限制读取，解锁后只返回自有字符串。
    unsafe {
        OpenClipboard(Some(h)).ok()?;
        let result = (|| {
            let seq = GetClipboardSequenceNumber();
            if seq == 0 || seq == previous {
                return None;
            }
            for name in [
                w!("ExcludeClipboardContentFromMonitorProcessing"),
                w!("CanIncludeInClipboardHistory"),
                w!("CanUploadToCloudClipboard"),
                w!("Clipboard Viewer Ignore"),
                w!("KeePassXC.PasswordManager"),
            ] {
                let id = RegisterClipboardFormatW(name);
                if id == 0 || IsClipboardFormatAvailable(id).is_ok() {
                    return None;
                }
            }
            let mem = HGLOBAL(GetClipboardData(13).ok()?.0);
            let len = GlobalSize(mem) / 2;
            if len == 0 {
                return None;
            }
            let ptr = GlobalLock(mem) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let buf = std::slice::from_raw_parts(ptr, len.min(4097));
            let value = buf
                .iter()
                .position(|&v| v == 0)
                .and_then(|n| String::from_utf16(&buf[..n]).ok());
            let _ = GlobalUnlock(mem);
            Some((seq, value?))
        })();
        let _ = CloseClipboard();
        result
    }
}
#[cfg(test)]
thread_local! {
    static SAMPLE:RefCell<Option<String>>=const{RefCell::new(None)};
}
pub(super) fn update(h: HWND) {
    // 测试走相同的窗口通知，只替换文本来源。
    #[cfg(test)]
    if let Some(text) = SAMPLE.take() {
        DATA.with_borrow_mut(|s| s.push(text));
        refresh();
        return;
    }
    let Some(previous) = DATA.with_borrow(|s| s.sequence) else {
        return;
    };
    if let Some((seq, text)) = read(h, previous) {
        // 延迟呈现可能触发窗口重入，期间若已停用则丢弃。
        DATA.with_borrow_mut(|s| {
            if s.sequence == Some(previous) {
                s.sequence = Some(seq);
                s.push(text);
            }
        });
        refresh();
    }
}
fn refresh() {
    if let Some(h) = slots()[CLIP] {
        let _ = paint::widget(h, None, values(CLIP));
    }
    if let Some(d) = EDIT.get() {
        let (active, text, page) = DATA.with_borrow(|s| {
            let n = s.entries.len();
            (
                s.active,
                s.entries.get(s.index).cloned().unwrap_or_default(),
                format!("{} / {n}", (s.index + 1).min(n)),
            )
        });
        // 安全：正文仅同步复制到用户打开的只读编辑框，支持选择后手动复制。
        unsafe {
            let _ = SetDlgItemTextW(d, 321, &HSTRING::from(text));
            let _ = SetDlgItemTextW(d, 323, &HSTRING::from(page));
            let _ = SetDlgItemTextW(
                d,
                325,
                if active {
                    w!("暂停记录")
                } else {
                    w!("开启记录")
                },
            );
        }
    }
}
pub(super) fn open(h: HWND) -> Result<()> {
    // 安全：管理窗口由当前插件拥有，随插件一起销毁。
    unsafe {
        if let Some(d) = EDIT.get() {
            let _ = SetForegroundWindow(d);
            return Ok(());
        }
        let d = CreateDialogParamW(
            Some(instance()),
            PCWSTR(109usize as _),
            Some(h),
            Some(editor),
            LPARAM(0),
        )?;
        EDIT.set(Some(d));
        refresh();
        let _ = ShowWindow(d, SW_SHOW);
        let _ = SetForegroundWindow(d);
    }
    Ok(())
}
unsafe extern "system" fn editor(d: HWND, msg: u32, w: WPARAM, _: LPARAM) -> isize {
    match msg {
        WM_DESTROY => {
            EDIT.set(None);
            0
        }
        WM_CLOSE | WM_COMMAND if msg == WM_CLOSE || w.0 == 2 => {
            // 安全：仅销毁当前线程管理窗口，不改变记录开关。
            unsafe {
                let _ = DestroyWindow(d);
            }
            1
        }
        WM_COMMAND if matches!(w.0, 322 | 324..=326) => {
            match w.0 {
                325 => {
                    if let Some(h) = slots()[CLIP]
                        && toggle(h).is_err()
                    {
                        message(d, "无法开启剪贴板监听");
                    }
                }
                326 => DATA.with_borrow_mut(|s| {
                    // 清空前排队的通知不得重新带回旧文本。
                    if s.sequence.is_some() {
                        // 安全：只有真实监听器开启时才读取序号，无需打开剪贴板。
                        s.sequence = Some(unsafe { GetClipboardSequenceNumber() });
                    }
                    s.entries.clear();
                    s.index = 0;
                }),
                322 => DATA.with_borrow_mut(|s| s.index = s.index.saturating_sub(1)),
                _ => DATA.with_borrow_mut(|s| {
                    s.index = (s.index + 1).min(s.entries.len().saturating_sub(1))
                }),
            }
            refresh();
            1
        }
        _ => 0,
    }
}
#[cfg(test)]
pub(super) fn synthetic(value: &str) {
    assert!(DATA.with_borrow(|s| s.sequence.is_none()));
    SAMPLE.replace(Some(value.into()));
    // 安全：同步通知仅发给本线程隔离窗口，不调用系统剪贴板接口。
    unsafe {
        SendMessageW(slots()[CLIP].unwrap(), WM_CLIPBOARDUPDATE, None, None);
    }
    assert!(SAMPLE.take().is_none());
}
#[test]
fn p2_limit() {
    let mut s = History {
        active: true,
        ..Default::default()
    };
    for i in 0..25 {
        s.push(format!("sample{i}"));
    }
    s.push("sample7".into());
    s.push(" ".into());
    s.push("字".repeat(4097));
    assert_eq!(s.entries.len(), 20);
    assert_eq!(s.entries[0], "sample7");
    assert_eq!(s.entries[19], "sample5");
}
