//! 只在用户明确刷新时发送预设城市中心坐标。预览、切换、重启与重绘不联网。
use super::*;
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::mpsc::{Receiver, TryRecvError};
use windows::Win32::Networking::WinHttp::*;

const CITIES: &[(&str, &str, &str)] = &[
    ("北京", "39.90", "116.40"),
    ("上海", "31.23", "121.47"),
    ("广州", "23.13", "113.26"),
    ("深圳", "22.54", "114.06"),
    ("成都", "30.57", "104.07"),
    ("杭州", "30.27", "120.15"),
    ("武汉", "30.59", "114.30"),
    ("重庆", "29.56", "106.55"),
    ("南京", "32.06", "118.80"),
    ("西安", "34.34", "108.94"),
];
#[derive(Default, Clone, Serialize, Deserialize)]
struct Saved {
    city: String,
    cache: Option<Report>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Report {
    current: Current,
    daily: Daily,
}
#[derive(Clone, Serialize, Deserialize)]
struct Current {
    time: String,
    temperature_2m: f64,
    weather_code: u8,
}
#[derive(Clone, Serialize, Deserialize)]
struct Daily {
    time: [String; 2],
    temperature_2m_min: [f64; 2],
    temperature_2m_max: [f64; 2],
    weather_code: [u8; 2],
}
fn condition(n: u8) -> &'static str {
    match n {
        0 => "晴",
        1 | 2 => "多云",
        3 => "阴",
        45 | 48 => "雾",
        51..=57 => "毛毛雨",
        61..=67 => "雨",
        71..=77 | 85 | 86 => "雪",
        80..=82 => "阵雨",
        95..=99 => "雷暴",
        _ => "未知",
    }
}
// 日期直接使用预报所在地时间，避免过期缓存被标为今天。
fn parse(bytes: &[u8]) -> Result<Report> {
    let r: Report = serde_json::from_slice(bytes)?;
    let d = &r.daily;
    anyhow::ensure!(
        r.current.time.len() == 16
            && r.current.time.get(..10) == Some(d.time[0].as_str())
            && d.time[1].len() == 10
            && d.time[1] > d.time[0]
    );
    anyhow::ensure!((-100.0..=80.0).contains(&r.current.temperature_2m));
    for i in 0..2 {
        let lo = d.temperature_2m_min[i];
        let hi = d.temperature_2m_max[i];
        anyhow::ensure!(lo >= -100. && lo <= hi && hi <= 80.);
    }
    Ok(r)
}
#[derive(Default)]
struct State {
    saved: Saved,
    status: &'static str,
    pending: Option<Receiver<Result<Report>>>,
}
thread_local! {static STATE:RefCell<State>=RefCell::default();}
pub(super) fn load(conn: &rusqlite::Connection) -> Result<()> {
    use rusqlite::OptionalExtension;
    let json = conn
        .query_row(
            "SELECT value FROM settings WHERE key='plugin_weather_data' AND value_type=0",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let saved = json
        .and_then(|v| serde_json::from_str::<Saved>(&v).ok())
        .filter(|s| CITIES.iter().any(|c| c.0 == s.city))
        .unwrap_or_default();
    STATE.replace(State {
        saved,
        ..Default::default()
    });
    Ok(())
}
fn save(s: &Saved) -> Result<()> {
    let p = APP
        .with_borrow(|a| a.as_ref().filter(|a| !a.read_only).map(|a| a.paths.clone()))
        .context("只读")?;
    crate::db::delta::write(&p, |tx| {
        tx.execute("INSERT INTO settings(key,value,value_type,updated_at) VALUES('plugin_weather_data',?,0,unixepoch()*1000) ON CONFLICT(key) DO UPDATE SET value=excluded.value,value_type=0,updated_at=excluded.updated_at",[serde_json::to_string(s)?])?;
        Ok(())
    })
}
pub(super) fn preview() -> [String; 5] {
    [
        "示例 · 北京",
        "晴 22°C",
        "05-01 晴 12～24°C",
        "05-02 多云 14～25°C",
        "Open-Meteo · 模拟数据",
    ]
    .map(String::from)
}
pub(super) fn view() -> [String; 5] {
    STATE.with_borrow(|s| {
        let city = &s.saved.city;
        let title = format!(
            "{} · Open-Meteo",
            if city.is_empty() { "天气" } else { city }
        );
        if let Some(r) = &s.saved.cache {
            let d = &r.daily;
            let day = |i: usize| {
                format!(
                    "{}    {}    {:.0}～{:.0}°C",
                    d.time[i].get(5..).unwrap_or("?"),
                    condition(d.weather_code[i]),
                    d.temperature_2m_min[i],
                    d.temperature_2m_max[i]
                )
            };
            [
                title,
                format!(
                    "{}  {:.1}°C",
                    condition(r.current.weather_code),
                    r.current.temperature_2m
                ),
                day(0),
                day(1),
                format!("{} 缓存 {}", s.status, r.current.time.replace('T', " ")),
            ]
        } else {
            [
                title,
                if city.is_empty() {
                    "请先选城"
                } else {
                    "暂无数据"
                }
                .into(),
                "仅联网刷新时发送城市坐标".into(),
                "不使用设备定位".into(),
                if s.status.is_empty() {
                    "离线 · 无缓存"
                } else {
                    s.status
                }
                .into(),
            ]
        }
    })
}
pub(super) fn stop() {
    STATE.with_borrow_mut(|s| {
        s.pending = None;
        s.status = "";
    });
}
fn redraw(h: HWND) {
    let _ = paint::widget(h, None, values(WEATHER));
}
// 仅刷新期间轮询结果。停用后丢弃接收端，旧请求不能改写新窗口。
pub(super) fn click(h: HWND, l: LPARAM, width: i32) {
    if width <= 0 {
        return;
    }
    let scale = |v: i16| i32::from(v) * 320 / width;
    if !(166..210).contains(&scale((l.0 >> 16) as i16)) {
        return;
    }
    STATE.with_borrow_mut(|s| {
        if s.pending.is_some() {
            return;
        }
        let index = CITIES.iter().position(|c| c.0 == s.saved.city);
        match scale(l.0 as i16) {
            20..152 => {
                let next = Saved {
                    city: index
                        .map_or(Some(0), |i| (i + 1 < CITIES.len()).then_some(i + 1))
                        .map(|i| CITIES[i].0.to_owned())
                        .unwrap_or_default(),
                    cache: None,
                };
                if save(&next).is_ok() {
                    s.saved = next;
                    s.status = "";
                } else {
                    s.status = "保存失败";
                }
            }
            168..300 => {
                let Some(i) = index else {
                    s.status = "请先选城";
                    return;
                };
                let (tx, rx) = std::sync::mpsc::channel();
                // 安全：仅在拥有窗口的线程安装和移除计时器。
                if unsafe { SetTimer(Some(h), 1, 200, None) } == 0 {
                    s.status = "刷新失败";
                    return;
                }
                // 测试通过同一个消息通道注入结果，绝不访问服务商。
                #[cfg(test)]
                if let Some(result) = MOCK.take() {
                    let _ = tx.send(result);
                    s.pending = Some(rx);
                    s.status = "刷新中";
                    return;
                }
                if std::thread::Builder::new()
                    .spawn(move || {
                        let _ = tx.send(fetch(i));
                    })
                    .is_err()
                {
                    unsafe {
                        let _ = KillTimer(Some(h), 1);
                    }
                    s.status = "刷新失败";
                    return;
                }
                s.pending = Some(rx);
                s.status = "刷新中";
            }
            _ => {}
        }
    });
    redraw(h);
}
pub(super) fn poll(h: HWND) {
    let done = STATE.with_borrow_mut(|s| {
        let Some(rx) = &s.pending else {
            return false;
        };
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(_) => Err(anyhow::anyhow!("请求中断")),
            Ok(r) => r,
        };
        s.pending = None;
        s.status = match result {
            Ok(report) => {
                s.saved.cache = Some(report);
                if save(&s.saved).is_ok() {
                    "已更新"
                } else {
                    "未保存"
                }
            }
            Err(_) => "刷新失败",
        };
        true
    });
    if done {
        // 安全：定时器属于回调所在窗口。
        unsafe {
            let _ = KillTimer(Some(h), 1);
        }
        redraw(h);
    }
}

