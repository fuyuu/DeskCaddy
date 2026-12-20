//! 只用进程独占的临时目录，禁止接触用户桌面或打开真实快捷方式。
use anyhow::Result;
use deskcaddy::{
    backup::{self, Decision},
    model::{self, Base},
    restore,
    session::Paths,
    store, transfer,
};
use std::{
    fs,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

// 每个测试建立独立的个人桌面、公共桌面、收纳区及备份盘。
fn isolated() -> Result<(TempDir, Paths, Base)> {
    let root = tempfile::tempdir()?;
    let paths = Paths::sandbox(root.path())?;
    Ok((root, paths, Base::default()))
}

// 构造虚拟测试入口，保存来源数值便于检查换名及重复处理。
fn link(parent: &Path, name: &str, body: &[u8]) -> PathBuf {
    let path = parent.join(name);
    fs::write(&path, body).unwrap();
    path
}

// 默认拒绝跳过备份，避免成功用例因误跳过而假阳性。
fn ingest(p: &Paths, b: &mut Base, src: &Path) -> Result<String> {
    let id = b.boxes[0].id.clone();
    Ok(transfer::import(p, b, &id, src, true, true, |_| Decision::Cancel)?.item_id)
}

#[test]
fn p06_store_recovers_previous_and_orphans() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    b.boxes[0].name = "开发 工具".into();
    b.boxes[0].layout.x = -125;
    b.boxes[0].layout.collapsed = true;
    // 手工构造旧格式，切换后保存入口不再生成旧 JSON。
    let bytes = serde_json::to_vec(&serde_json::json!({"schema":2,"base":b}))?;
    fs::write(p.data.join("state.json.bak"), &bytes)?;
    let state = p.data.join("state.json");
    fs::write(&state, "{")?;
    let orphan = p.data.join("Items").join(model::id());
    fs::create_dir_all(&orphan)?;
    link(&orphan, "未知.url", b"orphan");
    let loaded = store::load(&p)?;
    assert!(!loaded.read_only);
    assert_eq!(loaded.base.boxes[0].name, "开发 工具");
    assert_eq!(loaded.base.boxes[0].layout.x, -125);
    assert!(loaded.base.boxes[0].layout.collapsed);
    assert_eq!(loaded.base.boxes[1].name, "待找回");
    assert_eq!(loaded.base.boxes[1].items.len(), 1);
    // 即使还有可读的备份，也不可覆盖新版本配置。
    let (_future, p, _) = isolated()?;
    let state = p.data.join("state.json");
    fs::write(p.data.join("state.json.bak"), &bytes)?;
    fs::write(&state, br#"{"schema":999}"#)?;
    assert!(store::load(&p)?.read_only);
    assert!(store::save(&p, &b).is_err());
    assert_eq!(fs::read(&state)?, br#"{"schema":999}"#);
    Ok(())
}

#[test]
fn p06_store_invalid_replacement_and_duplicate() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    store::save(&p, &b)?;
    let state = p.database()?;
    let old = fs::read(&state)?;
    let blocked = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&state)?;
    b.boxes[0].name = "此版不能落盘".into();
    assert!(store::save(&p, &b).is_err());
    drop(blocked);
    assert_eq!(fs::read(&state)?, old);
    b.boxes.push(b.boxes[0].clone());
    assert!(store::save(&p, &b).is_err());
    b.boxes[1].id = "..".into();
    assert!(store::save(&p, &b).is_err());
    Ok(())
}

#[test]
fn p12_policy_filename_and_actual_directory() -> Result<()> {
    let (tmp, p, mut b) = isolated()?;
    let public = link(&p.public_desktop, "共享.LnK", b"public");
    assert!(!ingest(&p, &mut b, &public)?.is_empty());
    assert!(public.exists());
    let sibling = tmp.path().join("Desktop.other");
    fs::create_dir(&sibling)?;
    let other = link(&sibling, "外部.URL", b"other");
    ingest(&p, &mut b, &other)?;
    assert!(other.exists());
    let personal = link(&p.desktop, "个人.uRL", b"personal");
    ingest(&p, &mut b, &personal)?;
    assert!(!personal.exists());
    let stored = store::item_path(&p, &b.boxes[0].items[2]);
    let text = link(&p.desktop, "保留.txt", b"text");
    // 普通文件与文件夹新增链接，保留原件。收纳区本身与内部文件仍拒绝回收。
    for input in [&text, &p.desktop] {
        let id = ingest(&p, &mut b, input)?;
        let item = b.boxes[0].items.iter().find(|i| i.id == id).unwrap();
        assert!(item.name.ends_with(".lnk"));
        assert!(input.exists());
    }
    assert_eq!(fs::read(&text)?, b"text");
    let protected = link(&p.data, "保留.txt", b"text");
    for unsupported in [&protected, &p.data, &stored] {
        assert!(ingest(&p, &mut b, unsupported).is_err());
        assert!(unsupported.exists());
    }
    let (_other, p2, _) = isolated()?;
    let outside = link(&p2.desktop, "越界.url", b"outside");
    assert!(ingest(&p, &mut b, &outside).is_err());
    assert!(outside.exists());
    Ok(())
}

