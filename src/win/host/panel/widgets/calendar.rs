//! 浏览月份仅存在于当前窗口线程，回到今天后自动跟随本地日期跨月。
use super::{Cell, GetLocalTime};
thread_local! {static MONTH:Cell<Option<i32>>=const{Cell::new(None)};}

pub(super) fn reset() {
    MONTH.set(None)
}
pub(crate) struct View {
    pub title: String,
    pub start: i32,
    pub today: i32,
    pub days: Vec<(i32, String, bool)>,
}

fn today() -> (i32, i32) {
    // 安全：系统按值返回本地日期，没有外借指针。
    let t = unsafe { GetLocalTime() };
    (
        i32::from(t.wYear) * 12 + i32::from(t.wMonth) - 1,
        t.wDay.into(),
    )
}

/// 按绘制宽度换算客户区，三个尺寸及系统缩放共用命中范围。
pub(super) fn click(x: i32, y: i32, width: i32) -> bool {
    if width <= 0 || x < 0 || x >= width || y * 320 < 302 * width || y * 320 >= 344 * width {
        return false;
    }
    let delta = x * 3 / width - 1;
    if delta == 0 {
        reset()
    } else {
        let month = MONTH.get().unwrap_or_else(|| today().0);
        MONTH.set(Some((month + delta).clamp(1902 * 12, 2101 * 12 - 1)));
    }
    true
}

/// 公历年内序号从 1 起算，世纪年仅在能被 400 整除时闰。
fn lengths(y: i32) -> [i32; 12] {
    [
        31,
        28 + i32::from(y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)),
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
    ]
}

