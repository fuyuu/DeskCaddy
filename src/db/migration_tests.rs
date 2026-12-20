use super::{
    migration::{self, Stage},
    tests::sample,
};
use crate::{
    model::{Base, BoxState, Item},
    session::Paths,
    store,
};
use anyhow::{Result, bail};
use std::fs;

#[test]
fn db04_preserve_evidence_and_conflicts() -> Result<()> {
    let (_root, p) = sample()?;
    let mut base = Base::default();
    let owner = base.boxes[0].id.clone();
    fs::create_dir(p.data.join("Journal"))?;
    for (i, name) in ["一致.url", "冲突.url"].into_iter().enumerate() {
        let path = p.desktop.join(name);
        fs::write(&path, b"sample")?;
        let record = crate::backup::Job::new(&p, &base, &owner, &path)?.attempt()?;
        let mut item = Item::new(name);
        item.id = record.operation_id;
        let stored = store::item_path(&p, &item);
        fs::create_dir_all(stored.parent().unwrap())?;
        fs::copy(&path, stored)?;
        let source = if i == 0 { path } else { p.documents.join(name) };
        let log = serde_json::json!({"operation_id":item.id,"box_id":owner,"name":name,"source":source,"sha256":record.sha256,
            "identity":{"volume":1,"id":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]},"moving":true,"phase":"Published","zone":null});
        fs::write(
            p.data.join(format!("Journal/{}.json", item.id)),
            serde_json::to_vec(&log)?,
        )?;
        base.boxes[0].items.push(item);
    }
    fs::write(
        p.data.join("state.json"),
        serde_json::to_vec(&serde_json::json!({"schema":2,"base":base}))?,
    )?;
    let (mut db, warnings) = migration::prepare(&p, None, |_| Ok(()))?;
    assert!(warnings.join("").contains("冲突"));
    assert_eq!(db.load_base()?, base);
    assert_eq!(fs::read_dir(p.data.join("Journal"))?.count(), 2);
    db.transaction(|tx|{
        for (sql,n) in [("SELECT count(*) FROM backups",2),("SELECT count(*) FROM file_operations WHERE phase=8",2),
        ("SELECT count(*) FROM items WHERE source_path IS NOT NULL AND original_name='一致.url'",1),
        ("SELECT count(*) FROM items WHERE source_path IS NULL AND original_name='冲突.url'",1)] {
            assert_eq!(tx.query_row(sql,[],|r|r.get::<_,i64>(0))?,n);
        }
        Ok(())
    })
}

#[test]
fn db04_exclusive_publish_and_changed_source() -> Result<()> {
    for race in [true, false] {
        let (_root, p) = sample()?;
        let b = Base::default();
        let json = p.data.join("state.json");
        fs::write(
            &json,
            serde_json::to_vec(&serde_json::json!({"schema":2,"base":b}))?,
        )?;
        let result = migration::prepare(&p, None, |stage| {
            if stage == Stage::Ready {
                if race {
                    fs::write(p.database()?, b"existing")?;
                } else {
                    fs::write(&json, b"changed")?;
                }
            }
            Ok(())
        });
        assert!(result.is_err());
        if race {
            assert_eq!(fs::read(p.database()?)?, b"existing");
        } else {
            assert!(!p.database()?.exists());
            assert_eq!(fs::read(json)?, b"changed");
        }
    }
    Ok(())
}

pub(super) fn legacy(p: &Paths) -> Result<Base> {
    let mut b = Base::default();
    for i in 1..8 {
        b.boxes.push(BoxState::new(&format!("分类 {i}")));
    }
    for n in 0..70 {
        let mut it = Item::new(&format!("入口 {}.url", n % 11));
        it.slot = Some((n / 8) * 2);
        let file = store::item_path(p, &it);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, format!("样例 {n}"))?;
        b.boxes[n % 8].items.push(it);
    }
    for (i, g) in b.layouts.iter_mut().enumerate() {
        *g = Some(
            b.boxes
                .iter()
                .map(|s| {
                    let mut l = s.layout.clone();
                    l.x += i as i32;
                    (s.id.clone(), l)
                })
                .collect(),
        );
    }
    fs::write(
        p.data.join("state.json"),
        serde_json::to_vec(&serde_json::json!({"schema":2,"base":b}))?,
    )?;
    Ok(b)
}