// 沙箱可能不允许创建硬链接，单独验证移入入口也会拒绝同一实体的别名。
#[test]
#[ignore = "需要允许创建硬链接的 Windows 临时目录"]
fn p12_policy_native_hard_link_import() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let other = link(&p.documents, "外部.URL", b"other");
    let alias = p.desktop.join("别名.url");
    fs::hard_link(&other, &alias)?;
    assert!(ingest(&p, &mut b, &alias).is_err());
    assert!(alias.exists() && other.exists() && b.boxes[0].items.is_empty());
    Ok(())
}

#[test]
fn p13_backup_decisions_integrity_and_overlap() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let personal = link(&p.desktop, "备份.url", b"one");
    let box_id = b.boxes[0].id.clone();
    let offline = p.documents.join("断开的盘").join("备份");
    b.backup = Some(offline.clone());
    assert!(ingest(&p, &mut b, &personal).is_err());
    assert!(personal.exists());
    transfer::import(&p, &mut b, &box_id, &personal, true, true, |_| {
        Decision::Skip
    })?;
    assert!(!personal.exists());
    let next = link(&p.desktop, "备份.url", b"two");
    let mut retries = 0;
    transfer::import(&p, &mut b, &box_id, &next, true, true, |_| {
        retries += 1;
        if retries > 1 {
            return Decision::Cancel;
        }
        fs::create_dir_all(&offline).unwrap();
        Decision::Retry
    })?;
    assert_eq!(retries, 1);
    assert_eq!(backup::scan(&p, &offline)?.0.len(), 1);
    let same = link(&p.desktop, "备份.url", b"three");
    ingest(&p, &mut b, &same)?;
    assert_eq!(backup::scan(&p, &offline)?.0.len(), 2);
    let op = fs::read_dir(&offline)?.next().unwrap()?.path();
    fs::write(op.join("备份.url"), b"changed")?;
    let (good, damaged) = backup::scan(&p, &offline)?;
    assert_eq!((good.len(), damaged.len()), (1, 1));
    for invalid in [
        &p.data,
        &p.desktop,
        &p.public_desktop,
        &p.data.join("Items"),
    ] {
        assert!(backup::validate_root(&p, invalid).is_err());
    }
    Ok(())
}

#[test]
fn p14_recover_locked_source_and_unwritable_index() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let src = link(&p.desktop, "个人.url", b"source");
    let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&src)?;
    assert!(ingest(&p, &mut b, &src).is_err());
    drop(lock);
    let _blocked = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(p.database()?)?;
    assert!(ingest(&p, &mut b, &src).is_err());
    assert_eq!(fs::read(&src)?, b"source");
    assert!(b.boxes[0].items.is_empty());
    Ok(())
}

// 同名链接逐项提交，混选中失败的文件不能影响其余项。
#[test]
fn p14_recover_batch_and_copy_only() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let id = b.boxes[0].id.clone();
    let a = link(&p.desktop, "重复.url", b"first");
    // 普通文本现在可生成链接，用受保护的备份目录文件验证批量失败隔离。
    let bad = link(&p.backup, "保留.txt", b"keep");
    let c = link(&p.public_desktop, "重复.url", b"second");
    let results = transfer::import_batch(
        &p,
        &mut b,
        &id,
        &[a.clone(), bad.clone(), c.clone()],
        false,
        true,
        |_| Decision::Cancel,
    );
    assert_eq!(results.len(), 3);
    assert!(results[0].is_ok() && results[1].is_err() && results[2].is_ok());
    assert!(a.exists() && bad.exists() && c.exists());
    let items = &store::load(&p)?.base.boxes[0].items;
    assert_eq!(items.len(), 2);
    assert_eq!(fs::read(store::item_path(&p, &items[0]))?, b"first");
    assert_eq!(fs::read(store::item_path(&p, &items[1]))?, b"second");
    Ok(())
}