// 由本机 .NET ChineseLunisolarCalendar 的 ToDateTime、GetLeapMonth 和
// GetDaysInMonth 生成。1901–2100 每年记录春节序号、闰月顺序号（无则 0）、
// 从低位起每月是否有三十日。首年供 1902 年春节前回查。
#[rustfmt::skip]
const YEARS:[(i32,i32,i32);200]=[
    (50,0,0x752),(39,0,0xea5),(29,6,0x164a),(47,0,0x64b),(35,0,0xa9b),
    (25,5,0x1556),(44,0,0x56a),(33,0,0xb59),(22,3,0x1752),(41,0,0x752),
    (30,7,0x1b25),(49,0,0xb25),(37,0,0xa4b),(26,6,0x14ab),(45,0,0x2ad),
    (34,0,0x56b),(23,3,0xb69),(42,0,0xda9),(32,8,0x1d92),(51,0,0xe92),
    (39,0,0xd25),(28,6,0x1a4d),(47,0,0xa56),(36,0,0x2b6),(24,5,0x15b5),
    (44,0,0x6d4),(33,0,0xea9),(23,3,0x1e92),(41,0,0xe92),(30,7,0xd26),
    (48,0,0x52b),(37,0,0xa57),(26,6,0x12b6),(45,0,0xb5a),(35,0,0x6d4),
    (24,4,0xec9),(42,0,0x749),(31,8,0x1693),(50,0,0xa93),(39,0,0x52b),
    (27,7,0xa5b),(46,0,0xaad),(36,0,0x56a),(25,5,0x1b55),(44,0,0xba4),
    (33,0,0xb49),(22,3,0x1a93),(41,0,0xa95),(29,8,0x152d),(48,0,0x536),
    (37,0,0xaad),(27,6,0x15aa),(45,0,0x5b2),(34,0,0xda5),(24,4,0x1d4a),
    (43,0,0xd4a),(31,9,0xa95),(49,0,0xa97),(39,0,0x556),(28,7,0xab5),
    (46,0,0xad5),(36,0,0x6d2),(25,5,0xea5),(44,0,0xea5),(33,0,0x64a),
    (21,4,0xc97),(40,0,0xa9b),(30,8,0x155a),(48,0,0x56a),(37,0,0xb69),
    (27,6,0x1752),(46,0,0xb52),(34,0,0xb25),(23,5,0x164b),(42,0,0xa4b),
    (31,9,0x14ab),(49,0,0x2ad),(38,0,0x56d),(28,7,0xb69),(47,0,0xda9),
    (36,0,0xd92),(25,5,0x1d25),(44,0,0xd25),(33,11,0x1a4d),(51,0,0xa56),
    (40,0,0x2b6),(29,7,0x5b5),(48,0,0x6d5),(37,0,0xea9),(27,6,0x1e92),
    (46,0,0xe92),(35,0,0xd26),(23,4,0xa56),(41,0,0xa57),(31,9,0x14d6),
    (50,0,0x35a),(38,0,0x6d5),(28,6,0x16c9),(47,0,0x749),(36,0,0x693),
    (24,5,0x152b),(43,0,0x52b),(32,0,0xa5b),(22,3,0x155a),(40,0,0x56a),
    (29,8,0x1b55),(49,0,0xba4),(38,0,0xb49),(26,6,0x1a93),(45,0,0xa95),
    (34,0,0x52d),(23,5,0xaad),(41,0,0xab5),(31,10,0x15aa),(50,0,0x5d2),
    (39,0,0xda5),(28,7,0x1d4a),(47,0,0xd4a),(36,0,0xc95),(25,5,0x152e),
    (43,0,0x556),(32,0,0xab5),(22,3,0x15b2),(41,0,0x6d2),(29,7,0xea5),
    (48,0,0x725),(37,0,0x64b),(26,6,0xc97),(44,0,0xcab),(34,0,0x55a),
    (23,4,0xad6),(42,0,0xb69),(31,12,0x1752),(50,0,0xb52),(39,0,0xb25),
    (28,7,0x1a4b),(46,0,0xa4b),(35,0,0x4ab),(24,6,0x55b),(43,0,0x5ad),
    (32,0,0xb6a),(22,3,0x1b52),(41,0,0xd92),(30,8,0x1d25),(48,0,0xd25),
    (37,0,0xa55),(26,6,0x14ad),(45,0,0x4b6),(33,0,0x5b5),(23,4,0xdaa),
    (42,0,0xec9),(32,9,0x1e92),(50,0,0xe92),(39,0,0xd26),(28,7,0xa56),
    (46,0,0xa57),(35,0,0x4d6),(24,5,0x6d5),(43,0,0x755),(33,0,0x749),
    (21,4,0xe93),(40,0,0x693),(29,8,0x152b),(48,0,0x52b),(36,0,0xa5b),
    (26,6,0x155a),(45,0,0x56a),(34,0,0xb65),(23,5,0x174a),(42,0,0xb4a),
    (31,9,0x1a95),(50,0,0xa95),(38,0,0x52d),(27,7,0xaad),(46,0,0xab5),
    (36,0,0x5aa),(24,5,0xba5),(43,0,0xda5),(33,0,0xd4a),(22,4,0x1c95),
    (40,0,0xc96),(29,8,0x194e),(48,0,0x556),(37,0,0xab5),(26,6,0x15b2),
    (45,0,0x6d2),(34,0,0xea5),(24,5,0xe4a),(41,0,0x68b),(30,9,0xc97),
    (49,0,0x4ab),(38,0,0x55b),(27,7,0xad6),(46,0,0xb6a),(36,0,0x752),
    (25,5,0x1725),(43,0,0xb45),(32,0,0xa8b),(21,3,0x149b),(40,0,0x4ab),

];

