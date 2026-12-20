//! 收纳盒的 OLE 拖入目标。界面线程只接触 COM 对象和窗口，文件线程只接收自有数据。

use crate::backup::{Decision, Failure};
use crate::session::{Paths, shell_path};
use crate::win::host;
use anyhow::{Context, Result, ensure};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc;
use windows::Win32::Foundation::{HWND, POINT, POINTL};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
    IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{MK_CONTROL, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{CFSTR_PERFORMEDDROPEFFECT, DROPFILES, DragQueryFileW, HDROP};
use windows::Win32::UI::Shell::{CLSID_DragDropHelper, IDropTargetHelper};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, PostQuitMessage, QS_ALLINPUT, TranslateMessage, WM_QUIT,
};
use windows::core::{Ref, Result as ComResult, implement};

/// OLE 返回的介质必须用 ReleaseStgMedium 释放，不能对借来的 HDROP 调用 DragFinish。
pub(super) struct Medium(pub(super) STGMEDIUM);

impl Drop for Medium {
    fn drop(&mut self) {
        // 安全：对象独占 GetData 返回的介质或尚未移交给 SetData 的新分配介质。
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

impl Medium {
    /// 限制介质大小并在锁定期间复制，解锁后不保留指向来源的指针。
    pub(super) fn bytes(&self) -> Result<Vec<u8>> {
        ensure!(self.0.tymed == TYMED_HGLOBAL.0 as u32, "拖入介质类型不支持");
        // 安全：已核实联合体类型，成功锁定后只读取全局内存的实际长度。
        unsafe {
            let handle = self.0.u.hGlobal;
            let size = GlobalSize(handle);
            ensure!((1..=16 * 1024 * 1024).contains(&size), "拖入数据大小异常");
            let ptr = GlobalLock(handle);
            ensure!(!ptr.is_null(), "拖入数据无法锁定");
            let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
            let _ = GlobalUnlock(handle);
            Ok(bytes)
        }
    }
}

/// 文件列表和完成效果均使用 HGLOBAL 的内容视图。
pub(super) fn format_for(format: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: format,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

/// 只向当前拖动来源回写数据。成功时对方接管内存，失败时由本地守卫负责释放。
pub(super) fn set_bytes(data: &IDataObject, format: u16, bytes: &[u8]) -> Result<()> {
    // 安全：分配长度等于输入长度，锁定期间目标可写，两段内存不重叠。
    unsafe {
        let handle = GlobalAlloc(GHND, bytes.len())?;
        let medium = Medium(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: handle },
            ..Default::default()
        });
        let ptr = GlobalLock(handle);
        ensure!(!ptr.is_null(), "无法锁定回写数据");
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
        let _ = GlobalUnlock(handle);
        data.SetData(&format_for(format), &medium.0, true)?;
        std::mem::forget(medium);
    }
    Ok(())
}

/// 仅注册 Shell 格式名，不读写系统剪贴板。
pub(super) fn performed_format() -> Result<u16> {
    // 安全：常量是系统定义的零结尾宽字符串。
    let format = unsafe { RegisterClipboardFormatW(CFSTR_PERFORMEDDROPEFFECT) };
    ensure!(format != 0, "无法注册移动结果格式");
    Ok(format as u16)
}

/// 先检查头部及双零结束符，再解析自有 Unicode 路径。旧式 ANSI 列表交给 Shell 转码。
pub(super) fn files(data: &IDataObject) -> Result<Vec<PathBuf>> {
    let format = format_for(CF_HDROP.0);
    // 安全：当前 STA 内同步取数，格式描述在调用期间有效，返回介质交给守卫。
    let medium = Medium(unsafe { data.GetData(&format)? });
    let bytes = medium.bytes()?;
    ensure!(bytes.len() >= size_of::<DROPFILES>(), "文件列表头部不完整");
    // 安全：头部尺寸已经检查，DROPFILES 不要求缓冲区按结构体对齐。
    let header = unsafe { bytes.as_ptr().cast::<DROPFILES>().read_unaligned() };
    let offset = header.pFiles as usize;
    ensure!(
        (size_of::<DROPFILES>()..bytes.len()).contains(&offset),
        "文件列表偏移无效"
    );
    let names = &bytes[offset..];
    let mut paths = Vec::new();
    if header.fWide.as_bool() {
        let wide: Vec<u16> = names
            .as_chunks::<2>()
            .0
            .iter()
            .map(|s| u16::from_le_bytes([s[0], s[1]]))
            .collect();
        let end = wide
            .windows(2)
            .position(|w| w == [0, 0])
            .context("文件列表未结束")?;
        for name in wide[..end].split(|unit| *unit == 0) {
            paths.push(PathBuf::from(OsString::from_wide(name)));
        }
    } else {
        ensure!(names.windows(2).any(|s| s == [0, 0]), "文件列表未结束");
        // 安全：已核实 HGLOBAL 中的头部和结束符，介质存活到所有路径复制完毕。
        unsafe {
            let drop = HDROP(medium.0.u.hGlobal.0);
            for i in 0..DragQueryFileW(drop, u32::MAX, None) {
                let len = DragQueryFileW(drop, i, None);
                ensure!((1..=32767).contains(&len), "拖入路径长度异常");
                let mut buf = vec![0u16; len as usize + 1];
                ensure!(
                    DragQueryFileW(drop, i, Some(&mut buf)) == len,
                    "拖入路径读取失败"
                );
                paths.push(PathBuf::from(OsString::from_wide(&buf[..len as usize])));
            }
        }
    }
    ensure!(
        !paths.is_empty() && paths.iter().all(|p| p.is_absolute()),
        "需要绝对文件路径"
    );
    Ok(paths)
}

thread_local! {
    /// 同一 STA 上的所有盒子共用重入保护，防止消息泵触发第二次移入。
    static BUSY: Cell<bool> = const { Cell::new(false) };
    static DIRTY: Cell<bool> = const { Cell::new(false) };
    static HOVER: RefCell<Option<String>> = const { RefCell::new(None) };
    static TARGETS: RefCell<BTreeMap<usize, IDropTarget>> = const { RefCell::new(BTreeMap::new()) };
}

pub(super) fn busy() -> bool {
    BUSY.get()
}

/// 嵌套消息循环产生的布局保存请求合并为一次，在文件线程提交完成后执行。
pub(super) fn defer_save() -> bool {
    if !busy() {
        return false;
    }
    DIRTY.set(true);
    true
}

struct ImportGuard;
impl Drop for ImportGuard {
    fn drop(&mut self) {
        BUSY.set(false);
        if DIRTY.replace(false) {
            host::persist();
        }
    }
}

// 面板内显示独立的投放反馈，避免与桌面盒子的虚线格混用。
thread_local! {static PANEL_HOVER:Cell<bool>=const{Cell::new(false)};}
pub(super) fn panel_hover() -> bool {
    PANEL_HOVER.get()
}
fn panel_mark(on: bool) {
    if PANEL_HOVER.replace(on) != on {
        host::redraw_drop_panel();
    }
}
pub(super) fn highlighted(id: &str) -> bool {
    HOVER.with_borrow(|old| old.as_deref() == Some(id))
}

/// 仅在进出边界触发重绘，移动光标不重复创建画刷。
fn highlight(id: &str, on: bool) {
    if highlighted(id) == on {
        return;
    }
    let old = HOVER.replace(on.then(|| id.to_owned()));
    if let Some(last) = old {
        host::repaint_box(&last);
    }
    if on {
        host::repaint_box(id);
    }
}

use super::drop_source;
/// 落点框在目标盒客户区中的左、上、右、下边界，单位为 DIP。
pub(super) type Line = (f32, f32, f32, f32);
thread_local! {
    /// 仅在拖动期间保留目标盒和落点框，不写入配置。
    static LINE: RefCell<Option<(String,Line)>> = const { RefCell::new(None) };
}
pub(super) fn line(id: &str) -> Option<Line> {
    LINE.with_borrow(|s| {
        s.as_ref()
            .filter(|(name, _)| name == id)
            .map(|(_, line)| *line)
    })
}
fn mark(id: &str, next: Option<Line>) {
    if line(id) == next {
        return;
    }
    LINE.replace(next.map(|pos| (id.to_owned(), pos)));
    host::repaint_box(id);
}

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    /// 只在外部拖动期间持有系统拖影，松手后先隐藏再进行文件操作。
    image: RefCell<Option<IDropTargetHelper>>,
    panel: bool,
    internal: Cell<bool>,
    id: String,
    /// 进入时缓存来源授权和可预览的动作，松手时仍重新解析并核验文件。
    allowed: Cell<DROPEFFECT>,
    preview: Cell<DROPEFFECT>,
}