// 移入后保留 Windows 的网络来源安全标记。
#[test]
fn p14_recover_preserves_zone_identifier() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let src = link(&p.desktop, "下载.url", b"download");
    let zone = b"[ZoneTransfer]\r\nZoneId=3\r\n";
    fs::write(format!("{}:Zone.Identifier", src.display()), zone)?;
    ingest(&p, &mut b, &src)?;
    let target = store::item_path(&p, &b.boxes[0].items[0]);
    assert_eq!(
        fs::read(format!("{}:Zone.Identifier", target.display()))?,
        zone
    );
    assert!(!src.exists());
    Ok(())
}

#[test]
fn p19_out_requires_consistent_move_and_same_identity() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let src = link(&p.desktop, "测试.url", b"source");
    ingest(&p, &mut b, &src)?;
    for (ok, effect, done) in [
        (false, 2, Some(2)),
        (true, 1, Some(1)),
        (true, 2, Some(1)),
        (true, 2, None),
        (true, 1, Some(2)),
        (true, 2, Some(0)),
        (true, 3, Some(2)),
        (true, 0, Some(2)),
    ] {
        let token = transfer::prepare_drag(&p, &b.boxes[0].items[0])?;
        let stored = token.path.clone();
        transfer::finish_drag(&p, &mut b, token, ok, effect, done)?;
        assert!(stored.exists());
        assert_eq!(b.boxes[0].items.len(), 1);
    }
    let token = transfer::prepare_drag(&p, &b.boxes[0].items[0])?;
    let stored = token.path.clone();
    fs::rename(&stored, &src)?;
    fs::write(&stored, b"replacement")?;
    let _ = transfer::finish_drag(&p, &mut b, token, true, 2, Some(2));
    assert_eq!(fs::read(&stored)?, b"replacement");
    let token = transfer::prepare_drag(&p, &b.boxes[0].items[0])?;
    fs::rename(&stored, p.desktop.join("优化移动.url"))?;
    transfer::finish_drag(&p, &mut b, token, true, 2, Some(0))?;
    assert!(b.boxes[0].items.is_empty());
    ingest(&p, &mut b, &src)?;
    let token = transfer::prepare_drag(&p, &b.boxes[0].items[0])?;
    let stored = token.path.clone();
    fs::copy(&stored, &src)?;
    transfer::finish_drag(&p, &mut b, token, true, 2, Some(2))?;
    assert!(src.exists() && !stored.exists() && b.boxes[0].items.is_empty());
    Ok(())
}

/// 系统文件夹先移走原件时只删索引，原件原地变化时即使双 MOVE 也必须保留。
#[test]
fn p19_out_shell_optimized_and_changed_content() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let source = link(&p.desktop, "例子.url", b"original");
    ingest(&p, &mut b, &source)?;
    let drag = transfer::prepare_drag(&p, &b.boxes[0].items[0])?;
    fs::write(&drag.path, b"changed")?;
    assert!(transfer::finish_drag(&p, &mut b, drag, true, 2, Some(2)).is_err());
    let drag = transfer::prepare_drag(&p, &b.boxes[0].items[0])?;
    fs::rename(&drag.path, &source)?;
    transfer::finish_drag(&p, &mut b, drag, true, 0, Some(2))?;
    assert!(store::load(&p)?.base.boxes[0].items.is_empty());
    assert_eq!(fs::read(source)?, b"changed");
    Ok(())
}

