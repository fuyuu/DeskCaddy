use super::tests::sample;
use crate::{
    backup::Decision,
    model::{Base, Kind},
    restore,
    session::Paths,
    store, transfer,
};
use anyhow::Result;
use std::{fs, process::Command};

fn ingest(p: &Paths, b: &mut Base) -> Result<String> {
    let name = if b.boxes[0].kind == Kind::Managed {
        "样例.txt"
    } else {
        "样例.url"
    };
    let path = p.desktop.join(name);
    fs::write(&path, b"keep")?;
    let owner = b.boxes[0].id.clone();
    Ok(transfer::import(p, b, &owner, &path, true, true, |_| Decision::Cancel)?.item_id)
}

// 子进程只在父用例创建的空临时根中运行，进程退出跳过析构，模拟未完成的文件操作。
#[test]
fn db07_child() -> Result<()> {
    let Some(root) = std::env::var_os("DESKCADDY_CRASH_ROOT") else {
        return Ok(());
    };
    let root = std::path::PathBuf::from(root);
    assert!(root.starts_with(std::env::temp_dir()));
    assert_eq!(fs::read_dir(&root)?.count(), 0);
    let p = Paths::sandbox(&root)?;
    let mut b = Base::default();
    if std::env::var("DESKCADDY_CRASH_POINT")?.starts_with("vault") {
        b.boxes[0].kind = Kind::Managed;
    }
    let id = ingest(&p, &mut b)?;
    restore::one(&p, &mut b, &id)?;
    Ok(())
}

fn crashed(point: &str) -> Result<(tempfile::TempDir, Paths)> {
    let root = tempfile::tempdir()?;
    let out = Command::new(std::env::current_exe()?)
        .args(["--exact", "db::operation_tests::db07_child", "--nocapture"])
        .env("DESKCADDY_CRASH_ROOT", root.path())
        .env("DESKCADDY_CRASH_POINT", point)
        .output()?;
    assert_eq!(
        out.status.code(),
        Some(71),
        "{point}: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let p = Paths::sandbox(root.path())?;
    Ok((root, p))
}

#[test]
fn db07_restart_boundaries() -> Result<()> {
    for point in [
        "backup",
        "published",
        "indexed",
        "removed",
        "restore-published",
        "before-cleanup",
        "after-cleanup",
        "vault-indexed",
        "vault-published",
        "vault-restored",
    ] {
        let (_root, p) = crashed(point)?;
        for _ in 0..2 {
            let result = store::load(&p)?;
            let items = &result.base.boxes[0].items;
            let moved = matches!(point, "after-cleanup" | "vault-restored");
            if moved || point == "backup" {
                assert!(items.is_empty(), "{point}");
            } else if point != "vault-indexed" {
                assert_eq!(items.len(), 1, "{point}");
                assert_eq!(fs::read(store::item_path(&p, &items[0]))?, b"keep");
            }
            let desktop = fs::read_dir(&p.desktop)?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_file())
                .collect::<Vec<_>>();
            assert!(desktop.len() <= 1);
            if moved
                || matches!(
                    point,
                    "backup"
                        | "indexed"
                        | "published"
                        | "vault-indexed"
                        | "restore-published"
                        | "before-cleanup"
                )
            {
                assert_eq!(desktop.len(), 1, "{point}");
                assert_eq!(fs::read(desktop[0].path())?, b"keep");
            }
            let raw = rusqlite::Connection::open(p.database()?)?;
            if point == "vault-indexed" {
                assert_eq!(items.len(), 1);
                assert!(items[0].missing);
                assert!(result.warnings.join("").contains("备份"));
            }
            if point == "published" || point == "before-cleanup" {
                let evidence:i64=raw.query_row("SELECT count(*) FROM items i JOIN backups b ON i.id=b.item_id
                    WHERE i.source_path IS NOT NULL AND length(i.file_id)=16 AND i.import_action IS NOT NULL",[],|r|r.get(0))?;
                assert_eq!(evidence, 1, "{point}");
            }
            let mut stmt=raw.prepare("SELECT operation_type,phase,hex(expected_identity),hex(target_identity),CAST(expected_hash AS TEXT) FROM file_operations")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            println!("{point}: {rows:?}");
            assert!(!rows.is_empty() && rows.iter().all(|r| matches!(r.1, 5..=8)));
            if moved {
                assert!(rows.iter().any(|r| r.0 == 1 && r.1 == 5));
            }
        }
    }
    Ok(())
}

#[test]
fn db07_missing_and_replaced() -> Result<()> {
    for replace in [true, false] {
        let (_root, p) = crashed("vault-restored")?;
        let target = p.desktop.join("样例.txt");
        fs::rename(&target, p.documents.join("原件"))?;
        if replace {
            fs::write(&target, b"replacement")?;
        }
        for _ in 0..2 {
            let mut result = store::load(&p)?;
            let it = &result.base.boxes[0].items[0];
            assert!(it.missing);
            assert!(result.warnings.join("").contains("备份"));
            let id = it.id.clone();
            assert!(restore::one(&p, &mut result.base, &id).is_err());
            if replace {
                assert_eq!(fs::read(&target)?, b"replacement");
            }
            assert_eq!(fs::read(p.documents.join("原件"))?, b"keep");
        }
    }
    Ok(())
}

#[test]
fn db07_shell_results() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = Base::default();
    ingest(&p, &mut b)?;
    for (ok, effect, done) in [
        (false, 0, None),
        (true, 1, Some(1)),
        (true, 2, None),
        (true, 2, Some(2)),
    ] {
        let drag = transfer::prepare_drag(&p, &b.boxes[0].items[0])?;
        let file = drag.path.clone();
        transfer::finish_drag(&p, &mut b, drag, ok, effect, done)?;
        assert_eq!(file.exists(), done != Some(2));
    }
    let raw = rusqlite::Connection::open(p.database()?)?;
    assert_eq!(
        raw.query_row(
            "SELECT count(*) FROM file_operations WHERE operation_type=2 AND phase IN (5,7,8)",
            [],
            |r| r.get::<_, i32>(0)
        )?,
        4
    );
    Ok(())
}
