use std::cell::RefCell;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Performance::*;
use windows::core::HSTRING;

type Lines = [String; 4];
type Snapshot = Arc<Mutex<Option<(Instant, Lines)>>>;
const INTERVAL: Duration = Duration::from_secs(1);
const DRIVE_FIXED: u32 = 3;

// 只在测试日志记录本机计数器错误，不在桌面窗口反复弹窗。
fn success(status: u32) -> bool {
    #[cfg(test)]
    if status != 0 {
        eprintln!("磁盘 PDH 查询失败：0x{status:08X}");
    }
    status == 0
}

// 只在工作线程持有查询及其两个子计数器，使用英文路径兼容本地化系统。
struct Query {
    handle: PDH_HQUERY,
    counters: [PDH_HCOUNTER; 2],
}

impl Drop for Query {
    fn drop(&mut self) {
        // 安全：查询由本对象独占，关闭时同步释放已添加的子计数器。
        unsafe { PdhCloseQuery(self.handle) };
    }
}

impl Query {
    fn open(letter: char) -> Option<Self> {
        let mut handle = PDH_HQUERY::default();
        // 安全：仅打开本机实时查询，输出地址有效，路径在同步调用期间存活。
        unsafe {
            if !success(PdhOpenQueryW(None, 0, &mut handle)) {
                return None;
            }
            let mut query = Self {
                handle,
                counters: Default::default(),
            };
            for (counter, op) in query.counters.iter_mut().zip(["Read", "Write"]) {
                let path = HSTRING::from(format!(r"\LogicalDisk({letter}:)\Disk {op} Bytes/sec"));
                if !success(PdhAddEnglishCounterW(handle, &path, 0, counter)) {
                    return None;
                }
            }
            Some(query)
        }
    }

    fn totals(&self) -> Option<[u64; 2]> {
        let mut totals = [0; 2];
        // 安全：句柄同属当前未关闭的查询，只读取采集成功且状态有效的累计字节。
        unsafe {
            if !success(PdhCollectQueryData(self.handle)) {
                return None;
            }
            for (counter, total) in self.counters.iter().zip(&mut totals) {
                let mut raw = PDH_RAW_COUNTER::default();
                if !success(PdhGetRawCounterValue(*counter, None, &mut raw))
                    || !matches!(raw.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
                {
                    return None;
                }
                *total = raw.FirstValue.try_into().ok()?;
            }
        }
        Some(totals)
    }
}

#[derive(Default)]
struct Drive {
    query: Option<Query>,
    retry: Option<Instant>,
    last: Option<(Instant, [u64; 2])>,
    free: Option<u64>,
    rates: Option<[f64; 2]>,
}

impl Drive {
    // 每个盘独立差分。首帧、计数回退、长时间中断或读取失败均不伪造零速。
    fn update(&mut self, now: Instant, free: Option<u64>, totals: Option<[u64; 2]>) {
        self.free = free;
        let previous = self.last.take();
        self.rates = None;
        let Some(current) = free.and(totals) else {
            self.query = None;
            return;
        };
        self.last = Some((now, current));
        if let Some((time, old)) = previous {
            let elapsed = now.saturating_duration_since(time).as_secs_f64();
            if elapsed > 0.0 && elapsed <= 5.0 && current[0] >= old[0] && current[1] >= old[1] {
                self.rates = Some(std::array::from_fn(|index| {
                    (current[index] - old[index]) as f64 / elapsed
                }));
            }
        }
    }

    fn lines(&self, letter: char, index: usize, count: usize) -> Lines {
        let [read, write] = self.rates.map_or_else(
            || ["—".into(), "—".into()],
            |rates| rates.map(|rate| format!("{}/s", bytes(rate))),
        );
        [
            format!("磁盘 {letter}:   {}/{count}", index + 1),
            self.free.map_or_else(
                || "磁盘不可用".into(),
                |free| format!("剩余 {}", bytes(free as f64)),
            ),
            read,
            write,
        ]
    }
}

fn bytes(mut value: f64) -> String {
    if value < 1024.0 {
        return format!("{value:.0} B");
    }
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB"] {
        value /= 1024.0;
        if value < 1024.0 || unit == "PiB" {
            return format!("{value:.1} {unit}");
        }
    }
    unreachable!()
}

pub(super) fn preview() -> Lines {
    Drive {
        free: Some(128 << 30),
        rates: Some([2097152.0, 65536.0]),
        ..Default::default()
    }
    .lines('C', 0, 2)
}

fn unavailable(message: &str) -> Lines {
    ["磁盘监控".into(), message.into(), "—".into(), "—".into()]
}

type Drives = std::collections::BTreeMap<char, Drive>;