/// 桌面发布成功但索引被锁定时，保留日志和原件。重启后复用已验证的目标文件。
#[test]
fn p20_restore_resume_after_index_failure() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let id = b.boxes[0].id.clone();
    let other = b.create_box("另一盒")?;
    let source = link(&p.desktop, "保留.url", b"entry");
    ingest(&p, &mut b, &source)?;
    let item = b.boxes[0].items[0].clone();
    let stored = store::item_path(&p, &item);
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(p.database()?)?;
    let before = b.clone();
    assert!(restore::delete_box(&p, &mut b, &id, Some(&other)).is_err());
    assert_eq!(b, before);
    // 主库完全锁定时无法记录意图，必须在发布前停止。
    assert!(restore::one(&p, &mut b, &item.id).is_err());
    assert_eq!(b, before);
    assert!(!source.exists());
    drop(lock);
    // 仅阻止索引删除，确保仍覆盖发布后提交失败及重试复用目标。
    let raw = rusqlite::Connection::open(p.database()?)?;
    raw.execute_batch("CREATE TRIGGER block_delete BEFORE DELETE ON items BEGIN SELECT RAISE(ABORT,'索引锁定'); END")?;
    assert!(restore::one(&p, &mut b, &item.id).is_err());
    assert_eq!(b, before);
    assert_eq!(fs::read(&source)?, b"entry");
    assert_eq!(fs::read(&stored)?, b"entry");
    raw.execute_batch("DROP TRIGGER block_delete")?;
    drop(raw);
    b = store::load(&p)?.base;
    assert_eq!(restore::one(&p, &mut b, &item.id)?, source);
    assert_eq!(fs::read_dir(&p.desktop)?.count(), 1);
    assert!(!stored.exists());
    assert_eq!(backup::scan(&p, &p.backup)?.0.len(), 1);
    Ok(())
}

/// 计划确认后出现竞争文件，且中间条目被锁时仍应继续最后一项。
#[test]
fn p20_restore_late_collision_and_partial_failure() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    for n in 1..=3 {
        ingest(&p, &mut b, &link(&p.desktop, "同名.lnk", &[n]))?;
    }
    let plan = restore::plan(&p, &b, None)?;
    assert_eq!(plan.conflicts.len(), 2);
    let original = link(&p.desktop, "同名.lnk", b"existing");
    let numbered = link(&p.desktop, "同名 (2).lnk", b"also existing");
    let locked = b.boxes[0].items[1].clone();
    let _lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(store::item_path(&p, &locked))?;
    let summary = restore::batch(&p, &mut b, &plan, |_| false);
    assert_eq!(
        (summary.saved.len(), summary.failed.len(), summary.cancelled),
        (2, 1, 0)
    );
    assert_eq!(fs::read(original)?, b"existing");
    assert_eq!(fs::read(numbered)?, b"also existing");
    assert_eq!(fs::read(p.desktop.join("同名 (3).lnk"))?, [1]);
    assert_eq!(fs::read(p.desktop.join("同名 (4).lnk"))?, [3]);
    assert_eq!(b.boxes[0].items, [locked]);
    Ok(())
}

/// 第二项被占用，第三项开始前取消，重启后只还原剩余项。
#[test]
fn p20_restore_batch_cancel_and_delete() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    let id = b.boxes[0].id.clone();
    let dest = b.create_box("接收")?;
    for n in 1..=3 {
        ingest(&p, &mut b, &link(&p.desktop, "相同.url", &[n]))?;
    }
    let untouched = link(&p.desktop, "相同.url", b"keep");
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(store::item_path(&p, &b.boxes[0].items[1]))?;
    let plan = restore::plan(&p, &b, Some(&id))?;
    assert_eq!(plan.conflicts.len(), 3);
    let result = restore::batch(&p, &mut b, &plan, |i| i == 2);
    assert_eq!(
        (result.saved.len(), result.failed.len(), result.cancelled),
        (1, 1, 1)
    );
    assert!(restore::delete_box(&p, &mut b, &id, None).is_err());
    drop(lock);
    b = store::load(&p)?.base;
    assert_eq!(b.boxes[0].items.len(), 2);
    restore::delete_box(&p, &mut b, &id, Some(&dest))?;
    b = store::load(&p)?.base;
    assert!(b.box_by_id(&id).is_none());
    assert_eq!(b.box_by_id(&dest).unwrap().items.len(), 2);
    let plan = restore::plan(&p, &b, None)?;
    let result = restore::batch(&p, &mut b, &plan, |_| false);
    assert_eq!(result.saved.len(), 2);
    assert_eq!(fs::read(untouched)?, b"keep");
    assert_eq!(fs::read_dir(&p.desktop)?.count(), 4);
    assert_eq!(backup::scan(&p, &p.backup)?.0.len(), 3);
    restore::delete_box(&p, &mut b, &dest, None)?;
    assert!(store::load(&p)?.base.boxes.is_empty());
    Ok(())
}

