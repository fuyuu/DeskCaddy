use super::tests::sample;
use crate::{
    links,
    model::{Base, BoxState, Item, Kind, Target},
    restore,
    session::Paths,
    store,
};
use anyhow::Result;
use std::fs;

#[test]
fn db09_desktop_cancel_and_race() -> Result<()> {
    use crate::{backup::Decision, transfer};
    let (_root, p) = sample()?;
    let mut b = Base::default();
    let id = b.boxes[0].id.clone();
    let mut copied = None;
    for n in 0..4 {
        let dir = p.documents.join(n.to_string());
        fs::create_dir(&dir)?;
        let path = dir.join("同名.url");
        fs::write(&path, [n])?;
        transfer::import(&p, &mut b, &id, &path, true, true, |_| Decision::Cancel)?;
        if n == 0 {
            copied = Some(path);
        } else {
            fs::rename(path, dir.join("保留"))?;
        }
    }
    let before = fs::read_dir(&p.data)?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<std::io::Result<std::collections::BTreeSet<_>>>()?;
    let original = restore::plan(&p, &b, None)?;
    assert_eq!(original.counts.existing, 1);
    assert!(original.conflicts.is_empty());
    let plan = restore::plan_with(&p, &b, Some(&id), restore::Policy::Desktop)?;
    assert_eq!(
        (
            plan.counts.desktop,
            plan.counts.existing,
            plan.conflicts.len()
        ),
        (3, 1, 2)
    );
    assert_eq!(
        before,
        fs::read_dir(&p.data)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<std::collections::BTreeSet<_>>>()?
    );
    assert_eq!(fs::read_dir(&p.desktop)?.count(), 0);
    fs::write(p.desktop.join("同名.url"), b"late")?;
    let result = restore::batch(&p, &mut b, &plan, |i| i == 3);
    assert_eq!(
        (
            result.saved.len(),
            result.skipped.len(),
            result.failed.len(),
            result.cancelled
        ),
        (2, 1, 0, 1)
    );
    assert_eq!(result.saved[0], p.desktop.join("同名 (2).url"));
    assert!(result.outcomes[1].1.renamed);
    assert_eq!(fs::read(p.desktop.join("同名.url"))?, b"late");
    assert_eq!(fs::read(copied.unwrap())?, [0]);
    assert_eq!(store::load(&p)?.base.boxes[0].items.len(), 2);
    Ok(())
}

#[test]
fn db09_unresolved_operation_prevents_deletion() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = store::load(&p)?.base;
    let id = b.boxes[0].id.clone();
    let raw = rusqlite::Connection::open(p.database()?)?;
    raw.execute("INSERT INTO file_operations(id,item_id,box_id,operation_type,phase) VALUES('review','lost',?,1,8)",[&id])?;
    assert!(restore::delete_box(&p, &mut b, &id, None).is_err());
    assert_eq!(store::load(&p)?.base, b);
    raw.execute("UPDATE file_operations SET phase=7 WHERE id='review'", [])?;
    restore::delete_box(&p, &mut b, &id, None)?;
    assert!(store::load(&p)?.base.boxes.is_empty());
    Ok(())
}

// 直接准备旧模型和隔离实体，避免用导入耗时掩盖批量还原逻辑。
fn mixed(p: &Paths) -> Result<Base> {
    let mut b = Base::default();
    b.boxes[0].kind = Kind::Managed;
    let mut mapped = BoxState::new("仅映射");
    mapped.kind = Kind::Mapped;
    let mut last = BoxState::new("最后两项");
    last.kind = Kind::Managed;
    let mut files = Vec::new();
    for n in 0..70 {
        let name = if n <= 1 {
            "不同目录同名.txt".to_owned()
        } else {
            format!("样例 {n}.txt")
        };
        let mut it = Item::new(&name);
        let dir = p.documents.join(format!("目录 {n}"));
        let origin = dir.join(&name);
        if !(61..66).contains(&n) {
            fs::create_dir(&dir)?;
        }
        if (66..68).contains(&n) {
            fs::write(&origin, [n])?;
            it.target = Some(Target::Path(origin));
            mapped.items.push(it);
            continue;
        }
        if (2..5).contains(&n) {
            fs::write(&origin, b"keep")?;
        }
        let stage = p.documents.join(format!("暂存 {n}"));
        fs::write(&stage, [n])?;
        it.target = Some(Target::Stored {
            origin,
            identity: links::inspect(p, &stage, false)?.1,
        });
        it.missing = n == 68;
        if !it.missing {
            files.push((stage, store::item_path(p, &it)));
        }
        if n >= 68 {
            last.items.push(it);
        } else {
            b.boxes[0].items.push(it);
        }
    }
    b.boxes.extend([mapped, last]);
    store::save(p, &b)?;
    for (stage, dest) in files {
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::rename(stage, dest)?;
    }
    Ok(b)
}

#[test]
fn db09_mixed_preview_and_execution() -> Result<()> {
    let (_root, p) = sample()?;
    let mut b = mixed(&p)?;
    let snapshot = fs::read(p.database()?)?;
    let plan = restore::plan(&p, &b, None)?;
    assert_eq!(plan.items.len(), 70);
    assert_eq!(
        plan.counts,
        restore::Counts {
            original: 62,
            desktop: 5,
            unmapped: 2,
            existing: 0,
            unavailable: 1
        }
    );
    assert_eq!(plan.conflicts.len(), 3, "必须按实际原目录预留名称");
    assert_eq!(snapshot, fs::read(p.database()?)?);
    let result = restore::batch(&p, &mut b, &plan, |_| false);
    assert_eq!(result.failed.len(), 1, "{:?}", result.failed);
    assert_eq!(result.saved.len(), 69);
    assert_eq!(
        result.saved,
        plan.previews
            .iter()
            .filter_map(|row| row.as_ref().ok().map(|v| v.path.clone()))
            .collect::<Vec<_>>()
    );
    assert!(result.failed[0].contains("样例 68.txt"));
    assert_eq!(result.outcomes.iter().filter(|(_, v)| v.renamed).count(), 3);
    assert_eq!(fs::read_dir(&p.desktop)?.count(), 5);
    for n in 0..70 {
        let name = if n <= 1 {
            "不同目录同名.txt".to_owned()
        } else if (2..5).contains(&n) {
            format!("样例 {n} (2).txt")
        } else {
            format!("样例 {n}.txt")
        };
        let dir = if (61..66).contains(&n) {
            p.desktop.clone()
        } else {
            p.documents.join(format!("目录 {n}"))
        };
        if n != 68 {
            assert_eq!(fs::read(dir.join(name))?, [n]);
        }
        if (2..5).contains(&n) {
            assert_eq!(fs::read(dir.join(format!("样例 {n}.txt")))?, b"keep");
        }
    }
    let mut reloaded = store::load(&p)?.base;
    assert_eq!(reloaded.boxes[2].items.len(), 1);
    assert!(reloaded.boxes[2].items[0].missing);
    let id = reloaded.boxes[2].id.clone();
    assert!(restore::delete_box(&p, &mut reloaded, &id, None).is_err());
    Ok(())
}
