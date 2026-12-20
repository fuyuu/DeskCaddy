use super::connection::Database;
use crate::session::Paths;
use anyhow::Result;
use std::{fs, time::Instant};

// 持有临时目录直到连接全部关闭，重启时沿用原隔离根。
pub(super) fn sample() -> Result<(tempfile::TempDir, Paths)> {
    let root = tempfile::Builder::new().prefix("隔离 样例 #").tempdir()?;
    let paths = Paths::sandbox(root.path())?;
    Ok((root, paths))
}

fn seed(paths: &Paths, value: i64) -> Result<()> {
    let mut db = Database::open(paths)?;
    db.transaction(|tx| {
        tx.execute("CREATE TABLE marker(value INTEGER)", [])?;
        tx.execute("INSERT INTO marker VALUES (?)", [value])?;
        Ok(())
    })?;
    let file = paths.database()?;
    assert!(file.is_file());
    for suffix in ["-wal", "-shm"] {
        assert!(paths.data.join(format!("deskcaddy.db{suffix}")).is_file());
    }
    db.close()
}

fn verify(paths: &Paths, value: i64) -> Result<()> {
    let mut db = Database::open(paths)?;
    db.transaction(|tx| {
        let result = tx.query_row("SELECT count(*), sum(value) FROM marker", [], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        assert_eq!(result, (1, value));
        Ok(())
    })?;
    db.close()
}

#[test]
fn db01_isolated_restart() -> Result<()> {
    let (a, first) = sample()?;
    let (b, second) = sample()?;
    seed(&first, 11)?;
    seed(&second, 22)?;
    verify(&Paths::sandbox(a.path())?, 11)?;
    verify(&Paths::sandbox(b.path())?, 22)
}

#[test]
fn db01_rollback_on_injected_error() -> Result<()> {
    let (_root, paths) = sample()?;
    seed(&paths, 7)?;
    let mut db = Database::open(&paths)?;
    // 在第一条变更成功后注入故障，确保不是 SQL 本身失败。
    let failure: Result<()> = db.transaction(|tx| {
        assert_eq!(tx.execute("UPDATE marker SET value = 0", [])?, 1);
        anyhow::bail!("模拟中断")
    });
    assert_eq!(failure.unwrap_err().to_string(), "模拟中断");
    db.close()?;
    verify(&paths, 7)
}

#[test]
fn db01_busy_timeout_preserves_data() -> Result<()> {
    let (_root, paths) = sample()?;
    seed(&paths, 8)?;
    let mut owner = Database::open(&paths)?;
    let mut contender = Database::open(&paths)?;
    owner.transaction(|_| {
        let start = Instant::now();
        let error = contender
            .transaction(|_| -> Result<()> { panic!("不应获得写锁") })
            .unwrap_err();
        let elapsed = start.elapsed();
        println!("写锁等待 {elapsed:?}，{error:#}");
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .unwrap()
                .sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert!((2500..6000).contains(&elapsed.as_millis()));
        Ok(())
    })?;
    contender.close()?;
    owner.close()?;
    verify(&paths, 8)
}

#[test]
fn db01_readonly_rejected() -> Result<()> {
    let (_root, paths) = sample()?;
    seed(&paths, 9)?;
    let path = paths.database()?;
    let original = fs::metadata(&path)?.permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&path, readonly)?;
    let result = Database::open(&paths);
    fs::set_permissions(&path, original)?;
    let error = result.err().expect("只读库应拒绝写入").to_string();
    assert!(error.contains("只读") && error.contains("deskcaddy.db"));
    verify(&paths, 9)
}

#[test]
fn db01_paths_and_invalid_directories() -> Result<()> {
    let (_root, mut paths) = sample()?;
    assert_eq!(paths.database()?, paths.data.join("deskcaddy.db"));
    assert_eq!(
        paths.temporary_database()?,
        paths.data.join("deskcaddy.tmp.db")
    );
    assert_eq!(paths.database_snapshots()?, paths.backup.join("Database"));
    let outside = tempfile::tempdir()?;
    for invalid in [
        outside.path().to_owned(),
        paths.desktop.join("子目录"),
        paths.backup.clone(),
        paths.data.join(".."),
    ] {
        paths.data = invalid;
        assert!(Database::open(&paths).is_err());
        assert!(paths.temporary_database().is_err());
        assert!(paths.database_snapshots().is_err());
    }
    assert!(fs::read_dir(outside.path())?.next().is_none());
    paths.data = paths.root().join("文件");
    fs::write(&paths.data, b"keep")?;
    assert!(Database::open(&paths).is_err());
    assert_eq!(fs::read(&paths.data)?, b"keep");
    Ok(())
}

#[test]
fn db01_reject_junction() -> Result<()> {
    let (root, mut paths) = sample()?;
    let outside = tempfile::tempdir()?;
    let alias = root.path().join("联接");
    // 仅在两个临时目录间建立真实 Windows 联接，参数不拼接到命令中。
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ItemType Junction -Path $env:DB_ALIAS -Target $env:DB_TARGET -ErrorAction Stop | Out-Null"])
        .env("DB_ALIAS", &alias)
        .env("DB_TARGET", outside.path())
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "无法建立测试联接：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    paths.data = alias;
    let err = Database::open(&paths).err().expect("联接应拒绝");
    assert!(err.to_string().contains("重解析点"), "{err:#}");
    assert!(fs::read_dir(outside.path())?.next().is_none());
    Ok(())
}

#[test]
fn db01_reject_linked_journal() -> Result<()> {
    let (_root, paths) = sample()?;
    let external = tempfile::NamedTempFile::new()?;
    fs::write(external.path(), b"keep")?;
    fs::hard_link(external.path(), paths.data.join("deskcaddy.db-wal"))?;
    assert!(Database::open(&paths).is_err());
    assert!(!paths.database()?.exists());
    assert_eq!(fs::read(external.path())?, b"keep");
    Ok(())
}

#[test]
fn db01_compare_journals() -> Result<()> {
    // 在相同的小事务中观察日志位置和关闭后的清理，不用微型样例推断性能。
    for mode in ["delete", "wal"] {
        let (_root, paths) = sample()?;
        let mut db = Database::open_mode(&paths, mode)?;
        db.transaction(|tx| {
            tx.execute("CREATE TABLE probe(id INTEGER)", [])?;
            let suffix = if mode == "delete" { "-journal" } else { "-wal" };
            assert!(paths.data.join(format!("deskcaddy.db{suffix}")).is_file());
            for key in [
                "journal_mode",
                "foreign_keys",
                "synchronous",
                "cache_size",
                "busy_timeout",
            ] {
                let value: rusqlite::types::Value =
                    tx.pragma_query_value(None, key, |row| row.get(0))?;
                println!("SQLite {} {key}={value:?}", rusqlite::version());
            }
            Ok(())
        })?;
        db.close()?;
        assert_eq!(fs::read_dir(&paths.data)?.count(), 1);
    }
    Ok(())
}
