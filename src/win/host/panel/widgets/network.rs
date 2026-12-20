//! 只读本机接口累计字节数，插件停用时释放上次快照。
use std::{cell::RefCell, time::Instant};
use windows::Win32::NetworkManagement::{
    IpHelper::{FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK},
    Ndis::IfOperStatusUp,
};

type Counters = Vec<(u64, u64, u64)>;

fn counters() -> Option<Counters> {
    let mut table = std::ptr::null_mut();
    // 安全：成功时系统分配包含 NumEntries 行的变长表。仅复制数值，释放后不保留引用。
    unsafe {
        GetIfTable2(&mut table).ok().ok()?;
        let rows = std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table)
                .cast::<windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2>(),
            (*table).NumEntries as usize,
        );
        let data = rows
            .iter()
            .filter(|r| r.OperStatus == IfOperStatusUp && r.Type != IF_TYPE_SOFTWARE_LOOPBACK)
            .map(|r| (r.InterfaceLuid.Value, r.InOctets, r.OutOctets))
            .collect();
        FreeMibTable(table.cast());
        Some(data)
    }
}

#[derive(Default)]
struct Meter {
    last: Option<(Instant, Counters)>,
    rates: Option<[f64; 2]>,
}
impl Meter {
    // 按接口匹配后再累加差值，新接口和重置的计数器先建立基线。
    fn update(&mut self, now: Instant, data: Option<Counters>) {
        self.rates = None;
        let old = self.last.take();
        let Some(current) = data else { return };
        if let Some((at, previous)) = old {
            let seconds = now.saturating_duration_since(at).as_secs_f64();
            if seconds > 0.0 {
                for &(id, down, up) in &current {
                    let Some(&(_, d, u)) = previous.iter().find(|r| r.0 == id) else {
                        continue;
                    };
                    if down >= d && up >= u {
                        let rates = self.rates.get_or_insert([0.; 2]);
                        rates[0] += (down - d) as f64 / seconds;
                        rates[1] += (up - u) as f64 / seconds;
                    }
                }
            }
        }
        self.last = Some((now, current));
    }
}

thread_local! {static METER: RefCell<Meter> = RefCell::default();}
pub(super) fn reset() {
    METER.replace(Meter::default());
}
pub(super) fn sample() {
    let data = counters();
    METER.with_borrow_mut(|m| m.update(Instant::now(), data));
}

// 首次采样、无在线接口或读取失败时不把未知值显示成零。
pub(super) fn view() -> [String; 2] {
    METER.with_borrow(|m| {
        m.rates
            .map_or_else(|| ["—".into(), "—".into()], |v| v.map(speed))
    })
}

fn speed(mut n: f64) -> String {
    if n < 1024. {
        return format!("{n:.0} B/s");
    }
    for unit in ["KiB", "MiB", "GiB", "TiB"] {
        n /= 1024.;
        if n < 1024. || unit == "TiB" {
            return format!("{n:.1} {unit}/s");
        }
    }
    unreachable!()
}

#[test]
fn network_rates() {
    let mut m = Meter::default();
    let at = Instant::now();
    let t = |n| at + std::time::Duration::from_millis(n);
    m.update(at, Some(vec![(1, 100, 300), (2, 200, 400)]));
    assert_eq!(m.rates, None);
    m.update(
        t(500),
        Some(vec![(2, 212, 404), (1, 600, 302), (3, 999999, 999999)]),
    );
    assert_eq!(m.rates, Some([1024., 12.]));
    assert_eq!(speed(1024.), "1.0 KiB/s");
    assert_eq!(speed(1048576.), "1.0 MiB/s");
    m.update(t(1500), Some(vec![(1, 0, 0)]));
    assert_eq!(m.rates, None);
    m.update(t(2500), Some(vec![(1, 0, 0)]));
    assert_eq!(m.rates, Some([0., 0.]));
    m.update(t(3500), None);
    m.update(t(4500), Some(vec![(1, 500, 500)]));
    assert_eq!(m.rates, None);
}

#[test]
fn network_local_table() {
    assert!(counters().is_some());
}