/// 在宿主已初始化 OLE 的 STA 上注册，每个 HWND 只持有自己的目标。
pub(super) fn register(hwnd: HWND, id: &str) -> Result<()> {
    register_at(hwnd, id, false)
}
/// 详情页底部区域复用相同 OLE 接收流程，按盒 ID 追加，不套用桌面坐标。
pub(super) fn register_at(hwnd: HWND, id: &str, panel: bool) -> Result<()> {
    let target: IDropTarget = Target {
        panel,
        hwnd,
        image: RefCell::new(None),
        internal: Cell::new(false),
        id: id.into(),
        allowed: Cell::new(DROPEFFECT_NONE),
        preview: Cell::new(DROPEFFECT_NONE),
    }
    .into();
    // 安全：窗口属于当前 STA，目标在注册成功后由 OLE 和本线程共同持有。
    unsafe { RegisterDragDrop(hwnd, &target)? };
    TARGETS.with_borrow_mut(|map| map.insert(hwnd.0 as usize, target));
    Ok(())
}

/// 主动销毁、系统关闭和宿主退出共用同一撤销路径，重复通知不再调用 OLE。
pub(super) fn revoke(hwnd: HWND) {
    if let Some(target) = TARGETS.with_borrow_mut(|map| map.remove(&(hwnd.0 as usize))) {
        // 安全：该窗口由此 STA 注册且句柄尚未失效，撤销期间目标仍由局部变量持有。
        unsafe {
            let _ = target.DragLeave();
            if let Err(err) = RevokeDragDrop(hwnd) {
                eprintln!("撤销拖入注册失败：{err}");
            }
        }
    }
}

/// 预览只给个人桌面的快捷方式文件标记移动，提交时再次核对身份、内容和权限。
fn preview(paths: &Paths, files: &[PathBuf]) -> DROPEFFECT {
    let desktop = shell_path(&paths.desktop).ok();
    let mut result = DROPEFFECT_NONE;
    for file in files {
        // 隔离版仅在根内显示可放置反馈。预览只比较路径，提交仍重新核对身份。
        if paths.is_sandbox()
            && !paths.external_mapping(file)
            && !shell_path(file)
                .is_ok_and(|p| shell_path(paths.root()).is_ok_and(|root| p.starts_with(root)))
        {
            continue;
        }
        // 普通文件和目录只创建入口。即使目录名以 .lnk 结尾，也不能预告移动。
        result |= DROPEFFECT_COPY;
        if crate::links::is_shortcut(file)
            && let Some(parent) = file.parent().and_then(|p| shell_path(p).ok())
            && desktop
                .as_ref()
                .is_some_and(|d| d.as_os_str().eq_ignore_ascii_case(parent.as_os_str()))
        {
            if paths.checked_path(file).is_ok_and(|path| path.is_file()) {
                result |= DROPEFFECT_MOVE;
            }
        }
    }
    result
}

/// Ctrl 明确要求保留来源，不能在缺少复制权限时改成移动。
fn permissions(allowed: DROPEFFECT, keys: MODIFIERKEYS_FLAGS) -> DROPEFFECT {
    if keys.contains(MK_CONTROL) {
        allowed & (DROPEFFECT_COPY | DROPEFFECT_LINK)
    } else {
        allowed & (DROPEFFECT_MOVE | DROPEFFECT_COPY | DROPEFFECT_LINK)
    }
}

/// COM 边界先清空输出，异常、空对象或失败时均不能让来源误认为需要删除文件。
fn effect_call(out: *mut DROPEFFECT, op: impl FnOnce(DROPEFFECT) -> DROPEFFECT) -> ComResult<()> {
    // 安全：OLE 提供的非空参数在本次回调内可读写，取值后不跨消息循环持有可变借用。
    if out.is_null() {
        return Err(windows::Win32::Foundation::E_POINTER.into());
    }
    let allowed = unsafe { out.replace(DROPEFFECT_NONE) };
    let effect = catch_unwind(AssertUnwindSafe(|| op(allowed))).unwrap_or(DROPEFFECT_NONE);
    // 安全：仍在原同步回调内，输出参数在返回前有效。
    unsafe { out.write(effect) };
    Ok(())
}

impl Target_Impl {
    /// 只有当前盒能收纳且来源授权时才高亮。
    fn over(&self, allowed: DROPEFFECT, keys: MODIFIERKEYS_FLAGS, pt: &POINTL) -> DROPEFFECT {
        let available = permissions(self.allowed.get() & allowed & self.preview.get(), keys);
        if self.internal.get() {
            let position = if !busy()
                && available.contains(DROPEFFECT_MOVE)
                && drop_source::current().is_some()
            {
                host::insertion(&self.id, pt).map(|(_, pos)| pos)
            } else {
                None
            };
            mark(&self.id, position);
            return if position.is_some() {
                DROPEFFECT_MOVE
            } else {
                DROPEFFECT_NONE
            };
        }
        let effect = if busy() {
            DROPEFFECT_NONE
        } else if available.contains(DROPEFFECT_MOVE) {
            DROPEFFECT_MOVE
        } else {
            if available.contains(DROPEFFECT_COPY) {
                DROPEFFECT_COPY
            } else {
                available & DROPEFFECT_LINK
            }
        };
        if self.panel {
            panel_mark(effect != DROPEFFECT_NONE);
            return effect;
        }
        // 无效落点同时取消拖影反馈、整盒高亮和虚线框。
        let position = if effect != DROPEFFECT_NONE {
            host::insertion(&self.id, pt).map(|(_, r)| r)
        } else {
            None
        };
        highlight(&self.id, position.is_some());
        mark(&self.id, position);
        if position.is_some() {
            effect
        } else {
            DROPEFFECT_NONE
        }
    }

