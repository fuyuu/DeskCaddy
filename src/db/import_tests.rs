use super::tests::sample;
use crate::{
    backup::Decision,
    model::{Base, Kind},
    store, transfer,
};
use anyhow::Result;
use std::fs;

#[test]
fn db06_backup_choices_and_identity() -> Result<()> {
    for choice in [Decision::Cancel, Decision::Retry, Decision::Skip] {
        let (_root, p) = sample()?;
        let offline = p.documents.join("离线");
        let mut b = Base {
            backup: Some(offline.clone()),
            ..Default::default()
        };
        b.boxes[0].kind = Kind::Managed;
        let owner = b.boxes[0].id.clone();
        let source = p.desktop.join("保留.url");
        fs::write(&source, b"keep")?;
        let mut calls = 0;
        let r = transfer::import(&p, &mut b, &owner, &source, true, true, |_| {
            calls += 1;
            if choice == Decision::Retry {
                fs::create_dir(&offline).unwrap();
            }
            choice
        });
        assert_eq!(calls, 1);
        if choice == Decision::Cancel {
            assert!(r.is_err());
            assert_eq!(fs::read(source)?, b"keep");
        } else {
            assert!(r?.moved);
            let raw = rusqlite::Connection::open(p.database()?)?;
            assert_eq!(
                raw.query_row("SELECT count(*) FROM backups", [], |r| r.get::<_, i64>(0))?,
                i64::from(choice == Decision::Retry)
            );
        }
    }
    let (_root, p) = sample()?;
    let mut b = Base {
        backup: Some(p.documents.join("离线")),
        ..Default::default()
    };
    b.boxes[0].kind = Kind::Managed;
    let owner = b.boxes[0].id.clone();
    let path = p.desktop.join("更换.txt");
    fs::write(&path, b"old")?;
    let result = transfer::import(&p, &mut b, &owner, &path, true, true, |_| {
        fs::rename(&path, p.documents.join("原件")).unwrap();
        fs::write(&path, b"new").unwrap();
        Decision::Skip
    });
    assert!(result.is_err());
    assert_eq!(fs::read(path)?, b"new");
    assert_eq!(fs::read(p.documents.join("原件"))?, b"old");
    Ok(())
}

#[test]
fn db06_import_matrix() -> Result<()> {
    for kind in [Kind::Managed, Kind::Mapped, Kind::Legacy] {
        let (_root, p) = sample()?;
        let mut b = Base::default();
        b.boxes[0].kind = kind;
        let owner = b.boxes[0].id.clone();
        for (i, source) in [
            p.public_desktop.join("公共.url"),
            p.desktop.join("个人.lnk"),
            p.documents.join("其他.url"),
            p.desktop.join("程序.exe"),
            p.desktop.join("目录"),
            p.desktop.join("仅复制.url"),
        ]
        .into_iter()
        .enumerate()
        {
            if i == 4 {
                fs::create_dir(&source)?;
                fs::write(source.join("内容"), b"original")?;
            } else {
                fs::write(&source, b"original")?;
            }
            let report = transfer::import(&p, &mut b, &owner, &source, i != 5, true, |_| {
                Decision::Cancel
            })?;
            let action = match kind {
                Kind::Mapped => 0,
                Kind::Managed if i == 0 || i == 5 => 2,
                Kind::Managed => 1,
                Kind::Legacy if i == 1 => 4,
                Kind::Legacy if i == 3 || i == 4 => 3,
                _ => 2,
            };
            assert_eq!(report.moved, matches!(action, 1 | 4), "{kind:?} {i}");
            assert_eq!(source.exists(), !report.moved);
            if source.exists() && i != 4 {
                assert_eq!(fs::read(&source)?, b"original");
            }
            if i == 0 && kind != Kind::Mapped {
                assert!(report.notice.is_some());
            }
            b = store::load(&p)?.base;
            let raw = rusqlite::Connection::open(p.database()?)?;
            let (actual,path,stored,identity,mode):(i32,String,Option<String>,Option<Vec<u8>>,i32)=raw.query_row(
                "SELECT import_action,source_path,stored_path,file_id,storage_mode FROM items WHERE id=?", [&report.item_id],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
            assert_eq!(actual, action);
            assert_eq!(std::path::PathBuf::from(path), source);
            assert_eq!(
                mode,
                match kind {
                    Kind::Legacy => 0,
                    Kind::Mapped => 1,
                    Kind::Managed => 2,
                }
            );
            assert_eq!(stored.is_none(), kind == Kind::Mapped);
            if kind != Kind::Mapped {
                let item = b.boxes[0].items.last().unwrap();
                let full = store::item_path(&p, item);
                assert_eq!(
                    crate::links::inspect(&p, &full, full.is_dir())?
                        .1
                        .id
                        .as_slice(),
                    identity.unwrap()
                );
                assert_eq!(
                    raw.query_row(
                        "SELECT count(*) FROM backups WHERE item_id=? AND id=item_id",
                        [&report.item_id],
                        |r| r.get::<_, i64>(0)
                    )?,
                    1
                );
            }
        }
        let dest = b.create_box("新分类")?;
        b.box_mut(&dest).unwrap().kind = kind;
        b.remove_box(&owner, Some(&dest))?;
        store::save(&p, &b)?;
        let loaded = store::load(&p)?.base;
        assert_eq!(loaded, b);
        let raw = rusqlite::Connection::open(p.database()?)?;
        assert_eq!(raw.query_row("SELECT count(*) FROM items WHERE box_id=? AND source_path IS NOT NULL AND import_action IS NOT NULL",[dest],|r|r.get::<_,i64>(0))?,6);
    }
    Ok(())
}

#[test]
fn db06_public_move_only_rejected() -> Result<()> {
    for kind in [Kind::Legacy, Kind::Managed, Kind::Mapped] {
        let (_root, p) = sample()?;
        let mut b = Base::default();
        b.boxes[0].kind = kind;
        let owner = b.boxes[0].id.clone();
        let path = p.public_desktop.join("共享.lnk");
        fs::write(&path, b"keep")?;
        assert!(
            transfer::import(&p, &mut b, &owner, &path, true, false, |_| Decision::Cancel).is_err()
        );
        assert_eq!(fs::read(path)?, b"keep");
        assert!(b.boxes[0].items.is_empty());
    }
    Ok(())
}
