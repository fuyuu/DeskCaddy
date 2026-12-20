use super::{connection::Database, tests::sample};
use crate::{
    links::Identity,
    model::{Base, BoxState, Item, Kind, Session, Target, Theme},
    session::Paths,
};
use anyhow::Result;

#[test]
fn global_layout_lock_compatibility() -> Result<()> {
    let (_root, paths) = sample()?;
    let mut base = Base::default();
    let id = base.boxes[0].id.clone();
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    db.save_base(&base)?;
    // 旧版 SQLite 与 JSON 都没有全局锁键，升级后应仍可移动。
    db.transaction(|tx| {
        tx.execute("DELETE FROM settings WHERE key='layout_locked'", [])?;
        Ok(())
    })?;
    assert_eq!(db.load_base()?, base);
    let mut json = serde_json::to_value(&base)?;
    json.as_object_mut().unwrap().remove("layout_locked");
    assert_eq!(serde_json::from_value::<Base>(json)?, base);
    base.layout_locked = true;
    db.save_base(&base)?;
    db.close()?;
    let mut db = Database::open(&paths)?;
    assert_eq!(db.load_base()?, base);
    // 全局锁涵盖常驻与临时移动，允许折叠，不影响单盒锁的生命周期。
    let mut session = Session::new();
    assert!(session.move_box(&mut base, &id, 20, 30).is_err());
    session.summon(&base);
    assert!(
        session
            .move_box_to(&mut base, &id, "other", 20, 30)
            .is_err()
    );
    session.toggle_collapsed(&mut base, &id)?;
    session.set_locked(&mut base, &id, true)?;
    base.layout_locked = false;
    assert!(session.move_box(&mut base, &id, 20, 30).is_err());
    session.dismiss();
    assert!(base.boxes[0].layout.locked);
    session.set_locked(&mut base, &id, false)?;
    session.move_box(&mut base, &id, 20, 30)?;
    Ok(())
}

#[test]
fn db03_invalid_input_preserves_state() -> Result<()> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    let (_root, paths) = sample()?;
    let old = fixture(&paths);
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    db.save_base(&old)?;
    // 旧快捷方式同样不能通过文件名逃逸。无法表示为 TEXT 的 Windows 路径不可替换字符后落库。
    let mut invalid = old.clone();
    invalid.boxes[0].items[0].name = r"..\其他.lnk".into();
    assert!(format!("{:#}", db.save_base(&invalid).unwrap_err()).contains("保管路径"));
    let mut invalid = old.clone();
    invalid.backup = Some(paths.backup.join(OsString::from_wide(&[0xd800])));
    assert!(format!("{:#}", db.save_base(&invalid).unwrap_err()).contains("无损编码"));
    assert_eq!(db.load_base()?, old);
    Ok(())
}

fn fixture(paths: &Paths) -> Base {
    let mut base = Base::default();
    base.hotkey = "Ctrl+Alt+K".into();
    base.backup = Some(paths.documents.join("归档 # 中文"));
    base.resident = false;
    base.desktop_gesture = true;
    base.search_on_summon = true;
    base.appearance.theme = Theme::Glass;
    base.appearance.follow = true;
    base.appearance.radius_dip = 13.25;
    base.appearance.opacity = 71;
    let first = &mut base.boxes[0];
    first.layout.screen = "屏幕一".into();
    first.layout.x = -1380;
    first.layout.collapsed = true;
    first.filenames = Some(false);
    first.icon_dip = Some(33);
    first.fixed_grid = true;
    first.classic = true;
    first.hide_title = true;
    let mut link = Item::new("中文 # 同名.lnk");
    link.slot = Some(3);
    link.missing = true;
    first.items.push(link);
    let mut link = Item::new("第二个.url");
    link.slot = Some(19);
    first.items.push(link);
    let mut mapped = BoxState::new("映射");
    mapped.kind = Kind::Mapped;
    mapped.layout.screen = "屏幕二".into();
    mapped.layout.circular = true;
    mapped.layout.diameter = 365;
    mapped.layout.locked = true;
    mapped.hidden = true;
    mapped.alphabetical = true;
    mapped.filenames = Some(true);
    let mut item = Item::new("中文 # 同名.lnk");
    item.target = Some(Target::Path(paths.desktop.join(&item.name)));
    mapped.items.push(item);
    let mut managed = BoxState::new("普通");
    managed.archived = true;
    managed.kind = Kind::Managed;
    let mut item = Item::new("文件 🗂.txt");
    item.target = Some(Target::Stored {
        origin: paths.desktop.join(&item.name),
        identity: Identity {
            volume: u64::MAX,
            id: [0xfe; 16],
        },
    });
    managed.items.push(item);
    base.boxes.extend([mapped, managed]);
    for (i, preset) in base.layouts.iter_mut().enumerate() {
        *preset = Some(
            base.boxes
                .iter()
                .map(|b| {
                    let mut layout = b.layout.clone();
                    layout.y += i as i32;
                    (b.id.clone(), layout)
                })
                .collect(),
        );
    }
    base
}

