//! 同一拖动对象携带内部随机令牌和外部 Shell 文件列表，内部完成标志优先。
use super::{
    drop_target::{self, Medium, format_for, set_bytes},
    host,
};
use anyhow::Context;
use anyhow::{Result, ensure};
use std::cell::RefCell;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, S_OK,
};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_COPY};
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_MOVE, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::SHCreateDataObject;
use windows::Win32::UI::Shell::{CFSTR_PREFERREDDROPEFFECT, DROPFILES};
use windows::core::{BOOL, HRESULT, IUnknown, Interface, implement, w};

struct Drag {
    item: String,
    token: [u8; 16],
    object: IUnknown,
    session: Option<u64>,
    done: bool,
}
thread_local! {
    static ACTIVE:RefCell<Option<Drag>>=const {RefCell::new(None)};
}

/// 守卫覆盖整个 OLE 消息循环，取消、报错和正常结束均立即让令牌失效。
pub(super) struct ActiveDrag;
impl ActiveDrag {
    pub(super) fn begin(id: &str, data: &IDataObject, token: [u8; 16]) -> Result<Self> {
        let object = data.cast()?;
        let session = host::summon_token();
        ACTIVE.with_borrow_mut(|slot| {
            ensure!(slot.is_none(), "已有拖动正在进行");
            *slot = Some(Drag {
                item: id.into(),
                token,
                object,
                session,
                done: false,
            });
            Ok(Self)
        })
    }
}
impl Drop for ActiveDrag {
    fn drop(&mut self) {
        ACTIVE.take();
    }
}

fn format() -> Result<u16> {
    // 安全：格式名为静态零结尾宽字符串，不使用系统剪贴板内容。
    let value = unsafe { RegisterClipboardFormatW(w!("DeskCaddy.Internal.v1")) };
    ensure!(value != 0, "注册内部拖动格式失败");
    Ok(value as u16)
}

fn preferred() -> Result<u16> {
    // 安全：系统格式名为静态零结尾宽字符串，只注册名称，不更改剪贴板。
    let f = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) };
    ensure!(f != 0, "注册首选拖动效果失败");
    Ok(f as u16)
}

/// 缺失或损坏的 DWORD 不能作为移除凭据。
fn effect(data: &IDataObject, format: u16) -> Option<u32> {
    // 安全：在创建对象的 STA 同步读取，动态介质由守卫统一释放。
    let medium = Medium(unsafe { data.GetData(&format_for(format)).ok()? });
    Some(u32::from_le_bytes(
        medium.bytes().ok()?.get(..4)?.try_into().ok()?,
    ))
}

pub(super) fn package(token: [u8; 16], file: Option<&Path>) -> Result<IDataObject> {
    // 安全：当前宿主已初始化 OLE，空对象不携带外部文件列表。
    let data: IDataObject = unsafe { SHCreateDataObject(None, None, None)? };
    set_bytes(&data, format()?, &token)?;
    if let Some(path) = file {
        // 真实链接路径只提供一次，保留原名及中文。由 Shell 自行决定落点和同名冲突。
        let path = crate::session::shell_path(path)?;
        let mut bytes = vec![0; size_of::<DROPFILES>()];
        bytes[..4].copy_from_slice(&(size_of::<DROPFILES>() as u32).to_le_bytes());
        bytes[std::mem::offset_of!(DROPFILES, fWide)] = 1;
        for unit in path.as_os_str().encode_wide().chain([0, 0]) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        set_bytes(&data, CF_HDROP.0, &bytes)?;
        set_bytes(&data, preferred()?, &DROPEFFECT_MOVE.0.to_le_bytes())?;
    }
    Ok(data)
}

/// 外部对象即使复制了令牌，也不具备同一个 COM 身份。
pub(super) fn claims(data: &IDataObject) -> bool {
    let Ok(f) = format() else { return true };
    // 安全：部分 Shell 对象查询格式时返回非负状态但无法提供数据，实际取回后立即释放介质。
    unsafe { data.GetData(&format_for(f)).map(Medium).is_ok() }
}

