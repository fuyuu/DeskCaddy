//! Shell STA 只传回独立的预乘 BGRA 像素，不跨线程持有图标句柄。

use crate::{
    model::Item,
    session::{Paths, shell_path},
    store,
};
use anyhow::{Result, ensure};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, SIZE, WAIT_FAILED, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, PostMessageW, QS_ALLINPUT, TranslateMessage, WM_APP, WM_QUIT,
};
use windows::core::PCWSTR;

pub(super) const WM_ICONS: u32 = WM_APP + 7;

/// 同一条目在文件变更或跨 DPI 后不能复用旧像素。
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct IconKey {
    id: String,
    version: u64,
    size: u32,
}

struct Entry {
    // 链接变化时保留旧像素直到新结果到达，避免中间帧显示问号。
    stale: bool,
    pixels: Option<Vec<u8>>,
    used: u64,
}

/// 只统计缓存内预乘 BGRA 数据的字节数，不包含进程、合成设备或在途消息。
struct IconCache {
    entries: HashMap<IconKey, Entry>,
    // 同一条目在桌面和详情页可能需要不同尺寸，回传时必须匹配完整请求。
    pending: HashSet<IconKey>,
    visible: HashSet<IconKey>,
    clock: u64,
    bytes: usize,
    limit: usize,
}

impl Default for IconCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            pending: HashSet::new(),
            visible: HashSet::new(),
            clock: 0,
            bytes: 0,
            limit: 8 * 1024 * 1024,
        }
    }
}

impl IconCache {
    /// 同一批请求共享当前视口快照，不淘汰另一视口仍在使用的图标。
    fn request(&mut self, key: IconKey) -> bool {
        if self.pending.contains(&key) || self.entries.get(&key).is_some_and(|e| !e.stale) {
            return false;
        }
        self.pending
            .retain(|old| old.id != key.id || self.visible.contains(old));
        self.entries.retain(|old, value| {
            if old.id == key.id && old != &key && !self.visible.contains(old) {
                self.bytes -= value.pixels.as_ref().map_or(0, Vec::len);
                false
            } else {
                true
            }
        });
        self.pending.insert(key);
        true
    }

    /// 过期或已取消的任务不得写回。失败结果占位，防止每次绘制都发起相同请求。
    fn complete(&mut self, key: IconKey, pixels: Option<Vec<u8>>) -> bool {
        if !self.pending.remove(&key) {
            return false;
        }
        let pixels = pixels.filter(|p| {
            p.len() == key.size as usize * key.size as usize * 4 && p.len() <= self.limit
        });
        // 同一键刷新时只计一次内存，像素未变时也不唤醒窗口绘制。
        if let Some(old) = self.entries.get_mut(&key) {
            if old.pixels == pixels {
                old.stale = false;
                return false;
            }
            self.bytes -= old.pixels.as_ref().map_or(0, Vec::len);
            self.entries.remove(&key);
        }
        let len = pixels.as_ref().map_or(0, Vec::len);
        while self.bytes() + len > self.limit || self.entries.len() >= 2048 {
            let Some(old) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&old) {
                self.bytes -= entry.pixels.map_or(0, |v| v.len());
            }
        }
        self.clock += 1;
        self.entries.insert(
            key,
            Entry {
                stale: false,
                pixels,
                used: self.clock,
            },
        );
        self.bytes += len;
        true
    }

    /// 只有实际绘制时刷新访问顺序，预取项优先让位于可见图标。
    fn get(&mut self, key: &IconKey) -> Option<&[u8]> {
        let entry = self.entries.get_mut(key)?;
        self.clock += 1;
        entry.used = self.clock;
        entry.pixels.as_deref()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    fn clear(&mut self) {
        self.pending.clear();
        self.visible.clear();
        self.entries.clear();
        self.bytes = 0;
    }
}