#[test]
fn p20_restore_collision_partial_then_resume() -> Result<()> {
    let (_tmp, p, mut b) = isolated()?;
    for n in 1..=3 {
        ingest(&p, &mut b, &link(&p.desktop, "重复.url", &[n]))?;
    }
    let original = link(&p.desktop, "重复.url", b"existing");
    let items = b.boxes[0].items.clone();
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(store::item_path(&p, &items[1]))?;
    let first = restore::one(&p, &mut b, &items[0].id)?;
    assert_eq!(fs::read(&first)?, [1]);
    assert!(restore::one(&p, &mut b, &items[1].id).is_err());
    drop(locked);
    // 中途停止后按磁盘索引继续，不会再次还原第一项。
    b = store::load(&p)?.base;
    assert_eq!(b.boxes[0].items.len(), 2);
    for it in &items[1..] {
        restore::one(&p, &mut b, &it.id)?;
    }
    assert_eq!(fs::read(original)?, b"existing");
    assert_eq!(fs::read_dir(&p.desktop)?.count(), 4);
    assert_eq!(backup::scan(&p, &p.backup)?.0.len(), 3);
    assert!(store::load(&p)?.base.boxes[0].items.is_empty());
    Ok(())
}

mod recovery {
    use super::*;
    use deskcaddy::model::BoxState;

    /// 将独立备份复制到另一个测试盘的隔离根，不复用旧配置或旧记录中的来源路径。
    #[test]
    #[ignore = "需要系统临时目录和项目目录位于不同磁盘"]
    fn p21_recover_relocated_backup_drive() -> Result<()> {
        let (_tmp, old, mut b) = isolated()?;
        let other = tempfile::tempdir_in(std::env::current_dir()?)?;
        let new = Paths::sandbox(other.path())?;
        assert_ne!(
            old.root().components().next(),
            new.root().components().next()
        );
        for body in [b"first", b"later"] {
            ingest(&old, &mut b, &link(&old.desktop, "同名.url", body))?;
        }
        let root = new.documents.join("另一个盘的备份");
        fs::create_dir(&root)?;
        for entry in fs::read_dir(&old.backup)? {
            let entry = entry?;
            let target = root.join(entry.file_name());
            fs::create_dir(&target)?;
            for child in fs::read_dir(entry.path())? {
                let child = child?;
                fs::copy(child.path(), target.join(child.file_name()))?;
            }
        }
        fs::rename(&old.data, old.root().join("旧配置不可用"))?;
        fs::rename(&new.data, new.root().join("无收纳数据"))?;
        let keep = link(&new.desktop, "同名.url", b"keep");
        let (records, bad) = backup::scan(&new, &root)?;
        assert_eq!((records.len(), bad.len()), (2, 0));
        let result = restore::recover_selected(&new, &records, &[0])?;
        assert_eq!(
            (
                result.saved.len(),
                result.skipped.len(),
                result.failed.len()
            ),
            (1, 1, 0)
        );
        assert_eq!(fs::read(&result.saved[0])?, fs::read(&records[0].path)?);
        assert_eq!(fs::read(keep)?, b"keep");
        assert!(!new.data.exists());
        assert_eq!(backup::scan(&new, &root)?.0.len(), 2);
        Ok(())
    }
    #[test]
    fn p21_recover_without_state_or_items() -> Result<()> {
        let (_root, p, mut b) = isolated()?;
        b.boxes[0] = BoxState::new("常用软件");
        for body in [b"first", b"other", b"third"] {
            ingest(&p, &mut b, &link(&p.desktop, "重名.url", body))?;
        }
        // 两端均使用规范化的隔离根，避免 Windows 将别名视为跨卷。
        fs::rename(&p.data, p.root().join("不可用"))?;
        // Database 为数据库快照目录，损坏样本只选已发布的文件备份。
        let broken = backup::scan(&p, &p.backup)?.0[0]
            .path
            .parent()
            .unwrap()
            .join("record.json");
        let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&broken)?)?;
        record["name"] = "../重名.url".into();
        fs::write(broken, serde_json::to_vec(&record)?)?;
        let original = link(&p.desktop, "重名.url", b"keep");
        let (records, damaged) = backup::scan(&p, &p.backup)?;
        assert_eq!((records.len(), damaged.len()), (2, 1));
        for rec in &records {
            assert_eq!(rec.box_name, "常用软件");
            restore::backup(&p, rec)?;
        }
        assert_eq!(fs::read(original)?, b"keep");
        assert_eq!(fs::read_dir(&p.desktop)?.count(), 3);
        assert_eq!(backup::scan(&p, &p.backup)?.0.len(), 2);
        assert!(!p.data.exists());
        Ok(())
    }

    /// 在另一个备份根选择版本，核对跳过、内容损坏、非法扩展名和收纳区不变。
    #[test]
    fn p21_recover_selected_versions_and_recheck() -> Result<()> {
        let (_tmp, p, mut b) = isolated()?;
        let alt = p.documents.join("测试备份盘");
        fs::create_dir(&alt)?;
        b.backup = Some(alt.clone());
        for n in 1..=4 {
            ingest(&p, &mut b, &link(&p.desktop, "版本.url", &[n]))?;
        }
        let state = fs::read(p.database()?)?;
        let (records, _) = backup::scan(&p, &alt)?;
        let invalid = records[0].path.parent().unwrap().join("record.json");
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&invalid)?)?;
        json["name"] = "入口.exe".into();
        fs::write(invalid, serde_json::to_vec(&json)?)?;
        let (good, bad) = backup::scan(&p, &alt)?;
        assert_eq!((good.len(), bad.len()), (3, 1));
        let expected = fs::read(&good[0].path)?;
        fs::write(&good[2].path, b"changed")?;
        let report = restore::recover_selected(&p, &good, &[0, 2])?;
        assert_eq!(
            (
                report.saved.len(),
                report.skipped.len(),
                report.failed.len()
            ),
            (1, 1, 1)
        );
        assert_eq!(fs::read(&report.saved[0])?, expected);
        assert_eq!(fs::read(&good[0].path)?, expected);
        assert_eq!(fs::read_dir(&p.desktop)?.count(), 1);
        assert_eq!(fs::read(p.database()?)?, state);
        assert_eq!(store::load(&p)?.base, b);
        let mut forged = good[0].clone();
        forged.path = good[1].path.clone();
        assert!(restore::backup(&p, &forged).is_err());
        Ok(())
    }
}