pub(super) fn current() -> Option<String> {
    let session = host::summon_token();
    ACTIVE.with_borrow(|slot| {
        slot.as_ref()
            .filter(|d| !d.done && d.session == session)
            .map(|d| d.item.clone())
    })
}

pub(super) fn internal_id(data: &IDataObject) -> Option<String> {
    let object: IUnknown = data.cast().ok()?;
    let token = ACTIVE.with_borrow(|slot| {
        slot.as_ref()
            .filter(|d| d.object == object)
            .map(|d| d.token)
    })?;
    // 安全：只从本次创建的对象读取令牌，介质由守卫释放。
    let medium = Medium(unsafe { data.GetData(&format_for(format().ok()?)).ok()? });
    if medium.bytes().ok()?.get(..16)? != token {
        return None;
    }
    current()
}

pub(super) fn finish() {
    ACTIVE.with_borrow_mut(|slot| {
        if let Some(d) = slot {
            d.done = true;
        }
    });
}

#[implement(IDropSource)]
struct Source;
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || current().is_none() {
            DRAGDROP_S_CANCEL
        } else if !keys.contains(MK_LBUTTON) {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// 松手后优先检查内部完成标志，外部才按资源管理器回写的效果结算。
pub(super) fn start(box_id: &str, item: &str) -> Result<()> {
    ensure!(!drop_target::busy(), "正在移入文件");
    let (paths, base) = host::drop_snapshot(box_id).context("来源盒不可用")?;
    let original = base
        .box_by_id(box_id)
        .and_then(|b| b.items.iter().find(|i| i.id == item))
        .context("来源条目已变化")?;
    // 映射与普通文件只提供内部令牌，防止外部拖放误删源路径。
    let mut drag = if original.target.is_some() {
        None
    } else {
        Some(crate::transfer::prepare_drag(&paths, original)?)
    };
    let token = *uuid::Uuid::new_v4().as_bytes();
    let data = package(token, drag.as_ref().map(|d| d.path.as_path()))?;
    let _active = ActiveDrag::begin(item, &data, token)?;
    if let Some(file) = drag.as_mut() {
        file.begin_drag(&paths)?;
    }
    let source: IDropSource = Source.into();
    let mut returned = DROPEFFECT_NONE;
    // 安全：数据对象和拖动源在当前 STA 的同步拖动期间存活，输出参数可写。
    let result = unsafe {
        DoDragDrop(
            &data,
            &source,
            DROPEFFECT_MOVE | DROPEFFECT_COPY,
            &mut returned,
        )
    };
    if ACTIVE.with_borrow(|slot| slot.as_ref().is_some_and(|d| d.done)) {
        if let Some(op) = drag.as_ref().and_then(|d| d.operation.as_ref()) {
            op.set(
                crate::db::operations::Phase::Cancelled,
                Some("内部排序，无外部移动"),
            )?;
        }
        return Ok(());
    }
    let Some(drag) = drag else { return Ok(()) };
    let performed = drop_target::performed_format()
        .ok()
        .and_then(|f| effect(&data, f));
    host::finish_external(
        box_id,
        drag,
        result == DRAGDROP_S_DROP,
        returned.0,
        performed,
    )?;
    result.ok().context("系统拖放未完成")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实 Shell 文件夹目标接收隔离链接，分别走同卷和跨卷移动，不触碰用户桌面。
    #[test]
    #[ignore = "需要两个可写卷及 Windows Shell 文件夹拖放服务"]
    fn p19_out_native_folder_move() -> Result<()> {
        use crate::{
            backup,
            model::Base,
            session::{Paths, shell_path},
            store, transfer,
            win::shell,
        };
        use std::fs;
        use windows::Win32::Foundation::{HWND, POINTL};
        use windows::Win32::System::Ole::IDropTarget;
        use windows::Win32::System::SystemServices::MK_SHIFT;
        use windows::Win32::UI::Shell::{
            BHID_SFObject, IShellFolder, IShellItem, SHCreateItemFromParsingName,
        };
        use windows::core::PCWSTR;
        let tmp = tempfile::tempdir()?;
        let other = tempfile::tempdir_in(std::env::current_dir()?)?;
        let paths = Paths::sandbox(tmp.path())?;
        let _host = host::Host::start(paths.root())?;
        let mut base = Base::default();
        let id = base.boxes[0].id.clone();
        let exe = paths.documents.join("测试目标.exe");
        fs::copy(std::env::current_exe()?, &exe)?;
        for (index, dir) in [
            (1, paths.desktop.clone()),
            (2, other.path().canonicalize()?),
        ] {
            let name = format!("隔离样例 {index}.lnk");
            let target = dir.join(&name);
            let src = paths.desktop.join(&name);
            shell::probe_link(&exe, &paths.documents, &src, index)?;
            transfer::import(&paths, &mut base, &id, &src, true, true, |_| {
                backup::Decision::Cancel
            })?;
            let drag = transfer::prepare_drag(&paths, &base.boxes[0].items[0])?;
            let expected = fs::read(&drag.path)?;
            let source = shell_path(&drag.path)?;
            let dest = shell_path(&dir)?;
            assert_eq!(
                source.components().next() == dest.components().next(),
                index == 1
            );
            let wide: Vec<_> = dest.as_os_str().encode_wide().chain([0]).collect();
            let data = package(*uuid::Uuid::new_v4().as_bytes(), Some(&drag.path))?;
            let mut returned = DROPEFFECT_MOVE | DROPEFFECT_COPY;
            // 安全：宿主已初始化 OLE，两个路径均为新建的独占测试目录，COM 对象在当前 STA 完成投放。
            unsafe {
                let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
                let folder: IShellFolder = item.BindToHandler(None, &BHID_SFObject)?;
                let receiver: IDropTarget = folder.CreateViewObject(HWND::default())?;
                receiver.DragEnter(
                    &data,
                    MK_LBUTTON | MK_SHIFT,
                    POINTL::default(),
                    &mut returned,
                )?;
                returned = DROPEFFECT_MOVE | DROPEFFECT_COPY;
                receiver.Drop(&data, MK_SHIFT, POINTL::default(), &mut returned)?;
            }
            let done = effect(&data, drop_target::performed_format()?);
            eprintln!(
                "测试卷 {index}，返回 {:?}，回写 {done:?}，源仍存在 {}",
                returned,
                drag.path.exists()
            );
            assert_eq!(fs::read(&target)?, expected);
            shell::check_icon(&target, index as i32)?;
            let notice = transfer::finish_drag(&paths, &mut base, drag, true, returned.0, done)?;
            assert!(base.boxes[0].items.is_empty(), "{notice:?}");
            assert!(store::load(&paths)?.base.boxes[0].items.is_empty());
        }
        Ok(())
    }

    #[test]
    fn p18_sort_rejects_forged_or_expired_token() {
        // 仅当前 UI 线程正在拖动的对象可以触发内部排序。
        let token = *uuid::Uuid::new_v4().as_bytes();
        let data = package(token, None).unwrap();
        let fake = package(token, None).unwrap();
        assert!(internal_id(&data).is_none());
        {
            let _active = ActiveDrag::begin("item", &data, token).unwrap();
            assert_eq!(internal_id(&data).as_deref(), Some("item"));
            assert_eq!(internal_id(&fake), None);
            assert!(ActiveDrag::begin("nested", &fake, token).is_err());
        }
        assert!(internal_id(&data).is_none());
    }

    #[test]
    fn p19_out_roundtrip_and_effects() -> Result<()> {
        // 仅构造内存中的拖放数据，不访问桌面或执行链接。
        let p = Path::new(r"C:\隔离\例 子.lnk");
        let data = package([1; 16], Some(p))?;
        assert_eq!(drop_target::files(&data)?, vec![p.to_owned()]);
        assert_eq!(effect(&data, preferred()?), Some(DROPEFFECT_MOVE.0));
        let performed = drop_target::performed_format()?;
        assert_eq!(effect(&data, performed), None);
        for value in [DROPEFFECT_COPY, DROPEFFECT_NONE] {
            set_bytes(&data, performed, &value.0.to_le_bytes())?;
            assert_eq!(effect(&data, performed), Some(value.0));
        }
        let internal = package([2; 16], None)?;
        assert!(drop_target::files(&internal).is_err());
        Ok(())
    }
}