#[test]
fn db03_roundtrip_and_session() -> Result<()> {
    let (_root, paths) = sample()?;
    let mut base = fixture(&paths);
    let expected = base.clone();
    let mut session = Session::new();
    session.toggle_gesture();
    session.summon(&base);
    session.move_box(&mut base, &expected.boxes[0].id, 111, 222)?;
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    db.save_base(&base)?;
    db.close()?;
    let mut db = Database::open(&paths)?;
    assert_eq!(db.load_base()?, expected);
    db.transaction(|tx|{
        assert_eq!(tx.query_row("SELECT count(*) FROM items WHERE storage_mode=0 AND source_path IS NULL",[],|r|r.get::<_,i32>(0))?,2);
        assert_eq!(tx.query_row("SELECT count(*) FROM settings WHERE key LIKE '%token%' OR key LIKE '%hidden%' OR key LIKE '%session%'",[],|r|r.get::<_,i32>(0))?,0);
        Ok(())
    })?;
    base.layouts = [None, Some(Default::default()), None];
    base.backup = None;
    db.save_base(&base)?;
    db.close()?;
    assert_eq!(Database::open(&paths)?.load_base()?, base);
    Ok(())
}

#[test]
fn db03_write_failure_rolls_back() -> Result<()> {
    let (_root, paths) = sample()?;
    let old = fixture(&paths);
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    db.save_base(&old)?;
    db.transaction(|tx| {
        tx.execute_batch(
            "CREATE TEMP TRIGGER fail_save BEFORE INSERT ON items WHEN NEW.storage_mode=2
            BEGIN SELECT RAISE(ABORT,'模拟写入失败'); END",
        )?;
        Ok(())
    })?;
    let mut next = old.clone();
    next.boxes[0].name = "改名".into();
    next.hotkey = "F5".into();
    assert!(format!("{:#}", db.save_base(&next).unwrap_err()).contains("模拟写入失败"));
    db.close()?;
    assert_eq!(Database::open(&paths)?.load_base()?, old);
    Ok(())
}

#[test]
fn db03_corrupt_rows_are_errors() -> Result<()> {
    let (_root, paths) = sample()?;
    let base = fixture(&paths);
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    for (sql, diagnosis) in [
        (
            "UPDATE items SET stored_path='../外部.lnk' WHERE storage_mode=0",
            "保管路径",
        ),
        (
            "UPDATE items SET stored_path='Vault/other/content/文件 🗂.txt' WHERE storage_mode=2",
            "保管路径",
        ),
        ("UPDATE boxes SET kind=77", "盒类型"),
        ("UPDATE items SET status=99", "条目状态"),
        ("UPDATE settings SET value=98 WHERE key='theme'", "主题"),
        ("UPDATE items SET slot=9999999 WHERE storage_mode=0", "格号"),
        (
            "UPDATE items SET box_id='不存在' WHERE storage_mode=2",
            "外键",
        ),
    ] {
        db.save_base(&base)?;
        db.close()?;
        // 仅通过独立故障注入连接制造坏行，实际读取连接始终启用约束。
        let raw = rusqlite::Connection::open(paths.database()?)?;
        raw.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON")?;
        assert!(raw.execute(sql, [])? > 0);
        drop(raw);
        db = Database::open(&paths)?;
        let error = format!("{:#}", db.load_base().unwrap_err());
        assert!(error.contains(diagnosis), "{sql}: {error}");
    }
    Ok(())
}

#[test]
fn magnetic_restart() -> Result<()> {
    let (_root, paths) = sample()?;
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    let mut json = serde_json::to_value(Base::default())?;
    let magnets = serde_json::json!({
        "groups": [["Clock","Meter"]],
        "positions": [["primary", 42, 80], ["primary", 370, 80]]
    });
    json["magnets"] = magnets.clone();
    db.save_base(&serde_json::from_value(json)?)?;
    db.close()?;
    let mut db = Database::open(&paths)?;
    assert_eq!(serde_json::to_value(db.load_base()?)?["magnets"], magnets);
    // 从旧版组合加入便签后，第三个位置和稳定身份也能跨重启保留。
    let mut base = db.load_base()?;
    base.magnets
        .join(crate::model::Member::Clock, crate::model::Member::Note);
    base.magnets.positions[2] = Some(("primary".into(), 700, 80));
    db.save_base(&base)?;
    db.close()?;
    assert_eq!(Database::open(&paths)?.load_base()?.magnets, base.magnets);
    Ok(())
}