/// 春节前仍属上一农历年。闰月沿用前月名，不重复标记传统节日。
fn label(y: i32, m: i32, d: i32, ordinal: i32) -> (String, bool) {
    let (mut first, mut leap, mut bits) = YEARS[(y - 1901) as usize];
    if ordinal < first {
        (first, leap, bits) = YEARS[(y - 1902) as usize];
        first -= lengths(y - 1).iter().sum::<i32>();
    }
    let mut offset = ordinal - first;
    let mut seq = 1;
    while offset >= 29 + (bits & 1) {
        offset -= 29 + (bits & 1);
        bits >>= 1;
        seq += 1;
    }
    let month = seq - i32::from(leap > 0 && seq >= leap);
    let day = offset + 1;
    let lunar = match (month, day, seq == leap) {
        (1, 1, false) => "春节",
        (1, 15, false) => "元宵",
        (5, 5, false) => "端午",
        (7, 7, false) => "七夕",
        (8, 15, false) => "中秋",
        (9, 9, false) => "重阳",
        (12, 8, false) => "腊八",
        (12, _, _) if day == 29 + (bits & 1) && leap != seq + 1 => "除夕",
        _ => "",
    };
    // 清明按近现代世纪系数估算节气日期。仅标节日当日，不表示调休。
    let n = (y - 1) % 100 + 1;
    let q = (n * 2422 + if y <= 2000 { 55900 } else { 48100 }) / 10000 - n / 4;
    let solar = match (m, d) {
        (1, 1) => "元旦",
        (4, v) if v == q => "清明",
        (5, 1) => "劳动节",
        (6, 1) => "儿童节",
        (10, 1) => "国庆",
        _ => "",
    };
    if !solar.is_empty() || !lunar.is_empty() {
        return (format!("{solar}{lunar}"), true);
    }
    let text = if day == 1 {
        format!(
            "{}{}月",
            if seq == leap { "闰" } else { "" },
            [
                "正", "二", "三", "四", "五", "六", "七", "八", "九", "十", "冬", "腊"
            ][(month - 1) as usize]
        )
    } else {
        match day {
            10 => "初十".into(),
            20 => "二十".into(),
            30 => "三十".into(),
            _ => format!(
                "{}{}",
                ["初", "十", "廿"][(day / 10) as usize],
                ["", "一", "二", "三", "四", "五", "六", "七", "八", "九"][(day % 10) as usize]
            ),
        }
    };
    (text, false)
}

/// 公元元年元旦是星期一，以整年天数和月前天数确定月首列。
fn build(index: i32, now: (i32, i32)) -> View {
    let y = index / 12;
    let m = index % 12;
    let months = lengths(y);
    let before = months[..m as usize].iter().sum::<i32>();
    let prev = y - 1;
    View {
        title: format!("{} 年 {} 月", y, m + 1),
        start: (prev * 365 + prev / 4 - prev / 100 + prev / 400 + before) % 7,
        today: if now.0 == index { now.1 } else { 0 },
        days: (1..=months[m as usize])
            .map(|d| {
                let (name, festival) = label(y, m + 1, d, before + d);
                (d, name, festival)
            })
            .collect(),
    }
}
pub(super) fn view() -> View {
    let now = today();
    build(
        MONTH.get().unwrap_or(now.0).clamp(1902 * 12, 2101 * 12 - 1),
        now,
    )
}

#[test]
fn calendar_dates() {
    let month = |y, m| build(y * 12 + m - 1, (0, 0));
    let feb = month(2024, 2);
    assert_eq!(month(2020, 10).days[0].1, "国庆中秋");
    assert_eq!((feb.start, feb.days.len()), (3, 29));
    assert_eq!(month(2100, 2).days.len(), 28);
    assert_eq!(month(2000, 2).days.len(), 29);
    assert_eq!(feb.days[8].1, "除夕");
    assert_eq!(feb.days[9].1, "春节");
    assert_eq!(month(2025, 7).days[24].1, "闰六月");
    assert_eq!(month(2026, 2).days[16].1, "春节");
    assert_eq!(month(2026, 4).days[4].1, "清明");
    assert_eq!(month(2026, 9).days[24].1, "中秋");
    assert_eq!(month(2026, 6).days[18].1, "端午");
    for i in 1902 * 12..2101 * 12 {
        let v = build(i, (i, 1));
        assert!(v.start + v.days.len() as i32 <= 42);
        assert_eq!(v.today, 1);
    }
    MONTH.set(Some(2024 * 12 + 11));
    assert!(!click(220, 180, 240));
    assert!(click(220, 240, 240));
    assert_eq!(MONTH.get(), Some(2025 * 12));
    assert!(click(30, 600, 600));
    assert_eq!(MONTH.get(), Some(2024 * 12 + 11));
    assert!(click(160, 320, 320));
    assert_eq!(MONTH.get(), None);
}
