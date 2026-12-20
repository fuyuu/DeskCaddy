use super::tests::sample;
use crate::{backup::Decision, model::Base, restore, store, transfer};
use anyhow::Result;
use rusqlite::Connection;
use std::fs;

#[test]
fn db10_upgrade_migration_and_future() -> Result<()> {
    let (_root, p) = sample()?;
    let mut db = super::Database::open(&p)?;
    db.transaction(|tx| {
        tx.execute_batch(
            "CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL) STRICT;
            INSERT INTO settings VALUES('note','保留')",
        )?;
        Ok(())
    })?;
    db.initialize()?;
    db.close()?;
    let old = fs::read_dir(p.database_snapshots()?)?
        .next()
        .unwrap()?
        .path();
    let raw = Connection::open(old)?;
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
        0
    );
    assert_eq!(
        raw.query_row("SELECT value FROM settings", [], |r| r.get::<_, String>(0))?,
        "保留"
    );
    let (_other, p) = sample()?;
    let base = Base::default();
    fs::write(
        p.data.join("state.json"),
        serde_json::to_vec(&serde_json::json!({"schema":2,"base":base}))?,
    )?;
    assert_eq!(store::load(&p)?.base, base);
    let plan = store::recovery_plan(&p)?;
    assert!(
        plan.candidate
            .as_ref()
            .unwrap()
            .to_string_lossy()
            .contains("-migration-")
    );
    assert!(store::restore_snapshot(&p, &plan, true).is_err());
    Connection::open(p.database()?)?.execute_batch("PRAGMA user_version=99")?;
    let plan = store::recovery_plan(&p)?;
    assert!(store::restore_snapshot(&p, &plan, true).is_err());
    assert_eq!(
        Connection::open(p.database()?)?
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
        99
    );
    Ok(())
}

#[test]
fn db10_full_offline_and_interrupted_switch() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = store::load(&p)?.base;
    let good = store::snapshot(&p)?;
    let bytes = fs::read(&good)?;
    super::backups::FULL.set(true);
    let err = store::snapshot(&p).unwrap_err();
    assert_eq!(
        err.downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::DiskFull)
    );
    assert_eq!(fs::read(&good)?, bytes);
    b.backup = Some(p.documents.join("离线"));
    store::save(&p, &b)?;
    assert!(store::take_warning(&p).is_some());
    assert!(store::snapshot(&p).is_err());
    assert_eq!(fs::read(&good)?, bytes);
    b.backup = None;
    store::save(&p, &b)?;
    fs::write(p.database()?, b"damaged")?;
    let plan = store::recovery_plan(&p)?;
    super::backups::INTERRUPT.set(true);
    assert!(store::restore_snapshot(&p, &plan, true).is_err());
    let kept = fs::read_dir(p.data.join("Recovery"))?
        .next()
        .unwrap()?
        .path();
    assert_eq!(fs::read(kept.join("deskcaddy.db"))?, b"damaged");
    assert!(!p.database()?.exists());
    let retry = store::recovery_plan(&p)?;
    store::restore_snapshot(&p, &retry, true)?;
    assert_eq!(store::load(&p)?.base, b);
    assert_eq!(fs::read(good)?, bytes);
    Ok(())
}

#[test]
fn db10_wal_and_daily() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = store::load(&p)?.base;
    let dir = p.database_snapshots()?;
    let daily = || -> Result<usize> {
        Ok(fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("daily"))
            .count())
    };
    b.boxes[0].name = "已提交".into();
    store::save(&p, &b)?;
    b.boxes[0].layout.x += 1;
    store::save(&p, &b)?;
    let raw = Connection::open(p.database()?)?;
    raw.execute_batch("PRAGMA wal_autocheckpoint=0; UPDATE boxes SET name='最新提交'; BEGIN IMMEDIATE; UPDATE boxes SET name='未提交'")?;
    assert!(p.data.join("deskcaddy.db-wal").metadata()?.len() > 32);
    let a = store::snapshot(&p)?;
    let second = store::snapshot(&p)?;
    assert_ne!(a, second);
    assert_eq!(daily()?, 1);
    let standalone = p.documents.join("独立.db");
    fs::copy(&a, &standalone)?;
    let conn = Connection::open(standalone)?;
    assert_eq!(
        conn.query_row("SELECT name FROM boxes", [], |r| r.get::<_, String>(0))?,
        "最新提交"
    );
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
        "ok"
    );
    raw.execute_batch("ROLLBACK")?;
    Ok(())
}

#[test]
fn db10_damage_and_recovery() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = Base::default();
    let custom = p.documents.join("备份盘");
    fs::create_dir(&custom)?;
    b.backup = Some(custom.clone());
    let owner = b.boxes[0].id.clone();
    let source = p.desktop.join("测试.url");
    fs::write(&source, b"keep")?;
    let id = transfer::import(&p, &mut b, &owner, &source, true, true, |_| {
        Decision::Cancel
    })?
    .item_id;
    let good = store::snapshot(&p)?;
    assert!(good.starts_with(custom.join("Database")));
    restore::one(&p, &mut b, &id)?;
    let bad = store::snapshot(&p)?;
    fs::write(&bad, b"broken")?;
    fs::write(p.database()?, b"truncated")?;
    fs::write(p.data.join("deskcaddy.db-wal"), b"journal")?;
    let preview = store::recovery_plan(&p)?;
    assert_eq!(preview.candidate.as_ref(), Some(&good));
    assert!(!preview.changes.is_empty());
    assert!(store::restore_snapshot(&p, &preview, false).is_err());
    assert_eq!(fs::read(p.database()?)?, b"truncated");
    let evidence = store::restore_snapshot(&p, &preview, true)?;
    assert_eq!(fs::read(evidence.join("deskcaddy.db"))?, b"truncated");
    assert_eq!(fs::read(evidence.join("deskcaddy.db-wal"))?, b"journal");
    for _ in 0..2 {
        let loaded = store::load(&p)?;
        assert_eq!(loaded.base.backup.as_ref(), Some(&custom));
        assert!(loaded.base.boxes[0].items.iter().all(|it| it.missing));
        assert_eq!(fs::read(&source)?, b"keep");
    }
    Ok(())
}

#[test]
fn db10_evidence_only() -> Result<()> {
    let (_root, p) = sample()?;
    for name in [
        "Items/orphan/a.url",
        "Vault/orphan/entry.json",
        "Journal/orphan.json",
    ] {
        let path = p.data.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"keep")?;
    }
    let report = store::recovery_plan(&p)?;
    assert!(report.candidate.is_none());
    assert_eq!(report.evidence.len(), 3);
    assert!(!p.database()?.exists());
    Ok(())
}