// 同步 WinHTTP 句柄只在工作线程使用，按请求、连接、会话的顺序释放。
struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        // 安全：每个非空句柄只有一个所有者。
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}
fn handle(raw: *mut c_void) -> Result<Handle> {
    anyhow::ensure!(!raw.is_null());
    Ok(Handle(raw))
}
fn fetch(i: usize) -> Result<Report> {
    let (_, lat, lon) = CITIES[i];
    let path = HSTRING::from(format!(
        "/v1/forecast?latitude={lat}&longitude={lon}&current=temperature_2m,weather_code&daily=temperature_2m_min,temperature_2m_max,weather_code&timezone=auto&forecast_days=2"
    ));
    // 安全：请求同步执行，所有字符串、缓冲区与父句柄在调用结束前保持有效。
    unsafe {
        let session = handle(WinHttpOpen(
            w!("DeskCaddy/0.1"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 4000, 4000, 4000, 6000)?;
        let server = handle(WinHttpConnect(session.0, w!("api.open-meteo.com"), 443, 0))?;
        let req = handle(WinHttpOpenRequest(
            server.0,
            w!("GET"),
            &path,
            None,
            None,
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&WINHTTP_DISABLE_REDIRECTS.to_ne_bytes()),
        )?;
        WinHttpSendRequest(req.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(req.0, null_mut())?;
        let mut code = 0u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            None,
            Some((&raw mut code).cast()),
            &mut 4,
            null_mut(),
        )?;
        anyhow::ensure!(code == 200);
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let mut n = 0;
            WinHttpReadData(req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n)?;
            if n == 0 {
                break;
            }
            anyhow::ensure!(data.len() + n as usize <= 65536);
            data.extend_from_slice(&buf[..n as usize]);
        }
        parse(&data)
    }
}

#[cfg(test)]
thread_local! {static MOCK:Cell<Option<Result<Report>>>=const{Cell::new(None)};}
#[cfg(test)]
pub(in crate::win::host) fn mock_weather(ok: bool) {
    MOCK.set(Some(if ok{parse(br#"{"current":{"time":"2026-05-01T11:00","temperature_2m":22.5,"weather_code":0},"daily":{"time":["2026-05-01","2026-05-02"],"temperature_2m_min":[10,11],"temperature_2m_max":[24,25],"weather_code":[1,61]}}"#)}else{Err(anyhow::anyhow!("模拟断网"))}));
}
#[cfg(test)]
pub(in crate::win::host) fn weather_lines() -> [String; 5] {
    view()
}
#[test]
fn weather_rejects_invalid() {
    assert!(parse(br#"{"error":true}"#).is_err());
    assert!(parse(br#"{"current":{"time":"2026-05-01T11:00","temperature_2m":22.5,"weather_code":0},"daily":{"time":["2026-05-01","2026-05-02"],"temperature_2m_min":[30,11],"temperature_2m_max":[24,25],"weather_code":[1,61]}}"#).is_err());
    assert!(preview()[0].contains("示例"));
}
