//! 只用进程独占的临时目录，禁止接触用户桌面或打开真实快捷方式。
//! 本文件是任务 06 的先测用例，与 `tests/transfer.rs` 里的 p06 用例逐字一致，
//! 单独成目标是为了在备份、还原与转移模块落地前就能跑配置保存。
use anyhow::Result;
use deskcaddy::{
    model::{self, Base},
    session::Paths,
    store,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    fs,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

// 每个测试建立独立的个人桌面、公共桌面、收纳区及备份盘。
fn isolated() -> Result<(TempDir, Paths, Base)> {
    let root = tempfile::tempdir()?;
    let paths = Paths::sandbox(root.path())?;
    Ok((root, paths, Base::default()))
}

// 构造虚拟测试入口，保存来源数值便于检查换名及重复处理。
fn link(parent: &Path, name: &str, body: &[u8]) -> PathBuf {
    let path = parent.join(name);
    fs::write(&path, body).unwrap();
    path
}

#[test]
fn p06_store_recovers_previous_and_orphans() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    b.boxes[0].name = "开发 工具".into();
    b.boxes[0].layout.x = -125;
    b.boxes[0].layout.collapsed = true;
    // 手工构造旧格式，切换后保存入口不再生成旧 JSON。
    let bytes = serde_json::to_vec(&serde_json::json!({"schema":2,"base":b}))?;
    fs::write(p.data.join("state.json.bak"), &bytes)?;
    let state = p.data.join("state.json");
    fs::write(&state, "{")?;
    let orphan = p.data.join("Items").join(model::id());
    fs::create_dir_all(&orphan)?;
    link(&orphan, "未知.url", b"orphan");
    let loaded = store::load(&p)?;
    assert!(!loaded.read_only);
    assert_eq!(loaded.base.boxes[0].name, "开发 工具");
    assert_eq!(loaded.base.boxes[0].layout.x, -125);
    assert!(loaded.base.boxes[0].layout.collapsed);
    assert_eq!(loaded.base.boxes[1].name, "待找回");
    assert_eq!(loaded.base.boxes[1].items.len(), 1);
    // 即使还有可读的备份，也不可覆盖新版本配置。
    let (_future, p, _) = isolated()?;
    let state = p.data.join("state.json");
    fs::write(p.data.join("state.json.bak"), &bytes)?;
    fs::write(&state, br#"{"schema":999}"#)?;
    assert!(store::load(&p)?.read_only);
    assert!(store::save(&p, &b).is_err());
    assert_eq!(fs::read(&state)?, br#"{"schema":999}"#);
    Ok(())
}

#[test]
fn p06_store_invalid_replacement_and_duplicate() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    store::save(&p, &b)?;
    let state = p.database()?;
    let old = fs::read(&state)?;
    let blocked = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&state)?;
    b.boxes[0].name = "此版不能落盘".into();
    assert!(store::save(&p, &b).is_err());
    drop(blocked);
    assert_eq!(fs::read(&state)?, old);
    b.boxes.push(b.boxes[0].clone());
    assert!(store::save(&p, &b).is_err());
    b.boxes[1].id = "..".into();
    assert!(store::save(&p, &b).is_err());
    Ok(())
}

/// 任务 06 补充验收：临时视图不落盘、双坏保留现场、越界路径被拒绝、缺失实体标记异常。
#[test]
fn p06_store_session_boundary_and_damage() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let item = b.add_item(&b.boxes[0].id.clone(), "记事本.lnk")?;
    store::save(&p, &b)?;
    // 落盘内容只有版本号与常驻数据，不含任何会话或临时视图字段。
    let raw = rusqlite::Connection::open(p.database()?)?;
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
        1
    );
    let text = raw.query_row("SELECT group_concat(key) FROM settings", [], |r| {
        r.get::<_, String>(0)
    })?;
    drop(raw);
    assert!(!text.contains("gesture_hidden"));
    assert!(!text.contains("overlays"));
    assert_eq!(
        store::item_path(&p, &b.boxes[0].items[0]),
        p.data.join("Items").join(&item).join("记事本.lnk")
    );

    // 索引里有、磁盘上没有的条目，启动核对后标记异常。
    let loaded = store::load(&p)?;
    assert!(loaded.base.boxes[0].items[0].missing);
    // 磁盘上补回实体后，标记随之消失。
    let dir = p.data.join("Items").join(&item);
    fs::create_dir_all(&dir)?;
    link(&dir, "记事本.lnk", b"body");
    assert!(!store::load(&p)?.base.boxes[0].items[0].missing);

    // 主文件与备份都损坏：保留现场，不覆盖任何文件。
    let (_broken, p, _) = isolated()?;
    let state = p.data.join("state.json");
    let backup = p.data.join("state.json.bak");
    fs::write(&state, "{")?;
    fs::write(&backup, "{")?;
    let damaged = store::load(&p)?;
    assert!(damaged.damaged);
    assert!(damaged.read_only);
    assert!(store::save(&p, &b).is_err());
    assert_eq!(fs::read(&state)?, b"{");

    // 备份目录越出隔离根时拒绝保存。
    let mut escaped = b.clone();
    escaped.backup = Some(p.root().join("..").join("外部备份"));
    assert!(store::save(&p, &escaped).is_err());
    Ok(())
}

/// 任务 06 补充验收：提交后通知界面，并发提交串行落盘。
#[test]
fn p06_store_serial_queue_and_notify() -> Result<()> {
    let (_tmp, p, b) = isolated()?;
    // 提交成功后回调才会执行，用来通知界面刷新。
    let notified = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&notified);
    store::save_with(&p, &b, move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })?;
    assert_eq!(notified.load(Ordering::SeqCst), 1);
    // 失败的提交不通知。
    let mut invalid = b.clone();
    invalid.boxes[0].id = "..".into();
    assert!(
        store::save_with(&p, &invalid, || {
            notified.fetch_add(1, Ordering::SeqCst);
        })
        .is_err()
    );
    assert_eq!(notified.load(Ordering::SeqCst), 1);

    // 八个线程同时提交：单写入队列保证任何时刻主文件都是完整内容。
    let handles: Vec<_> = (0..8)
        .map(|index| {
            let mut copy = b.clone();
            copy.boxes[0].name = format!("并发 {index}");
            let paths = p.clone();
            std::thread::spawn(move || store::save(&paths, &copy))
        })
        .collect();
    for handle in handles {
        handle.join().unwrap()?;
    }
    let loaded = store::load(&p)?;
    assert!(!loaded.read_only);
    assert!(!loaded.damaged);
    assert!(loaded.base.boxes[0].name.starts_with("并发 "));
    Ok(())
}