// 仅枚举本地固定盘，跳过网络映射和可移动介质；盘符消失时释放对应查询。
fn sample(drives: &mut Drives) {
    // 安全：系统只返回盘符位图，不接收指针。
    let mask = unsafe { GetLogicalDrives() };
    let mut previous = std::mem::take(drives);
    for (bit, letter) in ('A'..='Z').enumerate() {
        if mask & (1 << bit) == 0 {
            continue;
        }
        let root = HSTRING::from(format!("{letter}:\\"));
        let mut available = 0;
        // 安全：根目录字符串和输出变量在调用期间有效，不访问用户文件。
        let free = unsafe {
            if GetDriveTypeW(&root) != DRIVE_FIXED {
                continue;
            }
            GetDiskFreeSpaceExW(&root, Some(&mut available), None, None)
                .ok()
                .map(|_| available)
        };
        let drive = drives
            .entry(letter)
            .or_insert_with(|| previous.remove(&letter).unwrap_or_default());
        // 计数器服务不可用时减少重试频率，容量仍独立刷新。
        let now = Instant::now();
        if free.is_some() && drive.query.is_none() && drive.retry.is_none_or(|time| now >= time) {
            drive.query = Query::open(letter);
            drive.retry = Some(now + INTERVAL * 30);
        }
        let totals = drive.query.as_ref().and_then(Query::totals);
        if totals.is_some() || free.is_none() {
            drive.retry = None;
        }
        drive.update(Instant::now(), free, totals);
    }
}

// 所有盘持续采样，按盘符每五秒切换展示，切页不丢失速度基线。
fn page(drives: &Drives, elapsed: Duration) -> Lines {
    if drives.is_empty() {
        return unavailable("磁盘不可用");
    }
    let index = (elapsed.as_secs() / 5) as usize % drives.len();
    let (&letter, drive) = drives.iter().nth(index).unwrap();
    drive.lines(letter, index, drives.len())
}

struct Monitor {
    _stop: mpsc::Sender<()>,
    latest: Snapshot,
}

thread_local! {
    static MONITOR: RefCell<Option<Monitor>> = const { RefCell::new(None) };
}

// 慢盘不阻塞窗口；关闭发送端会唤醒等待中的线程，正在进行的查询返回后自行退出。
pub(super) fn stop() {
    MONITOR.replace(None);
}

pub(super) fn start() {
    stop();
    let (sender, receiver) = mpsc::channel();
    let latest: Snapshot = Arc::default();
    let output = latest.clone();
    let worker = std::thread::Builder::new().spawn(move || {
        let mut drives = Drives::new();
        let start = Instant::now();
        loop {
            sample(&mut drives);
            let lines = page(&drives, start.elapsed());
            *output.lock().unwrap() = Some((Instant::now(), lines));
            if receiver.recv_timeout(INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout) {
                break;
            }
        }
    });
    if worker.is_ok() {
        MONITOR.replace(Some(Monitor {
            _stop: sender,
            latest,
        }));
    }
}

pub(super) fn view() -> Lines {
    MONITOR.with_borrow(|slot| {
        let Some(monitor) = slot else {
            return unavailable("磁盘不可用");
        };
        match monitor.latest.lock().unwrap().as_ref() {
            Some((time, lines)) if time.elapsed() <= INTERVAL * 5 => lines.clone(),
            Some(_) => unavailable("磁盘不可用"),
            None => unavailable("正在采样"),
        }
    })
}

// 仅测试时观察快照身份，确认恢复后不再引用休眠前的数据。
#[cfg(test)]
pub(in crate::win::host) fn snapshot() -> Option<Snapshot> {
    MONITOR.with_borrow(|slot| slot.as_ref().map(|monitor| monitor.latest.clone()))
}

#[test]
fn disk_simulated_states() {
    let mut drives = Drives::new();
    let now = Instant::now();
    assert_eq!(page(&drives, Duration::ZERO)[1], "磁盘不可用");
    for (letter, free) in [('C', 0), ('D', 1 << 40)] {
        let drive = drives.entry(letter).or_default();
        drive.update(now, Some(free), Some([10, 20]));
        assert!(drive.rates.is_none());
        drive.update(now + INTERVAL * 2, Some(free), Some([2058, 20]));
    }
    let first = page(&drives, Duration::ZERO);
    assert_eq!(first, ["磁盘 C:   1/2", "剩余 0 B", "1.0 KiB/s", "0 B/s"]);
    let second = page(&drives, INTERVAL * 5);
    assert_eq!(second[0], "磁盘 D:   2/2");
    assert_eq!(second[1], "剩余 1.0 TiB");
    drives.remove(&'C');
    assert_eq!(page(&drives, INTERVAL * 5)[0], "磁盘 D:   1/1");

    // 断连、重连、计数回退和长间隔都要重建基线，不能显示虚假的吞吐峰值。
    let drive = drives.get_mut(&'D').unwrap();
    drive.update(now + INTERVAL * 3, None, None);
    assert_eq!(drive.lines('D', 0, 1)[1], "磁盘不可用");
    drive.update(now + INTERVAL * 4, Some(99), None);
    assert_eq!(drive.lines('D', 0, 1)[1..], ["剩余 99 B", "—", "—"]);
    for (seconds, counts) in [(5, [100, 200]), (6, [1, 1]), (60, [200, 300])] {
        drive.update(now + INTERVAL * seconds, Some(99), Some(counts));
        assert!(drive.rates.is_none());
    }
    drive.update(now + INTERVAL * 61, Some(98), Some([210, 330]));
    assert_eq!(drive.rates, Some([10.0, 30.0]));
}

#[test]
fn disk_local_sample() {
    let mut drives = Drives::new();
    sample(&mut drives);
    std::thread::sleep(INTERVAL);
    sample(&mut drives);
    for (index, (&letter, drive)) in drives.iter().enumerate() {
        eprintln!("{:?}", drive.lines(letter, index, drives.len()));
    }
    assert!(drives.values().any(|drive| drive.free.is_some()));
}
