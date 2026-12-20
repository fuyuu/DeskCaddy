use super::{connection::Database, tests::sample};
use anyhow::Result;
use rusqlite::Connection;

// 建库和升级共用同一个事务入口，故障点位于建索引之后、写版本之前。
#[test]
fn db02_upgrade_retry() -> Result<()> {
    let (_root, paths) = sample()?;
    let mut db = Database::open(&paths)?;
    db.transaction(|tx| {
        tx.execute_batch(
            "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
                          INSERT INTO settings VALUES('note','保留')",
        )?;
        Ok(())
    })?;
    let err = db
        .initialize_with(|tx| {
            tx.execute_batch("INSERT INTO absent_table VALUES(1)")?;
            Ok(())
        })
        .unwrap_err();
    assert!(format!("{err:#}").contains("absent_table"));
    db.transaction(|tx| {
        assert_eq!(
            tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))?,
            0
        );
        assert_eq!(
            tx.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type='table'",
                [],
                |r| r.get::<_, i32>(0)
            )?,
            1
        );
        assert_eq!(
            tx.query_row("SELECT value FROM settings", [], |r| r.get::<_, String>(0))?,
            "保留"
        );
        Ok(())
    })?;
    db.close()?;
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    db.transaction(|tx| {
        assert_eq!(
            tx.query_row("SELECT value FROM settings WHERE key='note'", [], |r| {
                r.get::<_, String>(0)
            })?,
            "保留"
        );
        Ok(())
    })
}

#[test]
fn db02_schema_and_constraints() -> Result<()> {
    let (_root, paths) = sample()?;
    let mut db = Database::open(&paths)?;
    db.initialize()?;
    db.transaction(|tx| {
        tx.execute_batch("INSERT INTO boxes(id,name,kind,sort_order) VALUES('a','一',0,0),('b','二',0,1);
          INSERT INTO items(id,box_id,display_name,original_name,stored_name,stored_path,item_kind,storage_mode,sort_order)
          VALUES('i','a','同名','同名','同名','Items/i/同名',0,0,0),('j','b','同名','同名','同名','Items/j/同名',0,0,0);
          INSERT INTO backups(id,item_id,box_id,original_name,backup_path,status) VALUES('h','i','a','同名','备份',0);
          INSERT INTO file_operations(id,item_id,box_id,operation_type,phase) VALUES('op','i','a',0,0)")?;
        Ok(())
    })?;
    db.initialize()?;
    db.transaction(|tx| {
        for (sql, n) in [
            ("PRAGMA user_version", 1),
            ("SELECT count(*) FROM sqlite_schema WHERE type='table'", 7),
            (
                "SELECT count(*) FROM sqlite_schema WHERE type='index' AND sql IS NOT NULL",
                3,
            ),
            ("SELECT count(*) FROM items", 2),
            ("SELECT count(*) FROM pragma_foreign_key_check", 0),
        ] {
            assert_eq!(tx.query_row(sql, [], |r| r.get::<_, i32>(0))?, n);
        }
        assert_eq!(
            tx.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        for sql in [
            "UPDATE items SET id='i' WHERE id='j'",
            "UPDATE items SET box_id='absent'",
            "UPDATE items SET status=99",
            "UPDATE boxes SET kind=10",
            "DELETE FROM boxes WHERE id='a'",
        ] {
            assert_eq!(
                tx.execute(sql, []).unwrap_err().sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation)
            );
        }
        tx.execute_batch("DELETE FROM items; DELETE FROM boxes")?;
        for table in ["backups", "file_operations"] {
            assert_eq!(
                tx.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i32>(0))?,
                1
            );
        }
        Ok(())
    })
}

#[test]
fn db02_newer_version_untouched() -> Result<()> {
    let (_root, paths) = sample()?;
    let file = paths.database()?;
    let raw = Connection::open(&file)?;
    raw.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version=99; CREATE TABLE future(x); INSERT INTO future VALUES(42)")?;
    drop(raw);
    let before = std::fs::read(&file)?;
    let rejected = Database::open(&paths)
        .err()
        .expect("高版本必须在切换 WAL 前拒绝");
    assert!(format!("{rejected:#}").contains("99"));
    assert_eq!(std::fs::read(&file)?, before);
    assert_eq!(std::fs::read_dir(&paths.data)?.count(), 1);
    Ok(())
}