    fn clear(&self) {
        if self.panel {
            panel_mark(false);
        }
        if let Some(image) = self.image.take() {
            // 安全：只在接收拖动的 STA 结束已进入的拖影会话。
            let _ = unsafe { image.DragLeave() };
        }
        self.internal.set(false);
        mark(&self.id, None);
        self.allowed.set(DROPEFFECT_NONE);
        self.preview.set(DROPEFFECT_NONE);
        highlight(&self.id, false);
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        out: *mut DROPEFFECT,
    ) -> ComResult<()> {
        effect_call(out, |allowed| {
            self.clear();
            if busy() {
                return DROPEFFECT_NONE;
            }
            let Some((paths, base)) = host::drop_snapshot(&self.id) else {
                return DROPEFFECT_NONE;
            };
            let Some(data) = data.as_ref() else {
                return DROPEFFECT_NONE;
            };
            // 优先识别内部格式，伪造或过期令牌绝不降级到文件移入。
            if drop_source::claims(data) {
                if self.panel {
                    return DROPEFFECT_NONE;
                }
                if drop_source::internal_id(data).is_none() {
                    return DROPEFFECT_NONE;
                }
                self.internal.set(true);
                self.allowed.set(allowed);
                self.preview.set(DROPEFFECT_MOVE);
                return self.over(allowed, keys, pt);
            }
            let Ok(inputs) = files(data) else {
                return DROPEFFECT_NONE;
            };
            // 外部项目会增加条目数。满格时详情页与盒窗都不能接受拖入。
            if base.box_by_id(&self.id).is_none_or(|state| {
                state
                    .drop_slot(base.appearance.icon_dip, None, false)
                    .is_err()
            }) {
                return DROPEFFECT_NONE;
            }
            self.allowed.set(allowed);
            // 按盒类型协商来源授权，映射盒绝不请求移动。
            let available = preview(&paths, &inputs);
            // 外部来源在交互预览中始终协商复制，既不请求 MOVE 也不移除原件。
            let allowed_kind = match base.box_by_id(&self.id).map(|b| b.kind) {
                _ if inputs.iter().any(|p| paths.external_mapping(p)) => {
                    DROPEFFECT_COPY | DROPEFFECT_LINK
                }
                Some(crate::model::Kind::Mapped) => DROPEFFECT_COPY | DROPEFFECT_LINK,
                Some(crate::model::Kind::Managed) => {
                    // 公共桌面项目只能协商复制，实际提交时仍逐项核验路径和权限。
                    if inputs.iter().all(|path| public_source(&paths, path)) {
                        DROPEFFECT_COPY
                    } else {
                        DROPEFFECT_MOVE | DROPEFFECT_COPY
                    }
                }
                _ => available,
            };
            self.preview.set(if available == DROPEFFECT_NONE {
                DROPEFFECT_NONE
            } else {
                allowed_kind
            });
            let effect = self.over(allowed, keys, pt);
            let point = POINT { x: pt.x, y: pt.y };
            // 安全：当前 STA 已初始化 OLE，数据对象与坐标仅传给同步调用。无拖影时仍可收纳。
            unsafe {
                if let Ok(image) = CoCreateInstance::<_, IDropTargetHelper>(
                    &CLSID_DragDropHelper,
                    None,
                    CLSCTX_INPROC_SERVER,
                ) && image.DragEnter(self.hwnd, data, &point, effect).is_ok()
                {
                    self.image.replace(Some(image));
                }
            }
            effect
        })
    }

    fn DragOver(
        &self,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        out: *mut DROPEFFECT,
    ) -> ComResult<()> {
        effect_call(out, |allowed| {
            let effect = self.over(allowed, keys, pt);
            let image = self.image.borrow().clone();
            if let Some(image) = image {
                // 安全：系统拖影只使用屏幕坐标，调用前已释放内部借用。
                let _ = unsafe { image.DragOver(&POINT { x: pt.x, y: pt.y }, effect) };
            }
            effect
        })
    }

    fn DragLeave(&self) -> ComResult<()> {
        let _ = catch_unwind(AssertUnwindSafe(|| self.clear()));
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        out: *mut DROPEFFECT,
    ) -> ComResult<()> {
        effect_call(out, |allowed| {
            let granted = permissions(allowed & self.allowed.get(), keys);
            let accepted = granted & self.preview.get() != DROPEFFECT_NONE;
            let internal = self.internal.get();
            let image = self.image.take();
            if let Some(helper) = &image {
                // 安全：先撤下 Explorer 的拖影，避免备份、移除原件时仍在桌面合成旧图标。
                let _ = unsafe { helper.Show(false) };
            }
            // 外部松手时去掉逻辑高亮，实际重绘留到文件处理结束，避免清空后又立即重画。
            if !internal && highlighted(&self.id) {
                HOVER.take();
                LINE.take();
                host::queue_paint(&self.id);
            }
            self.clear();
            if !accepted || data.is_null() {
                if let Some(helper) = image {
                    // 安全：取消时与本次 DragEnter 成对结束系统拖影。
                    let _ = unsafe { helper.DragLeave() };
                }
                return DROPEFFECT_NONE;
            }
            let Some(data) = data.as_ref() else {
                return DROPEFFECT_NONE;
            };
            // 松手重新核对活动对象与落点，不信任进入时保存的索引。
            if internal {
                let Some(item) = drop_source::internal_id(data) else {
                    return DROPEFFECT_NONE;
                };
                let Some((slot, _)) = host::insertion(&self.id, pt) else {
                    return DROPEFFECT_NONE;
                };
                if let Err(err) = host::sort_item(&item, &self.id, slot) {
                    host::notify_user(&format!("排序未保存。{err:#}"));
                    return DROPEFFECT_NONE;
                }
                return DROPEFFECT_MOVE;
            }
            // 面板没有格子坐标；盒窗落点无效时必须拒绝，不能回退到无位置追加。
            let slot = if self.panel {
                None
            } else {
                let Some((slot, _)) = host::insertion(&self.id, pt) else {
                    if let Some(helper) = image {
                        // 安全：当前 STA 持有本次拖影，拒绝落点时结束预览。
                        let _ = unsafe { helper.DragLeave() };
                    }
                    return DROPEFFECT_NONE;
                };
                Some(slot)
            };
            let result = if drop_source::claims(data) {
                DROPEFFECT_NONE
            } else {
                match receive(
                    &self.id,
                    data,
                    granted,
                    slot,
                    crate::ui::appearance::backup_decision,
                ) {
                    Ok(effect) => effect,
                    Err(err) => {
                        host::notify_user(&format!("拖入失败。{err:#}"));
                        DROPEFFECT_NONE
                    }
                }
            };
            if let Some(helper) = image {
                // 安全：松手结果与实际返回来源的效果一致，辅助对象不跨线程。
                let _ = unsafe { helper.Drop(data, &POINT { x: pt.x, y: pt.y }, result) };
            }
            result
        })
    }
}

/// 只传递可拥有的决策信息，窗口、IDataObject 和 COM 接口均留在原 STA。
struct Prompt {
    operation_id: String,
    source: PathBuf,
    root: PathBuf,
    error: anyhow::Error,
    answer: mpsc::Sender<Decision>,
}