#[test]
fn db04_migrate_and_retry() -> Result<()> {
    let (_root, p) = sample()?;
    let b = legacy(&p)?;
    let json = fs::read(p.data.join("state.json"))?;
    for _ in 0..2 {
        let (mut db, report) = migration::prepare(&p, None, |_| Ok(()))?;
        println!("{report:?}");
        assert_eq!(db.load_base()?, b);
        db.transaction(|tx|{
            assert_eq!(tx.query_row("SELECT count(*) FROM migration_history WHERE status=1 AND box_count=8 AND item_count=70",[],|r|r.get::<_,i64>(0))?,1);
            assert_eq!(tx.query_row("SELECT count(*) FROM items WHERE source_path IS NULL",[],|r|r.get::<_,i64>(0))?,70);
            Ok(())
        })?;
        db.close()?;
    }
    for n in 0..70 {
        assert_eq!(
            fs::read_to_string(store::item_path(&p, &b.boxes[n % 8].items[n / 8]))?,
            format!("样例 {n}")
        );
    }
    assert_eq!(fs::read(p.data.join("state.json"))?, json);
    Ok(())
}

#[test]
fn db04_interruption() -> Result<()> {
    for stage in [Stage::Write, Stage::Verify, Stage::Ready, Stage::Published] {
        let (_root, p) = sample()?;
        let b = Base::default();
        let json = serde_json::to_vec(&serde_json::json!({"schema":1,"base":b}))?;
        fs::write(p.data.join("state.json"), &json)?;
        let err = migration::prepare(&p, None, |at| {
            if at == stage {
                bail!("注入 {at:?}")
            }
            Ok(())
        })
        .err()
        .unwrap();
        assert!(format!("{err:#}").contains("注入"));
        assert_eq!(p.database()?.exists(), stage == Stage::Published);
        assert_eq!(migration::prepare(&p, None, |_| Ok(()))?.0.load_base()?, b);
        assert_eq!(fs::read(p.data.join("state.json"))?, json);
    }
    Ok(())
}

#[test]
fn db04_sources_and_protection() -> Result<()> {
    for bad in [false, true] {
        let (_root, p) = sample()?;
        let b = Base::default();
        fs::write(
            p.data.join("state.json.bak"),
            serde_json::to_vec(&serde_json::json!({"schema":1,"base":b}))?,
        )?;
        if bad {
            fs::write(p.data.join("state.json"), "{")?;
        }
        let (mut db, report) = migration::prepare(&p, None, |_| Ok(()))?;
        assert!(report.join("").contains("state.json.bak"));
        assert_eq!(db.load_base()?, b);
    }
    for (name, data) in [
        ("state.json", r#"{"schema":999}"#),
        ("state.json", "{"),
        ("state.json.bak", "{"),
        ("Journal/log.json", "{}"),
        ("Vault/旧/entry.json", "{}"),
        ("Items/旧/a.lnk", "keep"),
        ("state.json.tmp", "{}"),
    ] {
        let (_root, p) = sample()?;
        let path = p.data.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, data)?;
        assert!(migration::prepare(&p, None, |_| Ok(())).is_err(), "{name}");
        assert!(!p.database()?.exists());
        assert_eq!(fs::read_to_string(path)?, data);
    }
    let (_root, p) = sample()?;
    assert_eq!(
        migration::prepare(&p, None, |_| Ok(()))?
            .0
            .load_base()?
            .boxes
            .len(),
        1
    );
    Ok(())
}
