use super::{migration_tests::legacy, tests::sample};
use crate::{
    model::{Base, Theme},
    store,
};
use anyhow::Result;
use rusqlite::Connection;
use std::fs;

#[test]
fn db05_old_journal_and_missing_vault() -> Result<()> {
    use crate::{
        links::Identity,
        model::{BoxState, Item, Kind, Target},
    };
    let (_root, p) = sample()?;
    let mut b = Base::default();
    let owner = b.boxes[0].id.clone();
    let mut managed = BoxState::new("普通");
    managed.kind = Kind::Managed;
    let mut absent = Item::new("缺失.txt");
    absent.target = Some(Target::Stored {
        origin: p.desktop.join(&absent.name),
        identity: Identity {
            volume: 1,
            id: [3; 16],
        },
    });
    absent.missing = true;
    let vault = p.data.join("Vault").join(&absent.id);
    fs::create_dir_all(&vault)?;
    fs::write(
        vault.join("entry.json"),
        serde_json::to_vec(&(&managed.id, &absent))?,
    )?;
    managed.items.push(absent.clone());
    b.boxes.push(managed);
    let link = Item::new("未完成.url");
    let path = store::item_path(&p, &link);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, b"preserved")?;
    let hash = crate::backup::digest(fs::File::open(&path)?)?;
    let log = serde_json::json!({"operation_id":link.id,"box_id":owner,"name":link.name,
        "source":p.desktop.join(&link.name),"sha256":hash,"moving":true,"phase":"Published",
        "identity":Identity{volume:1,id:[7;16]},"zone":null});
    let journal = p.data.join("Journal").join(format!("{}.json", link.id));
    fs::create_dir_all(journal.parent().unwrap())?;
    fs::write(&journal, serde_json::to_vec(&log)?)?;
    fs::write(
        p.data.join("state.json"),
        serde_json::to_vec(&serde_json::json!({"schema":2,"base":b}))?,
    )?;
    for _ in 0..2 {
        let loaded = store::load(&p)?;
        assert_eq!(loaded.base.boxes[0].items, std::slice::from_ref(&link));
        assert_eq!(loaded.base.boxes[1].items, std::slice::from_ref(&absent));
        assert_eq!(fs::read(&path)?, b"preserved");
    }
    assert!(!journal.exists());
    Ok(())
}

#[test]
fn db05_database_full_preserves_commit() -> Result<()> {
    let (_root, p) = sample()?;
    let old = store::load(&p)?.base;
    // 限制当前连接可分配页数，触发真实 SQLITE_FULL，不占满测试机磁盘。
    super::delta::LIMIT_NEXT_SAVE.set(true);
    let mut next = old.clone();
    next.boxes[0].name = "超出页数".repeat(100_000);
    let err = store::save(&p, &next).unwrap_err();
    assert_eq!(
        err.downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::DiskFull)
    );
    assert_eq!(store::committed(&p).as_ref(), Some(&old));
    assert_eq!(store::load(&p)?.base, old);
    Ok(())
}

#[test]
fn db05_switch_incremental_and_restart() -> Result<()> {
    let (_root, p) = sample()?;
    let original = legacy(&p)?;
    let json = fs::read(p.data.join("state.json"))?;
    for _ in 0..2 {
        assert_eq!(store::load(&p)?.base, original);
    }
    assert!(p.database()?.is_file(), "未切换到 SQLite");
    let raw = Connection::open(p.database()?)?;
    // 用触发器记录实际发生的增删改，避免只看最终状态掩盖整表替换。
    raw.execute_batch("CREATE TABLE audit(t TEXT,action TEXT)")?;
    for table in ["boxes", "items", "settings", "layout_presets"] {
        for action in ["INSERT", "DELETE", "UPDATE"] {
            raw.execute_batch(&format!(
                "CREATE TRIGGER t_{table}_{action} AFTER {action} ON {table}
                BEGIN INSERT INTO audit VALUES('{table}','{action}'); END"
            ))?;
        }
    }
    let mut b = original.clone();
    b.boxes[0].items[0].slot = Some(1);
    store::save(&p, &b)?;
    assert_eq!(
        raw.query_row("SELECT count(*) FROM audit", [], |r| r.get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        raw.query_row("SELECT t||action FROM audit", [], |r| r.get::<_, String>(0))?,
        "itemsUPDATE"
    );
    let new = b.create_box("新增")?;
    let item = b.boxes[0].items[0].id.clone();
    b.appearance.theme = Theme::Glass;
    b.layouts[1] = None;
    b.boxes[2].layout.x = -800;
    b.place_item(&item, &new, 4, |next| store::save(&p, next))?;
    assert_eq!(store::load(&p)?.base, b);
    let dest = b.boxes[0].id.clone();
    b.remove_box(&new, Some(&dest))?;
    b.boxes.swap(0, 1);
    store::save(&p, &b)?;
    assert_eq!(store::load(&p)?.base, b);
    assert_eq!(fs::read(p.data.join("state.json"))?, json);
    Ok(())
}

#[test]
fn db05_stale_and_damaged() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = Base::default();
    store::save(&p, &b)?;
    let stale = b.clone();
    let path = p.desktop.join("测试.url");
    fs::write(&path, b"keep")?;
    let owner = b.boxes[0].id.clone();
    crate::transfer::import(&p, &mut b, &owner, &path, true, true, |_| {
        crate::backup::Decision::Cancel
    })?;
    assert!(store::save(&p, &stale).is_err());
    assert_eq!(store::load(&p)?.base, b);
    let file = store::item_path(&p, &b.boxes[0].items[0]);
    fs::write(
        p.data.join("state.json"),
        serde_json::to_vec(&serde_json::json!({"schema":2,"base":stale}))?,
    )?;
    fs::write(p.database()?, b"broken")?;
    assert!(store::load(&p).is_err());
    assert!(store::save(&p, &stale).is_err());
    assert_eq!(fs::read(p.database()?)?, b"broken");
    assert_eq!(fs::read(file)?, b"keep");
    Ok(())
}