/// 工作线程使用的图像与内存设备上下文只在本次转换期间有效。
struct Bitmap(HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        // 安全：GetImage 返回的位图由调用方持有，从未选入设备上下文。
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// 只取条目本身的 Shell 图标，不生成文档缩略图或启动链接。
fn read_icon(paths: &Paths, path: &Path, size: u32) -> Result<Vec<u8>> {
    ensure!((1..=1024).contains(&size), "图标尺寸无效");
    // 限制 Shell 读取期间的写入及同名替换，避免读取图标时改写快捷方式。
    let path = &paths.read_target(path)?;
    let directory = path.is_dir();
    let file = std::fs::File::options()
        .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS.0)
        .read(true)
        .share_mode(
            windows::Win32::Storage::FileSystem::FILE_SHARE_READ.0
                | windows::Win32::Storage::FileSystem::FILE_SHARE_WRITE.0,
        )
        .open(path)?;
    let (actual, _) = crate::links::inspect_handle(&file, path, directory)?;
    let path = wide(&shell_path(&actual)?);
    let side = size as i32;
    // 安全：Shell STA 已初始化，路径以零结尾。位图和 COM 引用均在本线程释放。
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
        let bitmap = Bitmap(factory.GetImage(SIZE { cx: side, cy: side }, SIIGBF_ICONONLY)?);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: side,
                biHeight: -side,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut dims = BITMAP::default();
        ensure!(
            GetObjectW(
                bitmap.0.into(),
                size_of::<BITMAP>() as i32,
                Some((&raw mut dims).cast())
            ) > 0
                && dims.bmWidth == side
                && dims.bmHeight.abs() == side,
            "Shell 返回图标尺寸不符"
        );
        let mut pixels = vec![0u8; (size * size * 4) as usize];
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.is_invalid(), "无法创建设备上下文");
        // 安全：32 位自上而下 DIB 每行恰好 size*4 字节，目标缓冲区覆盖所有扫描行。
        let lines = GetDIBits(
            dc,
            bitmap.0,
            0,
            size,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);
        ensure!(lines == side, "图标像素读取不完整");
        // 一些图标提供程序返回直通 Alpha，另一些已预乘。仅在半透明通道越界时做整图转换，
        // 完全透明处始终清零，避免缩放后出现彩边。
        let straight = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] != 0 && p[..3].iter().any(|&c| c > p[3]));
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let alpha = u16::from(pixel[3]);
            if straight || alpha == 0 {
                for channel in &mut pixel[..3] {
                    *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
                }
            }
        }
        Ok(pixels)
    }
}

type Job = (IconKey, PathBuf);
use super::shell::{self, Open, Opened};
enum Update {
    Opened(Opened),
    Loaded(IconKey, Option<Vec<u8>>),
    Changed(Vec<IconKey>),
}

/// 只保留最新视口的任务。退出用 None 表示，旧的滚动请求不在后台排队。
struct Queue {
    // 启动与视口预取分开排队，滚动或折叠不会丢失已确认的点击。
    opens: Mutex<VecDeque<Open>>,
    jobs: Mutex<Option<VecDeque<Job>>>,
    wake: OwnedHandle,
}
impl Queue {
    fn replace(&self, jobs: Option<VecDeque<Job>>) {
        *self.jobs.lock().unwrap() = jobs;
        // 安全：事件由共享队列持有，在线程退出前不会关闭。
        unsafe {
            let _ = SetEvent(HANDLE(self.wake.as_raw_handle()));
        }
    }
}

/// 在收纳目录监听写入、改名和替换，不轮询文件。首次移入前监听其父目录。
struct Watch(HANDLE);
impl Watch {
    fn new(paths: &Paths) -> Result<Self> {
        let items = paths.checked_path(&paths.data.join("Items"))?;
        let dir = wide(if items.is_dir() { &items } else { &paths.data });
        // 安全：目录缓冲区以零结尾，系统复制路径，通知句柄归守卫所有。
        Ok(Self(unsafe {
            FindFirstChangeNotificationW(
                PCWSTR(dir.as_ptr()),
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )?
        }))
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        // 安全：只关闭本线程创建的文件变化通知句柄。
        unsafe {
            let _ = FindCloseChangeNotification(self.0);
        }
    }
}

/// 目录通知可能来自无关文件或 Shell 自身的读取。只在实际标识、长度或修改时间变化时刷新。
fn stamp(paths: &Paths, path: &Path) -> Option<(crate::links::Identity, u64, u64)> {
    let (actual, identity) = crate::links::inspect_target(paths, path).ok()?;
    let meta = std::fs::metadata(actual).ok()?;
    Some((identity, meta.last_write_time(), meta.len()))
}

