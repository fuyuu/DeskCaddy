use super::tests::sample;
use crate::{
    backup::{self, Decision},
    model::{Base, Kind},
    restore,
    session::Paths,
    store, transfer,
};
use anyhow::Result;
use std::{fs, path::Path};

#[test]
fn db08_protected_and_unknown_sources() -> Result<()> {
    for protected in [true, false] {
        let (_root, p) = sample()?;
        let mut b = Base::default();
        let original = p.documents.join("旧.url");
        fs::write(&original, b"sample")?;
        let id = ingest(&p, &mut b, &original)?;
        // 模拟旧版缺失来源，或来源目录后来被用户设为备份根。
        if protected {
            fs::rename(original, p.documents.join("备份留存"))?;
            b.backup = Some(p.documents.clone());
            store::save(&p, &b)?;
        } else {
            let conn = rusqlite::Connection::open(p.database()?)?;
            conn.execute(
                "UPDATE items SET source_path=NULL,import_action=NULL WHERE id=?",
                [&id],
            )?;
        }
        let out = restore::one_with(&p, &mut b, &id, restore::Policy::Original, false)?;
        assert_eq!(out.destination, restore::Destination::Desktop);
        assert!(out.reason.is_some());
        assert_eq!(out.path, p.desktop.join("旧.url"));
        assert_eq!(fs::read(out.path)?, b"sample");
    }
    Ok(())
}

#[test]
fn db08_copy_requires_confirmation() -> Result<()> {
    for kind in [Kind::Managed, Kind::Legacy] {
        let (_root, p) = sample()?;
        let mut b = Base::default();
        b.boxes[0].kind = kind;
        let original = p.public_desktop.join("共享.url");
        fs::write(&original, b"original")?;
        let id = ingest(&p, &mut b, &original)?;
        let stored = store::item_path(&p, &b.boxes[0].items[0]);
        assert!(restore::one(&p, &mut b, &id).is_err());
        assert!(stored.is_file());
        fs::write(&original, b"changed")?;
        assert!(restore::one_with(&p, &mut b, &id, restore::Policy::Desktop, true).is_err());
        assert_eq!(fs::read(&stored)?, b"original");
        fs::write(&original, b"original")?;
        let outcome = restore::one_with(&p, &mut b, &id, restore::Policy::Original, true)?;
        assert_eq!(outcome.path, p.desktop.join("共享.url"));
        assert_eq!(fs::read(&original)?, b"original");
        assert_eq!(fs::read(outcome.path)?, b"original");
    }
    Ok(())
}

#[test]
fn db08_fallback_and_retention() -> Result<()> {
    for both in [false, true] {
        let (_root, p) = sample()?;
        let mut b = Base::default();
        let dir = p.documents.join("离线");
        fs::create_dir(&dir)?;
        let path = dir.join("原件.url");
        fs::write(&path, b"keep")?;
        let id = ingest(&p, &mut b, &path)?;
        fs::rename(&dir, p.documents.join("已断开"))?;
        if both {
            fs::rename(&p.desktop, p.root().join("桌面断开"))?;
        }
        let r = restore::one_with(&p, &mut b, &id, restore::Policy::Original, false);
        assert!(!dir.exists());
        if both {
            assert!(r.is_err());
            assert_eq!(
                fs::read(store::item_path(&p, &b.boxes[0].items[0]))?,
                b"keep"
            );
            assert_eq!(store::load(&p)?.base, b);
        } else {
            let out = r?;
            assert_eq!(out.destination, restore::Destination::Desktop);
            assert!(out.reason.is_some());
            assert_eq!(fs::read(out.path)?, b"keep");
        }
    }
    Ok(())
}

#[test]
fn db08_redirect_generated_and_replaced() -> Result<()> {
    let (_root, mut p) = sample()?;
    let mut b = Base::default();
    let path = p.desktop.join("桌面.url");
    fs::write(&path, b"keep")?;
    let id = ingest(&p, &mut b, &path)?;
    p.desktop = p.root().join("重定向");
    fs::create_dir(&p.desktop)?;
    assert_eq!(restore::one(&p, &mut b, &id)?, p.desktop.join("桌面.url"));
    let exe = p.documents.join("程序.exe");
    fs::write(&exe, b"body")?;
    let id = ingest(&p, &mut b, &exe)?;
    let restored = restore::one(&p, &mut b, &id)?;
    assert_eq!(restored, p.desktop.join("程序.lnk"));
    assert_eq!(fs::read(exe)?, b"body");
    let id = ingest(&p, &mut b, &restored)?;
    let file = store::item_path(&p, &b.boxes[0].items[0]);
    fs::rename(&file, p.documents.join("保留.lnk"))?;
    fs::write(&file, b"replacement")?;
    assert!(restore::one(&p, &mut b, &id).is_err());
    assert_eq!(fs::read(file)?, b"replacement");
    assert!(!restored.exists());
    Ok(())
}

fn ingest(p: &Paths, b: &mut Base, path: &Path) -> Result<String> {
    let owner = b.boxes[0].id.clone();
    Ok(transfer::import(p, b, &owner, path, true, true, |_| Decision::Cancel)?.item_id)
}

#[test]
fn db08_original_without_desktop_and_backup() -> Result<()> {
    for offline in [false, true] {
        let (_root, p) = sample()?;
        let mut b = Base::default();
        let file = p.documents.join("中文 #.url");
        fs::write(&file, b"original")?;
        let id = ingest(&p, &mut b, &file)?;
        fs::rename(&file, p.documents.join("独立保留"))?;
        if offline {
            fs::rename(&p.desktop, p.root().join("断开"))?;
        }
        let mut b = store::load(&p)?.base;
        assert_eq!(restore::one(&p, &mut b, &id)?, file);
        assert_eq!(fs::read(&file)?, b"original");
        let rec = backup::scan(&p, &p.backup)?.0.remove(0);
        assert_eq!(
            restore::backup(&p, &rec)?,
            p.documents.join("中文 # (2).url")
        );
        assert_eq!(fs::read(&rec.path)?, b"original");
        assert!(store::load(&p)?.base.boxes[0].items.is_empty());
    }
    Ok(())
}

#[test]
fn db08_managed_file_and_directory() -> Result<()> {
    for directory in [false, true] {
        let (_root, p) = sample()?;
        let mut b = Base::default();
        b.boxes[0].kind = Kind::Managed;
        let path = p.documents.join("项目");
        if directory {
            fs::create_dir(&path)?;
            fs::write(path.join("文件"), b"keep")?;
        } else {
            fs::write(&path, b"keep")?;
        }
        let id = ingest(&p, &mut b, &path)?;
        fs::write(&path, b"other")?;
        let result = restore::one(&p, &mut b, &id)?;
        assert_eq!(result, p.documents.join("项目 (2)"));
        assert_eq!(fs::read(&path)?, b"other");
        assert_eq!(
            fs::read(if directory {
                result.join("文件")
            } else {
                result
            })?,
            b"keep"
        );
    }
    Ok(())
}