#[test]
fn db05_lock_and_commit_failure() -> Result<()> {
    let (_root, p) = sample()?;
    let old = store::load(&p)?.base;
    let mut next = old.clone();
    next.boxes[0].name = "不应提交".into();
    let raw = Connection::open(p.database()?)?;
    raw.execute_batch("BEGIN IMMEDIATE")?;
    let start = std::time::Instant::now();
    assert!(store::save(&p, &next).is_err());
    assert!(start.elapsed().as_secs_f32() < 1.0);
    raw.execute_batch("ROLLBACK")?;
    assert_eq!(store::load(&p)?.base, old);
    raw.execute_batch("CREATE TABLE deferred_failure(id TEXT REFERENCES boxes(id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER reject_commit AFTER UPDATE ON boxes BEGIN INSERT INTO deferred_failure VALUES('missing'); END")?;
    assert!(store::save_with(&p, &next, || panic!("未成功提交")).is_err());
    assert_eq!(store::load(&p)?.base, old);
    Ok(())
}

#[test]
fn layout_history_preserves_current_files() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = Base::default();
    let id = b.boxes[0].id.clone();
    let x = b.boxes[0].layout.x;
    store::save(&p, &b)?;
    b.boxes[0].layout.x += 42;
    store::save(&p, &b)?;
    let other = b.create_box("后建")?;
    store::save(&p, &b)?;
    b.remove_box(&id, None)?;
    store::save(&p, &b)?;
    let before = b.clone();
    b.add_item(&other, "保留.url")?;
    let file = store::item_path(&p, &b.box_by_id(&other).unwrap().items[0]);
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&file, b"sample")?;
    store::save_change(&p, &before, &b)?;
    let history = super::history::list(&p)?;
    assert_eq!(history.len(), 3);
    let restored = super::history::restore(&p, &b, history[2].0)?;
    assert_eq!(restored.box_by_id(&id).unwrap().layout.x, x);
    assert_eq!(fs::read(&file)?, b"sample");
    assert_eq!(store::load(&p)?.base, restored);
    assert_eq!(
        restored.box_by_id(&other).unwrap().items,
        b.box_by_id(&other).unwrap().items
    );
    assert!(super::history::list(&p)?.is_empty());
    Ok(())
}

#[test]
fn layout_history_limit_and_rollback() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = Base::default();
    store::save(&p, &b)?;
    for _ in 0..22 {
        b.boxes[0].layout.x += 1;
        store::save(&p, &b)?;
    }
    let rows = super::history::list(&p)?;
    assert_eq!(rows.len(), 20);
    let mut failed = b.clone();
    failed.boxes[0].layout.x += 1;
    assert!(store::save_with_records(&p, &b, &failed, |_| anyhow::bail!("模拟失败")).is_err());
    assert_eq!(rows, super::history::list(&p)?);
    let previous = super::history::restore(&p, &b, rows[0].0)?;
    assert_eq!(previous.boxes[0].layout.x, b.boxes[0].layout.x - 1);
    assert_eq!(super::history::list(&p)?.len(), 19);
    assert!(super::history::restore(&p, &previous, rows[0].0).is_err());
    Ok(())
}