/// 独立 STA 在空闲时等待消息、任务事件和文件变化，处理任务间隙也分发 COM 消息。
fn shell_loop(paths: Paths, queue: Arc<Queue>, tx: mpsc::SyncSender<Update>, control: usize) {
    let send = |update| {
        if tx.send(update).is_ok() && control != 0 {
            // 安全：只投递无指针的唤醒消息，宿主在销毁控制窗前停止本线程。
            unsafe {
                let _ = PostMessageW(Some(HWND(control as _)), WM_ICONS, WPARAM(0), LPARAM(0));
            }
        }
    };
    let mut watch = Watch::new(&paths).ok();
    // 按条目记录一次文件状态，文件变化时再让该条目的全部尺寸失效。
    let mut stamps = HashMap::<String, (PathBuf, IconKey, _)>::new();
    // 只有完成一批图标提取后才安排一次空闲回收，不给空闲进程增加周期唤醒。
    let mut cleanup = false;
    loop {
        let mut handles = vec![HANDLE(queue.wake.as_raw_handle())];
        if let Some(w) = &watch {
            handles.push(w.0);
        }
        let wait = match queue.jobs.lock().unwrap().as_ref() {
            None => break,
            Some(jobs) if jobs.is_empty() && queue.opens.lock().unwrap().is_empty() => {
                if cleanup {
                    2000
                } else {
                    INFINITE
                }
            }
            _ => 0,
        };
        // 安全：所有等待句柄在调用期间有效；只在当前 STA 分发当前队列的消息。
        unsafe {
            let signal =
                MsgWaitForMultipleObjectsEx(Some(&handles), wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            if signal == WAIT_FAILED {
                break;
            }
            if cleanup && wait != 0 && signal == windows::Win32::Foundation::WAIT_TIMEOUT {
                // 安全：当前 STA 已初始化，提取器与位图已经释放，仅请求 COM 回收可卸载的闲置库。
                windows::Win32::System::Com::CoFreeUnusedLibrariesEx(0, None);
                cleanup = false;
            }
            if let Some(w) = &watch
                && signal.0 == WAIT_OBJECT_0.0 + 1
            {
                let _ = FindNextChangeNotification(w.0);
                watch = Watch::new(&paths).ok();
                // 只通知文件身份、大小或修改时间实际变化的条目，保留其他文件的监听记录。
                let mut changed = Vec::new();
                stamps.retain(|_, (path, key, prior)| {
                    if stamp(&paths, path) == *prior {
                        return true;
                    }
                    changed.push(key.clone());
                    false
                });
                if !changed.is_empty() {
                    send(Update::Changed(changed));
                }
            }
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // 优先处理用户点击，系统确认期间不持有队列锁。
        let request = queue.opens.lock().unwrap().pop_front();
        if let Some(request) = request {
            let result = shell::open(&paths, &request.item);
            send(Update::Opened(Opened { request, result }));
            continue;
        }
        let next = queue
            .jobs
            .lock()
            .unwrap()
            .as_mut()
            .and_then(VecDeque::pop_front);
        if let Some((key, path)) = next {
            let prior = stamp(&paths, &path);
            let pixels = prior.and_then(|_| read_icon(&paths, &path, key.size).ok());
            cleanup = true;
            if stamps.len() >= 2048 && !stamps.contains_key(&key.id) {
                // 记录达到上限时只淘汰一条，避免所有视口反复清空重载。
                if let Some(old) = stamps.keys().next().cloned() {
                    if let Some((_, k, _)) = stamps.remove(&old) {
                        send(Update::Changed(vec![k]));
                    }
                }
            }
            stamps.insert(key.id.clone(), (path, key.clone(), prior));
            send(Update::Loaded(key, pixels));
        }
    }
}

/// 所有盒子共用一份像素预算。UI 不持有 Shell 接口，按条目身份寻找需要重绘的窗口。
pub(crate) struct Icons {
    opened: Vec<Opened>,
    cache: IconCache,
    version: u64,
    views: HashMap<String, Vec<Job>>,
    queue: Arc<Queue>,
    rx: mpsc::Receiver<Update>,
    worker: Option<JoinHandle<()>>,
}

impl Icons {
    /// 只检查当前盒可见区，其他盒的慢链接不应拖住本盒刷新。
    pub(super) fn loading(&self, id: &str) -> bool {
        self.views
            .get(id)
            .is_some_and(|jobs| jobs.iter().any(|(key, _)| self.cache.pending.contains(key)))
    }

    /// 供隔离窗口测试核对当前请求范围与独立像素占用。
    #[cfg(test)]
    pub(crate) fn stats(&self, id: &str) -> (usize, usize, u64) {
        (
            self.views.get(id).map_or(0, Vec::len),
            self.cache.bytes(),
            self.version,
        )
    }

    pub fn start(paths: Paths, control: HWND) -> Result<Self> {
        // 安全：匿名自动复位事件由 OwnedHandle 独占，最后一个队列引用释放时关闭。
        let wake =
            unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, false, false, None)?.0) };
        let queue = Arc::new(Queue {
            opens: Mutex::new(VecDeque::new()),
            jobs: Mutex::new(Some(VecDeque::new())),
            wake,
        });
        let shared = queue.clone();
        // 消息循环繁忙时限制在途结果，防止快速滚动让未消费像素持续累积。
        let (tx, rx) = mpsc::sync_channel(8);
        let address = control.0 as usize;
        let worker = std::thread::Builder::new()
            .name("DeskCaddy Shell STA".into())
            .spawn(move || {
                // 安全：全新线程独立初始化 COM，所有局部接口退出循环后才反初始化。
                unsafe {
                    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
                        return;
                    }
                    shell_loop(paths, shared, tx, address);
                    CoUninitialize();
                }
            })?;
        Ok(Self {
            opened: Vec::new(),
            cache: IconCache::default(),
            version: 0,
            views: HashMap::new(),
            queue,
            rx,
            worker: Some(worker),
        })
    }

    /// 仅提交可见区及相邻行。折叠和销毁传入空集合，立即撤掉尚未开始的请求。
    pub fn show(&mut self, id: &str, paths: &Paths, items: &[Item], size: u32) {
        let jobs: Vec<_> = items
            .iter()
            .filter(|it| {
                (it.target.is_some() || crate::backup::valid_link_name(&it.name))
                    && uuid::Uuid::parse_str(&it.id).is_ok_and(|v| v.to_string() == it.id)
            })
            .map(|it| {
                (
                    IconKey {
                        id: it.id.clone(),
                        version: self.version,
                        size,
                    },
                    store::item_path(paths, it),
                )
            })
            .collect();
        if self
            .views
            .get(id)
            .map_or(jobs.is_empty(), |old| old == &jobs)
        {
            return;
        }
        if jobs.is_empty() {
            self.views.remove(id);
            // 最后一个视口收起时同时释放滚动离屏的旧像素，递增版本使在途结果失效。
            // 仍有其他视口时保留共享缓存，避免单盒反复展开造成 Shell 重读。
            if self.views.is_empty() {
                self.reset();
                return;
            }
        } else {
            self.views.insert(id.into(), jobs);
        }
        self.schedule();
    }

    /// 视口变化和文件更新共享调度逻辑，只提取缺失或标记为过期的图标。
    fn schedule(&mut self) {
        let mut pending = VecDeque::new();
        self.cache.pending.clear();
        // 先收集所有可见尺寸，使调度结果与 HashMap 的遍历顺序无关。
        self.cache.visible.clear();
        self.cache
            .visible
            .extend(self.views.values().flatten().map(|(key, _)| key.clone()));
        for job in self.views.values().flatten() {
            let key = &job.0;
            if self.cache.request(key.clone()) {
                pending.push_back(job.clone());
            }
        }
        self.queue.replace(Some(pending));
    }

    pub fn pixels(&mut self, item: &Item, size: u32) -> Option<&[u8]> {
        self.cache.get(&IconKey {
            id: item.id.clone(),
            version: self.version,
            size,
        })
    }

    /// 设备重建和目录替换时切换版本，旧线程结果无法写入新缓存。
    pub fn reset(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.cache.clear();
        self.views.clear();
        self.queue.replace(Some(VecDeque::new()));
    }

    /// 由现有 STA 接收点击请求，不在窗口线程等待系统确认。
    pub(super) fn open(&self, request: Open) -> Result<()> {
        ensure!(
            self.worker.as_ref().is_some_and(|w| !w.is_finished()),
            "Shell 线程不可用"
        );
        let mut opens = self.queue.opens.lock().unwrap();
        opens.push_back(request);
        // 安全：事件归共享队列持有，在本次调用期间不会关闭。
        if let Err(err) = unsafe { SetEvent(HANDLE(self.queue.wake.as_raw_handle())) } {
            opens.pop_back();
            return Err(err.into());
        }
        Ok(())
    }

    pub(super) fn take_opened(&mut self) -> Vec<Opened> {
        std::mem::take(&mut self.opened)
    }

    /// 合并一批完成通知，每个盒子至多重绘一次。
    pub fn drain(&mut self) -> BTreeSet<String> {
        let mut dirty = BTreeSet::new();
        while let Ok(update) = self.rx.try_recv() {
            match update {
                Update::Opened(done) => self.opened.push(done),
                Update::Changed(keys) => {
                    // 仅标记仍在缓存中的同版本条目。离屏图标等再次滚入视口时刷新。
                    let changed: HashSet<_> = keys.into_iter().map(|k| (k.id, k.version)).collect();
                    let mut refresh = false;
                    for (key, entry) in &mut self.cache.entries {
                        if changed.contains(&(key.id.clone(), key.version)) {
                            entry.stale = true;
                            refresh = true;
                        }
                    }
                    if refresh {
                        self.schedule();
                    }
                }
                Update::Loaded(key, pixels) => {
                    if self.cache.complete(key.clone(), pixels) {
                        for (id, jobs) in &self.views {
                            if jobs.iter().any(|(k, _)| *k == key) {
                                dirty.insert(id.clone());
                            }
                        }
                    }
                }
            }
        }
        dirty
    }
}