#[test]
fn r11_storage_modes() -> Result<()> {
    for kind in ["Mapped", "Managed"] {
        let (_tmp, p, mut b) = isolated()?;
        let mut json = serde_json::to_value(&b)?;
        json["boxes"][0]["kind"] = kind.into();
        b = serde_json::from_value(json)?;
        let folder = p.desktop.join("项目目录");
        fs::create_dir(&folder)?;
        fs::write(folder.join("原件.txt"), b"folder")?;
        let id = ingest(&p, &mut b, &folder)?;
        let mut saved = store::load(&p)?.base;
        let target = store::item_path(&p, &saved.boxes[0].items[0]);
        assert_eq!(folder.exists(), kind == "Mapped");
        assert_eq!(fs::read(target.join("原件.txt"))?, b"folder");
        if kind == "Managed" {
            fs::create_dir(&folder)?;
        }
        let restored = restore::one(&p, &mut saved, &id)?;
        assert_eq!(fs::read(restored.join("原件.txt"))?, b"folder");
        assert!(folder.exists());
        assert!(saved.boxes[0].items.is_empty());
    }
    Ok(())
}

/// 选择取消必须保留原件，索引丢失时依据已核验的保管实体找回。
#[test]
fn r11_cancel_and_reconcile() -> Result<()> {
    use model::Kind;
    let (_tmp, p, mut b) = isolated()?;
    b.boxes[0].kind = Kind::Managed;
    b.backup = Some(p.documents.join("离线目录"));
    let file = link(&p.desktop, "原件.txt", b"before");
    assert!(ingest(&p, &mut b, &file).is_err());
    assert!(b.boxes[0].items.is_empty());
    assert_eq!(fs::read(&file)?, b"before");
    b.backup = None;
    let old = b.clone();
    let id = ingest(&p, &mut b, &file)?;
    assert!(!file.exists());
    assert_eq!(
        fs::read(p.backup.join(format!("Files-{id}")).join("原件.txt"))?,
        b"before"
    );
    assert!(store::save(&p, &old).is_err());
    // 单独注入索引缺行，继续覆盖从 entry.json 恢复的旧用例。
    let raw = rusqlite::Connection::open(p.database()?)?;
    assert_eq!(raw.execute("DELETE FROM items WHERE id=?", [&id])?, 1);
    drop(raw);
    for _ in 0..2 {
        let saved = store::load(&p)?.base;
        assert_eq!(saved.boxes[0].items.len(), 1);
        assert_eq!(saved.boxes[0].items[0].id, id);
    }
    let mut from_v1 = serde_json::to_value(&old)?;
    from_v1["boxes"][0].as_object_mut().unwrap().remove("kind");
    let legacy: Base = serde_json::from_value(from_v1)?;
    assert_eq!(legacy.boxes[0].kind, Kind::Legacy);
    Ok(())
}
