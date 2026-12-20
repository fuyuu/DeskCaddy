use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

#[cfg(test)]
thread_local! {
    pub(in crate::win::host) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// 只读本机汇总值，不缓存旧读数，恢复后即使查询失败也不显示睡眠前的电量。
pub(super) fn view() -> [String; 2] {
    #[cfg(test)]
    READS.set(READS.get() + 1);
    let mut power = SYSTEM_POWER_STATUS::default();
    // 安全：同步调用期间输出结构独占且有效，失败时不读取其内容。
    let result = unsafe { GetSystemPowerStatus(&mut power) };
    display(result.ok().map(|_| {
        (
            power.BatteryFlag,
            power.BatteryLifePercent,
            power.ACLineStatus,
        )
    }))
}

fn display(sample: Option<(u8, u8, u8)>) -> [String; 2] {
    let Some((flags, percent, ac)) = sample else {
        return ["—".into(), "状态不可用".into()];
    };
    // 255 表示标志未知，不能将其中的无电池位或充电位当成真实状态。
    if flags != 255 && flags & 128 != 0 {
        return ["—".into(), "无电池".into()];
    }
    let level = if percent <= 100 {
        format!("{percent}%")
    } else {
        "—".into()
    };
    // 接通电源时可能因充电上限而停止充电，不能仅根据交流电状态判定。
    let status = match (flags, ac) {
        (255, _) => "状态不可用",
        _ if flags & 8 != 0 => "充电中",
        (_, 1) if percent == 100 => "已充满",
        (_, 1) => "已接电 · 未充电",
        (_, 0) => "使用电池",
        _ => "未充电",
    };
    [level, status.into()]
}

#[test]
fn battery_states() {
    for (sample, expected) in [
        (None, ["—", "状态不可用"]),
        (Some((255, 255, 255)), ["—", "状态不可用"]),
        (Some((255, 73, 1)), ["73%", "状态不可用"]),
        (Some((128, 0, 1)), ["—", "无电池"]),
        (Some((9, 78, 1)), ["78%", "充电中"]),
        (Some((8, 255, 1)), ["—", "充电中"]),
        (Some((1, 100, 1)), ["100%", "已充满"]),
        (Some((1, 80, 1)), ["80%", "已接电 · 未充电"]),
        (Some((4, 0, 0)), ["0%", "使用电池"]),
    ] {
        assert_eq!(display(sample), expected);
    }
}