impl Drop for Icons {
    fn drop(&mut self) {
        self.queue.replace(None);
        // 先断开接收端，满队列上的发送操作才能退出，避免关闭窗口时互等。
        drop(std::mem::replace(&mut self.rx, mpsc::channel().1));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, version: u64) -> IconKey {
        IconKey {
            id: id.into(),
            version,
            size: 40,
        }
    }

    #[test]
    fn p17_open_missing_link_reports_request() -> Result<()> {
        // 只请求不存在的隔离链接，确认失败也能带回原条目和会话标识。
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut sta = Icons::start(paths, HWND::default())?;
        let item = Item::new("已移除.url");
        sta.open(Open {
            item: item.clone(),
            token: Some(17),
        })?;
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sta.opened.is_empty() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
            sta.drain();
        }
        let result = sta.take_opened().pop().expect("未返回启动结果");
        assert_eq!(result.request.item, item);
        assert_eq!(result.request.token, Some(17));
        assert!(result.result.unwrap_err().to_string().contains("无法读取"));
        Ok(())
    }

    /// 复现桌面盒与详情页同时显示四项，大小不同且详情页只覆盖其中三项。
    #[test]
    fn r13_desktop_and_detail_keep_all_icons() -> Result<()> {
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let mut items = Vec::new();
        for i in 0..4 {
            let item = Item::new(&format!("入口{i}.url"));
            let path = store::item_path(&paths, &item);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, b"[InternetShortcut]\r\nURL=about:blank\r\n")?;
            items.push(item);
        }
        let mut icons = Icons::start(paths.clone(), HWND::default())?;
        let panel = ":panel-files";
        for (size, start) in [(35, 0), (40, 0), (40, 1), (50, 0), (70, 1), (25, 0)] {
            icons.show("box", &paths, &items, size);
            icons.show(panel, &paths, &items[start..start + 3], 25);
            let end = Instant::now() + Duration::from_secs(8);
            while (icons.loading("box") || icons.loading(panel)) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
                icons.drain();
            }
            let ready = items
                .iter()
                .filter(|it| icons.pixels(it, size).is_some())
                .count();
            assert_eq!(ready, 4, "桌面图标缺失，尺寸 {size}");
            for it in &items {
                assert!(
                    icons
                        .pixels(it, size)
                        .unwrap()
                        .chunks_exact(4)
                        .any(|p| p[3] > 0)
                );
            }
            for (k, _) in &icons.views[panel] {
                assert_eq!(icons.cache.get(k).map(<[u8]>::len), Some(25 * 25 * 4));
            }
        }
        // 删除后同一条目的列表和桌面像素同时失效，不能留下错误的旧图标。
        icons.show("box", &paths, &items, 40);
        let wait = |icons: &mut Icons| {
            let end = Instant::now() + Duration::from_secs(8);
            while (icons.loading("box") || icons.loading(panel)) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
                icons.drain();
            }
        };
        wait(&mut icons);
        assert!(icons.pixels(&items[0], 40).is_some() && icons.pixels(&items[0], 25).is_some());
        std::fs::remove_file(store::item_path(&paths, &items[0]))?;
        let end = Instant::now() + Duration::from_secs(6);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            icons.drain();
            if icons.pixels(&items[0], 40).is_none() && icons.pixels(&items[0], 25).is_none() {
                break;
            }
        }
        assert!(icons.pixels(&items[0], 40).is_none() && icons.pixels(&items[0], 25).is_none());
        icons.show("box", &paths, &items[1..], 25);
        icons.show(panel, &paths, &[], 0);
        wait(&mut icons);
        assert!(items[1..].iter().all(|it| icons.pixels(it, 25).is_some()));
        Ok(())
    }

    #[test]
    fn p16_grid_shell_pixels_and_replacement() -> Result<()> {
        use std::time::Duration;
        let tmp = tempfile::tempdir()?;
        let paths = Paths::sandbox(tmp.path())?;
        let item = Item::new("中文 测试.url");
        let link = store::item_path(&paths, &item);
        std::fs::create_dir_all(link.parent().unwrap())?;
        std::fs::write(&link, b"[InternetShortcut]\r\nURL=about:blank\r\n")?;
        let mut icons = Icons::start(paths.clone(), HWND::default())?;
        for size in [40, 50, 60, 80] {
            icons.show("box", &paths, std::slice::from_ref(&item), size);
            let Update::Loaded(key, pixels) = icons.rx.recv_timeout(Duration::from_secs(12))?
            else {
                panic!("意外失效");
            };
            let pixels = pixels.expect("Shell 图标必须可读取");
            assert_eq!(pixels.len(), (size * size * 4) as usize);
            assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[3] != 0));
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[..3].iter().all(|c| *c <= p[3]))
            );
            assert!(icons.cache.complete(key, Some(pixels)));
            assert_eq!(icons.cache.bytes(), (size * size * 4) as usize);
        }
        // 文件被替换后应收到系统通知，不通过定时扫描发现。
        // 统一使用隔离根规范路径，避免 Windows 把同一目录的别名误判为跨卷操作。
        std::fs::rename(&link, link.with_file_name("旧.url"))?;
        std::fs::write(
            &link,
            b"[InternetShortcut]\r\nURL=about:blank#replacement\r\n",
        )?;
        let end = std::time::Instant::now() + Duration::from_secs(5);
        // 文件替换不再导致整批缓存清空。模拟消息处理，确认重读期间像素连续可用。
        let Update::Changed(keys) = icons
            .rx
            .recv_timeout(end.saturating_duration_since(std::time::Instant::now()))?
        else {
            panic!("未收到替换通知")
        };
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].id, item.id);
        icons.cache.entries.get_mut(&keys[0]).unwrap().stale = true;
        icons.schedule();
        assert!(icons.pixels(&item, 80).is_some());
        while icons.loading("box") && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            icons.drain();
            assert!(icons.pixels(&item, 80).is_some());
        }
        assert!(!icons.loading("box"));
        assert_eq!(icons.version, 0);
        assert_eq!(icons.cache.bytes(), 80 * 80 * 4);
        // 删除真实文件后仍需切换到缺失占位，避免永久显示旧图标。
        std::fs::remove_file(&link)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            if icons.drain().contains("box") {
                break;
            }
        }
        assert!(icons.pixels(&item, 80).is_none());
        assert_eq!(icons.version, 0);
        Ok(())
    }

    #[test]
    fn refresh_keeps_pixels_until_replacement() {
        // 预先缓存两项，刷新一项时另一项无需重新提取，完全相同的像素跳过重绘。
        let mut cache = IconCache::default();
        let a = key("a", 1);
        let b = key("b", 1);
        for k in [&a, &b] {
            assert!(cache.request(k.clone()));
            assert!(cache.complete(k.clone(), Some(vec![1; 6400])));
        }
        cache.entries.get_mut(&a).unwrap().stale = true;
        assert!(cache.request(a.clone()));
        assert!(!cache.request(b.clone()));
        assert!(cache.get(&a).is_some() && cache.get(&b).is_some());
        assert!(!cache.complete(a.clone(), Some(vec![1; 6400])));
        assert!(!cache.request(a));
        assert_eq!(cache.bytes(), 12800);
    }

    #[test]
    fn p16_grid_stale() {
        let mut cache = IconCache::default();
        assert!(cache.request(key("a", 1)));
        assert!(!cache.request(key("a", 1)));
        assert!(cache.request(key("a", 2)));
        assert!(cache.complete(key("a", 2), Some(vec![255; 6400])));
        assert!(!cache.complete(key("a", 1), Some(vec![0; 6400])));
        assert_eq!(cache.get(&key("a", 2)).unwrap()[0], 255);
    }

    #[test]
    fn p16_grid_dpi_failure_and_budget() {
        let mut cache = IconCache::default();
        let old = key("a", 1);
        let new = IconKey {
            size: 80,
            ..old.clone()
        };
        assert!(cache.request(old.clone()));
        assert!(cache.request(new.clone()));
        assert!(!cache.complete(old, Some(vec![1; 6400])));
        assert!(cache.complete(new.clone(), None));
        assert!(!cache.request(new));
        assert_eq!(cache.bytes(), 0);
        for i in 0..100 {
            let k = IconKey {
                size: 160,
                ..key(&i.to_string(), 2)
            };
            assert!(cache.request(k.clone()));
            assert!(cache.complete(k, Some(vec![7; 160 * 160 * 4])));
            assert!(cache.bytes() <= 8 * 1024 * 1024);
        }
        assert_eq!(cache.bytes(), 81 * 160 * 160 * 4);
    }

    #[test]
    fn p24_cache_folded_views_release_pixels() -> Result<()> {
        // 走真实视口更新路径，不能在测试中手动调用 clear 代替折叠。
        let root = tempfile::tempdir()?;
        let paths = Paths::sandbox(root.path())?;
        let mut icons = Icons::start(paths.clone(), HWND::default())?;
        let item = Item::new("样例.url");
        let path = store::item_path(&paths, &item);
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(path, b"[InternetShortcut]\r\nURL=about:blank\r\n")?;
        icons.show("box", &paths, std::slice::from_ref(&item), 50);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while icons.cache.bytes() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            icons.drain();
        }
        assert_eq!(icons.cache.bytes(), 10000);
        icons.show("box", &paths, &[], 50);
        assert_eq!(icons.cache.bytes(), 0);
        assert!(icons.cache.pending.is_empty());
        // 反复切换时旧结果不得重新占用缓存，后台线程不再持有已折叠视口的请求。
        for _ in 0..1000 {
            icons.show("box", &paths, std::slice::from_ref(&item), 50);
            let issued = icons.version;
            icons.show("box", &paths, &[], 50);
            icons.drain();
            assert_ne!(issued, icons.version);
            assert_eq!(icons.cache.bytes(), 0);
            assert!(icons.views.is_empty() && icons.cache.pending.is_empty());
        }
        Ok(())
    }

    #[test]
    fn p24_cache() {
        let mut cache = IconCache {
            limit: 12800,
            ..Default::default()
        };
        for id in ["a", "b"] {
            assert!(cache.request(key(id, 1)));
            assert!(cache.complete(key(id, 1), Some(vec![0; 6400])));
        }
        assert!(cache.get(&key("a", 1)).is_some());
        assert!(cache.request(key("c", 1)));
        assert!(cache.complete(key("c", 1), Some(vec![0; 6400])));
        assert_eq!(cache.bytes(), 12800);
        assert!(cache.get(&key("a", 1)).is_some());
        assert!(cache.get(&key("b", 1)).is_none());
        for _ in 0..1000 {
            assert!(cache.request(key("pending", 1)));
            cache.clear();
            assert!(!cache.complete(key("pending", 1), Some(vec![0; 6400])));
            assert_eq!(cache.bytes(), 0);
        }
    }
}