/// 等待期间分发消息并限量处理每一轮，避免连续鼠标消息饿死文件完成通知。
/// 退出请求留到最外层循环处理，不能中途释放工作线程使用的配置。
fn pump(quit: &mut Option<i32>) {
    // 安全：消息结构由本线程持有，非退出消息在同一线程取出并立即分发。
    unsafe {
        MsgWaitForMultipleObjectsEx(None, 12, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut msg = MSG::default();
        for _ in 0..32 {
            if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            if msg.message == WM_QUIT {
                *quit = Some(msg.wParam.0 as i32);
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 协商和确认提示共用同一公共桌面边界，不能把子目录误判为允许移动。
fn public_source(paths: &Paths, path: &std::path::Path) -> bool {
    shell_path(path).is_ok_and(|p| {
        shell_path(&paths.public_desktop).is_ok_and(|root| crate::session::within(&p, &root))
    })
}

/// 同步完成一次 Drop。文件工作线程按原顺序提交，UI 线程负责决策、更新计数和回写结果。
fn receive(
    id: &str,
    data: &IDataObject,
    granted: DROPEFFECT,
    slot: Option<usize>,
    mut decide: impl FnMut(&Failure<'_>) -> Decision,
) -> Result<DROPEFFECT> {
    // 在调用可能重入的 GetData 前占用整个 STA 的移入入口。
    if host::restore_busy() || BUSY.replace(true) {
        return Ok(DROPEFFECT_NONE);
    }
    let _guard = ImportGuard;
    let inputs = files(data)?;
    let (paths, mut base) = host::drop_snapshot(id).context("目标盒不可用或配置只读")?;
    // 普通盒移动原件前明确确认，确认期间不允许其他写入。
    let external = inputs.iter().any(|p| paths.external_mapping(p));
    if external && inputs.iter().any(|p| !paths.external_mapping(p)) {
        anyhow::bail!("请分开拖入预览样例和外部项目，以免误移动");
    }
    if !external
        && granted.contains(DROPEFFECT_MOVE)
        && inputs.iter().any(|p| !public_source(&paths, p))
        && base
            .box_by_id(id)
            .is_some_and(|b| b.kind == crate::model::Kind::Managed)
    {
        if !crate::ui::boxes::confirm_action(&format!(
            "将 {} 项收纳到普通盒？公共桌面项目只复制，其他获准移动的原件会离开原位置。\n{}",
            inputs.len(),
            inputs
                .iter()
                .take(5)
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n")
        )) {
            return Ok(DROPEFFECT_NONE);
        }
    }
    let allow_move = !external && granted.contains(DROPEFFECT_MOVE);
    // 仅纯路径映射能接受 LINK，不能用它授权文件复制或移动。
    let link_only = !granted.contains(DROPEFFECT_COPY)
        && granted.contains(DROPEFFECT_LINK)
        && (external
            || base
                .box_by_id(id)
                .is_some_and(|b| b.kind == crate::model::Kind::Mapped));
    let allow_copy = granted.contains(DROPEFFECT_COPY) || link_only;
    let (sender, requests) = mpsc::channel();
    let box_id = id.to_owned();
    let worker = std::thread::Builder::new()
        .name("DeskCaddy import".into())
        .spawn(move || {
            let results = crate::transfer::import_batch_at(
                &paths,
                &mut base,
                &box_id,
                &inputs,
                allow_move,
                allow_copy,
                slot,
                |failure| {
                    let (answer, rx) = mpsc::channel();
                    let prompt = Prompt {
                        operation_id: failure.operation_id.into(),
                        source: failure.source.into(),
                        root: failure.root.into(),
                        error: anyhow::anyhow!("{:#}", failure.error),
                        answer,
                    };
                    if sender.send(prompt).is_err() {
                        return Decision::Cancel;
                    }
                    rx.recv().unwrap_or(Decision::Cancel)
                },
            );
            let items = base.box_mut(&box_id).map(|b| std::mem::take(&mut b.items));
            (inputs, results, items)
        })?;
    let mut quit = None;
    while !worker.is_finished() {
        pump(&mut quit);
        if let Ok(prompt) = requests.try_recv() {
            let choice = if quit.is_some() {
                Decision::Cancel
            } else {
                decide(&Failure {
                    operation_id: &prompt.operation_id,
                    source: &prompt.source,
                    root: &prompt.root,
                    error: prompt.error,
                })
            };
            let _ = prompt.answer.send(choice);
        }
    }
    if let Some(code) = quit {
        // 安全：在取出 WM_QUIT 的原线程恢复退出码，由外层消息循环退出。
        unsafe { PostQuitMessage(code) };
    }
    let (inputs, results, items) = worker
        .join()
        .map_err(|_| anyhow::anyhow!("移入线程意外结束"))?;
    let mut moved = false;
    let mut copied = false;
    let mut notices = Vec::new();
    for (path, result) in inputs.iter().zip(results) {
        let notice = match result {
            Ok(report) => {
                moved |= report.moved;
                copied |= !report.moved;
                report.notice
            }
            Err(err) => Some(format!("{err:#}")),
        };
        if let Some(text) = notice {
            notices.push(format!("{}  {text}", path.display()));
        }
    }
    if moved || copied {
        host::commit_drop(id, items.context("找不到移入目标")?);
        host::queue_paint(id);
        // 直接移动由 DeskCaddy 执行。即使同批还包含复制项，也不能让资源管理器再次删除。
        if moved
            && let Err(err) = performed_format()
                .and_then(|f| set_bytes(data, f, &DROPEFFECT_NONE.0.to_le_bytes()))
        {
            notices.push(format!("来源未接受移动结果通知。{err}"));
        }
    }
    if !notices.is_empty() {
        host::notify_user(&notices.join("\n"));
    }
    // 来源允许复制时，成功收纳用非 MOVE 的成功效果结束，避免被当成取消回弹。
    // 仅允许移动时仍返回 NONE，绝不要求来源二次删除。
    Ok(if copied && link_only {
        DROPEFFECT_LINK
    } else if (moved || copied) && allow_copy {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Base;
    use crate::session::Paths;
    use crate::store;
    use crate::win::host::{Host, WindowId};
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::{DROPFILES, SHCreateDataObject};

    /// 用真实 Shell 数据对象提供双零结尾的宽字符文件列表，不访问系统剪贴板。
    fn data_object(files: &[PathBuf]) -> Result<IDataObject> {
        // 安全：测试宿主已初始化 OLE，以空 Shell 对象承载本次测试的数据。
        let data: IDataObject = unsafe { SHCreateDataObject(None, None, None)? };
        if !files.is_empty() {
            let mut bytes = vec![0u8; size_of::<DROPFILES>()];
            bytes[..4].copy_from_slice(&(size_of::<DROPFILES>() as u32).to_le_bytes());
            bytes[std::mem::offset_of!(DROPFILES, fWide)] = 1;
            for file in files {
                for unit in file.as_os_str().encode_wide().chain([0]) {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
            }
            bytes.extend_from_slice(&[0, 0]);
            set_bytes(&data, CF_HDROP.0, &bytes)?;
        }
        Ok(data)
    }

    /// 模拟用户从预览根外拖入应用快捷方式和文件夹，使用 Windows 自己创建的数据对象。
    #[test]
    fn r12_preview_shell_inputs() -> Result<()> {
        use crate::model::Kind;
        use windows::Win32::UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName};
        use windows::core::PCWSTR;
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir_in(std::env::current_dir()?.join("target"))?;
        let paths = Paths::parse(["--preview".to_owned(), root.path().display().to_string()])?;
        let mut b = Base::default();
        b.boxes[0].kind = Kind::Managed;
        for kind in [Kind::Mapped, Kind::Legacy] {
            let id = b.create_box("测试")?;
            b.box_mut(&id).unwrap().kind = kind;
        }
        store::save(&paths, &b)?;
        let host = Host::launch(&paths)?;
        let outside_dir = outside.path().canonicalize()?;
        let exe = outside_dir.join("程序.exe");
        let link = outside_dir.join("应用入口.lnk");
        let folder = outside_dir.join("项目 资料");
        fs::write(&exe, b"sample")?;
        crate::win::shell::save_program_link(&exe, &link)?;
        let bytes = fs::read(&link)?;
        fs::create_dir(&folder)?;
        let doc = folder.join("笔记.txt");
        fs::write(&doc, b"unchanged")?;
        for win in 1..=3 {
            let hwnd = host.hwnd(WindowId(win)).unwrap();
            let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
            for input in [&link, &folder, &doc, &exe] {
                let name: Vec<u16> = shell_path(input)?
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect();
                let mut effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
                let pt = POINTL::default();
                // 安全：当前 STA 只绑定测试自己生成的 Shell 项，不打开任何链接。
                unsafe {
                    let item: IShellItem =
                        SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None)?;
                    let data: IDataObject = item.BindToHandler(None, &BHID_DataObject)?;
                    target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
                    assert_eq!(effect, DROPEFFECT_COPY, "窗口 {win} 拒绝 {input:?}");
                    assert!(line(&b.boxes[(win - 1) as usize].id).is_some());
                    target.DragOver(MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
                    target.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
                    assert_eq!(effect, DROPEFFECT_COPY);
                }
            }
        }
        // 部分 Shell 来源只提供 LINK，不能把该授权解释成移动或复制原件。
        let target =
            TARGETS.with_borrow(|t| t[&(host.hwnd(WindowId(2)).unwrap().0 as usize)].clone());
        let data = data_object(std::slice::from_ref(&link))?;
        let mut effect = windows::Win32::System::Ole::DROPEFFECT_LINK;
        // 安全：测试只处理隔离样例数据对象，同步回调结束后再释放。
        unsafe {
            target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)?;
            assert_eq!(effect, windows::Win32::System::Ole::DROPEFFECT_LINK);
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)?;
            assert_eq!(effect, windows::Win32::System::Ole::DROPEFFECT_LINK);
        }
        let mut restored = store::load(&paths)?.base;
        for state in &restored.boxes {
            assert_eq!(
                state.items.len(),
                if state.kind == Kind::Mapped { 5 } else { 4 }
            );
            for (it, path) in state.items.iter().zip([&link, &folder, &doc, &exe]) {
                assert!(!it.missing);
                assert_eq!(
                    store::item_path(&paths, it).canonicalize()?,
                    path.canonicalize()?
                );
                assert!(crate::transfer::prepare_drag(&paths, it).is_err());
            }
        }
        // 详情页的投放区域必须使用选中的盒子，并能连续接收拖放。
        host.show_panel()?;
        let panel = host::test_panel();
        // 安全：只操作测试宿主自己的对话框。
        unsafe {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::*;
            SendDlgItemMessageW(panel, 103, LB_SETCURSEL, WPARAM(1), LPARAM(0));
            SendMessageW(panel, WM_COMMAND, Some(WPARAM(103 | (1 << 16))), None);
            let area = GetDlgItem(Some(panel), 191)?;
            let target = TARGETS.with_borrow(|t| t[&(area.0 as usize)].clone());
            let data = data_object(&[folder.clone(), link.clone()])?;
            let mut e = DROPEFFECT_COPY;
            target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut e)?;
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut e)?;
            assert_eq!(e, DROPEFFECT_COPY);
            assert_eq!(
                SendDlgItemMessageW(panel, 190, LB_GETCOUNT, WPARAM(0), LPARAM(0)).0,
                7
            );
            SendMessageW(panel, WM_COMMAND, Some(WPARAM(171)), None);
            assert!(!TARGETS.with_borrow(|t| t.contains_key(&(area.0 as usize))));
        }
        restored = store::load(&paths)?.base;
        assert_eq!(restored.boxes[1].items.len(), 7);
        let id = restored.boxes[0].items[0].id.clone();
        crate::restore::one(&paths, &mut restored, &id)?;
        assert_eq!(fs::read(&link)?, bytes);
        assert_eq!(fs::read(&doc)?, b"unchanged");
        assert!(paths.check_path(&link).is_err());
        Ok(())
    }

    #[test]
    fn db06_public_managed_ole() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        base.boxes[0].kind = crate::model::Kind::Managed;
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
        let input = paths.public_desktop.join("公共.url");
        fs::write(&input, b"keep")?;
        let data = data_object(std::slice::from_ref(&input))?;
        for (allowed, expected) in [
            (DROPEFFECT_MOVE, DROPEFFECT_NONE),
            (DROPEFFECT_COPY | DROPEFFECT_MOVE, DROPEFFECT_COPY),
        ] {
            let mut effect = allowed;
            // 安全：测试宿主在当前 STA 持有目标和样例数据对象，仅提交隔离链接。
            unsafe {
                target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)?;
                assert_eq!(effect, expected);
                effect = allowed;
                target.Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)?;
                assert_eq!(effect, expected);
            }
            assert_eq!(fs::read(&input)?, b"keep");
        }
        let loaded = store::load(&paths)?.base;
        assert_eq!(loaded.boxes[0].items.len(), 1);
        assert_eq!(
            fs::read(store::item_path(&paths, &loaded.boxes[0].items[0]))?,
            b"keep"
        );
        Ok(())
    }

    /// 拖入映射盒的桌面快捷方式不应被移动或复制。
    #[test]
    fn r11_mapping_ole() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        base.boxes[0].kind = crate::model::Kind::Mapped;
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
        let input = paths.desktop.join("入口.url");
        fs::write(&input, b"[InternetShortcut]\r\nURL=about:blank\r\n")?;
        let data = data_object(std::slice::from_ref(&input))?;
        let mut effect = DROPEFFECT_MOVE | DROPEFFECT_COPY;
        // 安全：同一测试 STA 的受控数据对象，不启动目标。
        unsafe {
            target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)?;
            assert_eq!(effect, DROPEFFECT_COPY);
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)?;
        }
        assert_eq!(effect, DROPEFFECT_COPY);
        let saved = store::load(&paths)?.base;
        assert_eq!(store::item_path(&paths, &saved.boxes[0].items[0]), input);
        assert!(input.exists() && !paths.data.join("Items").exists());
        Ok(())
    }

    /// 普通文件和目录走真实 OLE 数据对象，重载后仅存在指向原件的快捷方式。
    #[test]
    fn drop_file_and_folder_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
        let dir = paths.desktop.join("资料.2026");
        fs::create_dir(&dir)?;
        let doc = paths.desktop.join("笔记 01.txt");
        let plain = dir.join("README");
        let disguised = paths.desktop.join("文件夹.lnk");
        fs::create_dir(&disguised)?;
        fs::write(&doc, b"original")?;
        fs::write(&plain, b"inside")?;
        let inputs = [dir, doc, plain, disguised];
        for input in &inputs {
            let data = data_object(std::slice::from_ref(input))?;
            let both = DROPEFFECT_COPY | DROPEFFECT_MOVE;
            let mut effect = both;
            let pt = POINTL::default();
            // 安全：当前测试 STA 持有目标窗口和数据对象，不实际启动样例。
            unsafe {
                target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
                assert_eq!(effect, DROPEFFECT_COPY);
                effect = both;
                target.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
            }
            assert_eq!(effect, DROPEFFECT_COPY);
        }
        let saved = store::load(&paths)?.base;
        let items = &saved.boxes[0].items;
        assert_eq!(items.len(), inputs.len());
        for (it, path) in items.iter().zip(&inputs) {
            assert_eq!(
                it.name,
                format!("{}.lnk", path.file_name().unwrap().to_string_lossy())
            );
            assert_eq!(
                crate::win::shell::link_target(&store::item_path(&paths, it))?.canonicalize()?,
                path.canonicalize()?
            );
        }
        assert_eq!(fs::read(&inputs[1])?, b"original");
        assert_eq!(fs::read(&inputs[2])?, b"inside");
        assert_eq!(crate::backup::scan(&paths, &paths.backup)?.0.len(), 4);
        Ok(())
    }

    /// 固定两行五列时，第二行合法，底部留白即使停留也不能作为第三行。
    #[test]
    fn fix_grid_third_row() -> Result<()> {
        use windows::Win32::{
            Foundation::POINT, Graphics::Gdi::ClientToScreen, UI::HiDpi::GetDpiForWindow,
        };
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        base.appearance.icon_dip = 40;
        let b = &mut base.boxes[0];
        b.fixed_grid = true;
        b.layout.width = 396;
        b.layout.height = 208;
        let id = b.id.clone();
        for n in 0..10 {
            base.add_item(&id, &format!("{n}.url"))?;
        }
        let item = &base.boxes[0].items[0];
        store::save(&paths, &base)?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
        let token = *uuid::Uuid::new_v4().as_bytes();
        let data = drop_source::package(token, None)?;
        let _active = drop_source::ActiveDrag::begin(&item.id, &data, token)?;
        // 安全：只向本次隔离 STA 注册的目标发送内部拖放消息。
        unsafe {
            let dpi = GetDpiForWindow(hwnd) as i32;
            let mut point = POINT {
                x: 44 * dpi / 96,
                y: 194 * dpi / 96,
            };
            assert!(ClientToScreen(hwnd, &mut point).as_bool());
            let pt = POINTL {
                x: point.x,
                y: point.y,
            };
            let mut effect = DROPEFFECT_MOVE;
            target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
            assert_eq!(host::insertion(&id, &pt).unwrap().0, 5);
            let footer = POINTL {
                x: pt.x,
                y: pt.y + 10 * dpi / 96,
            };
            target.DragOver(MODIFIERKEYS_FLAGS(0), footer, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_NONE);
            assert!(line(&id).is_none());
            effect = DROPEFFECT_MOVE;
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), footer, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_NONE);
        }
        let loaded = store::load(&paths)?.base;
        assert_eq!(loaded.boxes[0].items[0].id, item.id);
        assert!(loaded.boxes[0].items.iter().all(|it| it.slot.is_none()));
        drop(_active);
        let source = paths.desktop.join("保留.url");
        fs::write(&source, b"keep")?;
        let external = data_object(std::slice::from_ref(&source))?;
        // 安全：同一 STA 上向已注册的隔离盒发送外部样例，拒绝后不能产生文件操作。
        unsafe {
            let mut effect = DROPEFFECT_MOVE | DROPEFFECT_COPY;
            target.DragEnter(
                &external,
                MODIFIERKEYS_FLAGS(0),
                POINTL::default(),
                &mut effect,
            )?;
            assert_eq!(effect, DROPEFFECT_NONE);
            target.DragLeave()?;
        }
        assert!(
            crate::transfer::import(&paths, &mut base, &id, &source, true, true, |_| {
                Decision::Cancel
            })
            .is_err()
        );
        assert_eq!(fs::read(source)?, b"keep");
        Ok(())
    }

    /// 从外部把两份快捷方式插入第三格，确认预览和持久化使用同一落点。
    #[test]
    fn external_drop_into_gap() -> Result<()> {
        use windows::Win32::{
            Foundation::POINT, Graphics::Gdi::ClientToScreen, UI::HiDpi::GetDpiForWindow,
        };
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        // 沙盒外路径不能显示可投放反馈，预览不应访问这个文件。
        assert_eq!(
            preview(&paths, &[root.path().parent().unwrap().join("外部.lnk")]),
            DROPEFFECT_NONE
        );
        let old = base.add_item(&id, "原有.url")?;
        base.place_item(&old, &id, 3, |b| store::save(&paths, b))?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
        let inputs = [
            paths.documents.join("甲.lnk"),
            paths.documents.join("乙.url"),
        ];
        let exe = paths.documents.join("样例.exe");
        fs::copy(std::env::current_exe()?, &exe)?;
        crate::win::shell::save_program_link(&exe, &inputs[0])?;
        fs::write(&inputs[1], b"[InternetShortcut]\r\nURL=about:blank\r\n")?;
        let data = data_object(&inputs)?;
        let mut effect = DROPEFFECT_COPY;
        // 安全：仅向当前 STA 内的隔离盒传递样例数据，坐标转换后立即使用。
        unsafe {
            let dpi = GetDpiForWindow(hwnd) as i32;
            let mut p = POINT {
                x: 106 * dpi / 96,
                y: 60 * dpi / 96,
            };
            assert!(ClientToScreen(hwnd, &mut p).as_bool());
            let pt = POINTL { x: p.x, y: p.y };
            target.DragEnter(&data, MK_CONTROL, pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_COPY);
            let marked = line(&id).is_some();
            // 指定时间仅供手动检查测试窗口中的拖动预览，默认不等待。
            if let Some(ms) = std::env::var("DESKCADDY_TEST_DROP_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
            {
                let end =
                    std::time::Instant::now() + std::time::Duration::from_millis(ms.min(10000));
                while std::time::Instant::now() < end {
                    pump(&mut None);
                }
            }
            target.Drop(&data, MK_CONTROL, pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_COPY);
            let items = &store::load(&paths)?.base.boxes[0].items;
            assert_eq!(
                items.iter().map(|i| i.slot).collect::<Vec<_>>(),
                [Some(2), Some(3), Some(4)]
            );
            assert_eq!(items[2].id, old);
            assert_eq!(items[0].name, "甲.lnk");
            assert!(marked && line(&id).is_none());
            assert!(inputs.iter().all(|p| p.exists()));
        }
        Ok(())
    }

    /// 让 Windows Shell 自己生成真实文件数据对象，覆盖单项移入后的结果回写和空闲稳定性。
    #[test]
    fn drop_settles_native_shell_link() -> Result<()> {
        use std::time::{Duration, Instant};
        use windows::Win32::UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName};
        use windows::core::PCWSTR;
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
        let exe = paths.documents.join("隔离目标.exe");
        fs::copy(std::env::current_exe()?, &exe)?;
        let src = paths.desktop.join("桌面样例.lnk");
        crate::win::shell::save_program_link(&exe, &src)?;
        let original = fs::read(&src)?;
        let path: Vec<u16> = shell_path(&src)?
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let mut effect = DROPEFFECT_MOVE | DROPEFFECT_COPY;
        let pt = POINTL::default();
        // 安全：仅绑定隔离目录中新建的 .lnk，所有 COM 接口均在当前 STA 使用。
        unsafe {
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
            let data: IDataObject = item.BindToHandler(None, &BHID_DataObject)?;
            target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_MOVE);
            host::PAINT_COUNT.set(0);
            for _ in 0..30 {
                effect = DROPEFFECT_MOVE | DROPEFFECT_COPY;
                target.DragOver(MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
            }
            effect = DROPEFFECT_MOVE | DROPEFFECT_COPY;
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_COPY);
            let medium = Medium(data.GetData(&format_for(performed_format()?))?);
            assert_eq!(medium.bytes()?[..4], [0; 4]);
        }
        assert_eq!(host::PAINT_COUNT.get(), 0);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            pump(&mut None);
        }
        let draws = host::PAINT_COUNT.get();
        assert!((1..=2).contains(&draws), "单项重绘次数 {draws}");
        while start.elapsed() < Duration::from_secs(3) {
            pump(&mut None);
        }
        assert_eq!(host::PAINT_COUNT.get(), draws);
        eprintln!("单项 Shell 松手后重绘 {draws} 次，最后一秒无重绘");
        let loaded = store::load(&paths)?;
        assert_eq!(loaded.base.boxes[0].items.len(), 1);
        assert_eq!(
            fs::read(store::item_path(&paths, &loaded.base.boxes[0].items[0]))?,
            original
        );
        assert_eq!(crate::backup::scan(&paths, &paths.backup)?.0.len(), 1);
        assert!(!src.exists());
        Ok(())
    }

    /// 模拟桌面快捷方式批量松手，检查 OLE 返回、图标重绘和无关广播。
    #[test]
    fn drop_settles_after_desktop_move() -> Result<()> {
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::WM_SETTINGCHANGE;
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
        let exe = paths.documents.join("示例程序.exe");
        fs::write(&exe, b"not executable")?;
        let mut links = vec![];
        for i in 0..8 {
            let link = paths.desktop.join(format!("隔离样例 {i}.lnk"));
            crate::win::shell::save_program_link(&exe, &link)?;
            links.push(link);
        }
        let data = data_object(&links)?;
        let both = DROPEFFECT_COPY | DROPEFFECT_MOVE;
        let mut effect = both;
        let pt = POINTL::default();
        // 安全：只使用本次创建的隔离窗口和 Shell 数据对象，不投递全局鼠标消息。
        unsafe {
            target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_MOVE);
            host::PAINT_COUNT.set(0);
            effect = both;
            target.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect)?;
        }
        let sync = host::PAINT_COUNT.get();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1300) {
            pump(&mut None);
        }
        let total = host::PAINT_COUNT.get();
        for _ in 0..12 {
            host.send(WindowId(1), WM_SETTINGCHANGE, WPARAM(0), LPARAM(0));
        }
        let extra = host::PAINT_COUNT.get() - total;
        eprintln!(
            "松手同步重绘 {sync}，1.3 秒内累计 {total}，无关设置消息引起额外重绘 {extra}，返回 {effect:?}"
        );
        assert_eq!(store::load(&paths)?.base.boxes[0].items.len(), 8);
        assert!(links.iter().all(|p| !p.exists()));
        assert_eq!(sync, 0);
        assert!(total <= 4);
        assert_eq!(extra, 0);
        assert_eq!(effect, DROPEFFECT_COPY);
        // 安全：原始数据对象仍在创建它的 STA 存活。
        let medium = Medium(unsafe { data.GetData(&format_for(performed_format()?))? });
        assert_eq!(medium.bytes()?[..4], [0; 4]);
        Ok(())
    }

    /// 进入和松手两次授权取交集。复制、Ctrl 和仅移动的公共来源均不得删除原件。
    #[test]
    fn p15_drop_expanded_permissions_and_invalid_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with(|t| t.borrow()[&(hwnd.0 as usize)].clone());
        let link = paths.desktop.join("只能复制.url");
        let public = paths.public_desktop.join("共享.lnk");
        fs::write(&link, b"test")?;
        fs::write(&public, b"public")?;
        let data = data_object(std::slice::from_ref(&link))?;
        let shared = data_object(std::slice::from_ref(&public))?;
        let malformed = data_object(&[])?;
        set_bytes(&malformed, CF_HDROP.0, &[255; 24])?;
        let both = DROPEFFECT_MOVE | DROPEFFECT_COPY;
        let keys = MODIFIERKEYS_FLAGS(0);
        let pt = POINTL::default();
        // 安全：所有对象同属测试 STA，局部效果参数贯穿每次同步回调。
        unsafe {
            for (rejected, allowed) in [(&malformed, both), (&shared, DROPEFFECT_MOVE)] {
                let mut effect = allowed;
                target.DragEnter(rejected, keys, pt, &mut effect)?;
                assert_eq!(effect, DROPEFFECT_NONE);
                effect = allowed;
                target.Drop(rejected, keys, pt, &mut effect)?;
                assert_eq!(effect, DROPEFFECT_NONE);
            }
            assert!(store::load(&paths)?.base.boxes[0].items.is_empty());
            for (mut effect, modifier) in [(DROPEFFECT_COPY, keys), (both, MK_CONTROL)] {
                target.DragEnter(&data, keys, pt, &mut effect)?;
                effect = both;
                target.DragOver(modifier, pt, &mut effect)?;
                assert_eq!(effect, DROPEFFECT_COPY);
                effect = both;
                target.Drop(&data, modifier, pt, &mut effect)?;
                assert_eq!(effect, DROPEFFECT_COPY);
                assert!(link.exists());
            }
        }
        assert!(public.exists());
        let saved = store::load(&paths)?.base;
        assert_eq!(saved.boxes[0].items.len(), 2);
        let (_, active) = host::drop_snapshot(&saved.boxes[0].id).unwrap();
        assert_eq!(active.boxes[0].items, saved.boxes[0].items);
        Ok(())
    }

    /// 备份决策在 STA 执行，文件线程等待时能响应消息，嵌套提交不会再次进入。
    #[test]
    fn p15_drop_prompt_pump_and_reentry() -> Result<()> {
        use std::rc::Rc;
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let offline = paths.documents.join("离线");
        let base = Base {
            backup: Some(offline.clone()),
            ..Base::default()
        };
        let id = base.boxes[0].id.clone();
        store::save(&paths, &base)?;
        let mut host = Host::launch(&paths)?;
        let processed = Rc::new(Cell::new(false));
        let probe = processed.clone();
        let hwnd = host.create_box(
            WindowId(42),
            0,
            0,
            100,
            60,
            Box::new(move |_, msg, _, _| {
                if msg == WM_APP + 99 {
                    probe.set(busy());
                    host::persist();
                }
                None
            }),
        )?;
        let sta = std::thread::current().id();
        let mut committed = 0;
        for decision in [Decision::Cancel, Decision::Skip, Decision::Retry] {
            let source = paths.desktop.join("备份.url");
            fs::write(&source, b"link")?;
            let data = data_object(std::slice::from_ref(&source))?;
            let mut prompts = 0;
            processed.set(false);
            // 安全：向本测试持有的窗口投递无指针的自定义消息。
            unsafe {
                PostMessageW(Some(hwnd), WM_APP + 99, WPARAM(0), LPARAM(0))?;
            }
            let result = receive(&id, &data, DROPEFFECT_MOVE, None, |failure| {
                prompts += 1;
                assert_eq!(sta, std::thread::current().id());
                assert!(processed.get() && busy() && DIRTY.get());
                assert!(source.exists());
                let nested =
                    receive(&id, &data, DROPEFFECT_MOVE, None, |_| panic!("嵌套移入")).unwrap();
                assert_eq!(nested, DROPEFFECT_NONE);
                if prompts > 1 {
                    return Decision::Cancel;
                }
                if decision == Decision::Retry {
                    fs::create_dir_all(failure.root).unwrap();
                }
                decision
            })?;
            assert_eq!(prompts, 1);
            assert!(!busy() && !DIRTY.get());
            assert_eq!(result, DROPEFFECT_NONE);
            assert_eq!(source.exists(), decision == Decision::Cancel);
            if decision != Decision::Cancel {
                committed += 1;
                // 安全：数据对象仍在原 STA 存活，读取本次移动回写的 DWORD。
                let medium = Medium(unsafe { data.GetData(&format_for(performed_format()?))? });
                assert_eq!(medium.bytes()?[..4], [0; 4]);
            }
            assert_eq!(store::load(&paths)?.base.boxes[0].items.len(), committed);
            assert_eq!(
                host::drop_snapshot(&id).unwrap().1.boxes[0].items.len(),
                committed
            );
        }
        assert_eq!(crate::backup::scan(&paths, &offline)?.0.len(), 1);
        Ok(())
    }

    /// 用同一批真实隔离链接验证取消、同盒重排和跨盒提交，重启后再次核对文件与备份。
    #[test]
    fn p18_sort_window_restart_and_hashes() -> Result<()> {
        use crate::{backup, transfer};
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::UI::HiDpi::GetDpiForWindow;
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let mut base = Base::default();
        let first = base.boxes[0].id.clone();
        let second = base.create_box("第二盒")?;
        base.box_mut(&second).unwrap().layout.collapsed = true;
        for n in 0..3 {
            let file = paths.desktop.join(format!("项目{n}.url"));
            fs::write(
                &file,
                format!("[InternetShortcut]\r\nURL=about:blank#{n}\r\n"),
            )?;
            transfer::import(&paths, &mut base, &first, &file, true, true, |_| {
                Decision::Cancel
            })?;
        }
        let original = base.boxes[0].items.clone();
        let hashes = || {
            original
                .iter()
                .map(|it| backup::digest(fs::File::open(store::item_path(&paths, it))?))
                .collect::<Result<Vec<_>>>()
        };
        let before = hashes()?;
        {
            let host = Host::launch(&paths)?;
            let drag = |index: usize, win: u32, drop_it: bool| -> Result<()> {
                let hwnd = host.hwnd(WindowId(win)).unwrap();
                let target = TARGETS.with_borrow(|t| t[&(hwnd.0 as usize)].clone());
                let token = *uuid::Uuid::new_v4().as_bytes();
                let stored = store::item_path(&paths, &original[index]);
                let data = drop_source::package(token, Some(&stored))?;
                assert_eq!(files(&data)?, vec![shell_path(&stored)?]);
                let _active = drop_source::ActiveDrag::begin(&original[index].id, &data, token)?;
                let mut effect = DROPEFFECT_MOVE;
                let keys = MODIFIERKEYS_FLAGS(0);
                // 安全：窗口和 COM 对象均在当前 STA 存活，输入坐标从客户区换算至屏幕。
                unsafe {
                    let dpi = GetDpiForWindow(hwnd) as i32;
                    let mut pt = POINT {
                        x: 20 * dpi / 96,
                        y: if win == 1 {
                            60 * dpi / 96
                        } else {
                            12 * dpi / 96
                        },
                    };
                    assert!(ClientToScreen(hwnd, &mut pt).as_bool());
                    let point = POINTL { x: pt.x, y: pt.y };
                    target.DragEnter(&data, keys, point, &mut effect)?;
                    assert_eq!(effect, DROPEFFECT_MOVE);
                    let id = if win == 1 { &first } else { &second };
                    assert!(line(id).is_some());
                    if drop_it {
                        target.Drop(&data, keys, point, &mut effect)?;
                        assert_eq!(effect, DROPEFFECT_MOVE);
                        assert!(drop_source::internal_id(&data).is_none());
                    } else {
                        target.DragLeave()?;
                    }
                    assert!(line(id).is_none());
                }
                Ok(())
            };
            drag(1, 2, false)?;
            assert_eq!(store::load(&paths)?.base, base);
            drag(2, 1, true)?;
            drag(0, 2, true)?;
            let saved = store::load(&paths)?.base;
            assert_eq!(
                saved.boxes[0].items,
                [original[2].clone(), original[1].clone()]
            );
            assert_eq!(saved.boxes[1].items, [original[0].clone()]);
        }
        // DispatcherQueue 异步退出，重启时在新的 STA 建立宿主。
        let saved = std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<Base> {
                    let _host = Host::launch(&paths)?;
                    Ok(host::drop_snapshot(&first).unwrap().1)
                })
                .join()
                .unwrap()
        })?;
        assert_eq!(
            saved.boxes[0].items,
            [original[2].clone(), original[1].clone()]
        );
        assert_eq!(saved.boxes[1].items, [original[0].clone()]);
        saved.validate()?;
        assert_eq!(hashes()?, before);
        assert_eq!(fs::read_dir(paths.data.join("Items"))?.count(), 3);
        assert_eq!(backup::scan(&paths, &paths.backup)?.0.len(), 3);
        Ok(())
    }

    /// 覆盖展开与折叠的真实窗口、拒绝格式、离开、混选与销毁时撤销注册。
    #[test]
    fn p15_drop_registered_boxes_and_mixed_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut base = Base::default();
        let first = base.boxes[0].id.clone();
        let second = base.create_box("折叠盒")?;
        base.box_mut(&second).unwrap().layout.collapsed = true;
        store::save(&paths, &base)?;
        let mut host = Host::launch(&paths)?;
        let hwnd = host.hwnd(WindowId(1)).unwrap();
        let target = TARGETS.with(|t| t.borrow()[&(hwnd.0 as usize)].clone());
        let folded = host.hwnd(WindowId(2)).unwrap();
        let title = TARGETS.with(|t| t.borrow()[&(folded.0 as usize)].clone());
        let link = paths.desktop.join("样例 入口.url");
        let program = paths.desktop.join("测试.exe");
        fs::write(&link, b"link")?;
        fs::write(&program, b"program")?;
        let empty = data_object(&[])?;
        let data = data_object(&[link.clone(), program.clone()])?;
        let both = DROPEFFECT_COPY | DROPEFFECT_MOVE;
        let mut effect = both;
        let keys = MODIFIERKEYS_FLAGS(0);
        let pt = POINTL::default();
        // 安全：宿主、数据对象和两个目标均在当前 STA 存活，效果参数为可写局部变量。
        unsafe {
            target.DragEnter(&empty, keys, pt, &mut effect)?;
            assert_eq!(effect, DROPEFFECT_NONE);
            effect = both;
            target.DragEnter(&data, keys, pt, &mut effect)?;
            assert!(highlighted(&first));
            target.DragLeave()?;
            assert!(!highlighted(&first));
            assert!(link.exists() && program.exists());
            assert!(store::load(&paths)?.base.boxes[0].items.is_empty());
            effect = both;
            title.DragEnter(&data, keys, pt, &mut effect)?;
            assert!(highlighted(&second));
            effect = both;
            title.Drop(&data, keys, pt, &mut effect)?;
            assert_ne!(effect, DROPEFFECT_MOVE);
            assert!(!highlighted(&second));
            let medium = Medium(data.GetData(&format_for(performed_format()?))?);
            assert_eq!(medium.bytes()?[..4], [0; 4]);
        }
        assert!(!link.exists());
        assert_eq!(fs::read(&program)?, b"program");
        let saved = store::load(&paths)?.base;
        assert_eq!(saved.boxes[1].items.len(), 2);
        assert!(saved.boxes[1].layout.collapsed);
        assert!(host.destroy(WindowId(1)));
        assert!(!TARGETS.with(|t| t.borrow().contains_key(&(hwnd.0 as usize))));
        Ok(())
    }
}
