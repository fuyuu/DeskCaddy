//! WitchDrawer 只读迁移。来源路径只用于复制，原始桌面路径仅作历史信息。
use crate::{
    backup::{self, Decision, Failure},
    db::Database,
    links,
    model::{Base, Kind},
    session::{Paths, shell_path, within},
    store, transfer,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, Transaction, params};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

fn root(p: &Paths) -> PathBuf {
    // 隔离模式永远不读取系统环境变量或真实用户目录。
    if p.is_sandbox() {
        return p.root().join("WitchDrawer");
    }
    std::env::var_os("WITCHDRAWER_DATA_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| p.data.with_file_name("WitchDrawer"))
}

pub(crate) struct Entry {
    key: String,
    pub name: String,
    pub path: PathBuf,
    original: Option<String>,
    grid: Option<(usize, usize)>,
    identity: links::Identity,
}
struct Group {
    key: String,
    name: String,
    owner: Option<String>,
    entries: Vec<Entry>,
}
pub(crate) struct Plan {
    groups: Vec<Group>,
    skipped: usize,
    problems: Vec<String>,
    _pin: std::fs::File,
}
/// 复用设置表独立键，避免更改数据库版本或把外部路径作为还原目的地。
fn record(tx: &Transaction<'_>, key: &str, id: &str, original: Option<&str>) -> Result<()> {
    tx.execute(
        "INSERT INTO settings(key,value,value_type,updated_at) VALUES(?,?,0,unixepoch()*1000)
    ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",
        params![key, serde_json::to_string(&(id, original))?],
    )?;
    Ok(())
}
impl Entry {
    pub fn record(&self, tx: &Transaction<'_>, id: &str) -> Result<()> {
        record(tx, &self.key, id, self.original.as_deref())
    }
}
/// 禁止数据库指向盒目录外的任意文件，名称只允许单段且保留实际扩展名。
fn entry(p: &Paths, dir: &Path, row: &rusqlite::Row<'_>, key: String) -> Result<Entry> {
    let path = PathBuf::from(row.get::<_, String>(3)?);
    ensure!(
        links::is_shortcut(&path) && within(&shell_path(&path)?, dir),
        "不是 Boxes 内的快捷方式"
    );
    let (path, identity) = links::inspect(p, &path, false)?;
    ensure!(within(&shell_path(&path)?, dir), "文件越界");
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .context("无扩展名")?;
    let mut name = row
        .get::<_, Option<String>>(1)?
        .unwrap_or_default()
        .trim()
        .to_owned();
    if name.is_empty() {
        name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("文件名无效")?
            .to_owned()
    }
    if !name
        .to_lowercase()
        .ends_with(&format!(".{}", ext.to_lowercase()))
    {
        name.push('.');
        name.push_str(ext)
    }
    ensure!(
        backup::valid_link_name(&name) && !name.contains(['\\', '/', '*', '?', '"', '<', '>', '|']),
        "显示名称无效"
    );
    let grid = row
        .get::<_, Option<i64>>(4)?
        .zip(row.get::<_, Option<i64>>(5)?)
        .filter(|&(x, y)| (0..24).contains(&x) && (0..4096).contains(&y))
        .map(|(x, y)| (x as usize, y as usize));
    Ok(Entry {
        key,
        name,
        path,
        identity,
        original: row.get(2)?,
        grid,
    })
}
pub(crate) fn scan(p: &Paths, b: &Base) -> Result<Plan> {
    let root = root(p);
    let db = root.join("witchdrawer.db");
    let dir = shell_path(&root.join("Boxes"))?;
    let database = p.checked_path(&db)?;
    ensure!(
        !within(&shell_path(&p.data)?, &shell_path(&root)?)
            && !within(&shell_path(&root)?, &shell_path(&p.data)?),
        "两个应用的数据目录不能重叠"
    );
    let backup = shell_path(b.backup.as_deref().unwrap_or(&p.backup))?;
    ensure!(
        !within(&backup, &shell_path(&root)?),
        "备份目录不能位于 WitchDrawer 内"
    );
    // 独占写入保护期间只读打开静态主库，不创建 WAL、SHM 或恢复日志。
    let pin = transfer::lock_link(p, &database)
        .with_context(|| format!("请退出 WitchDrawer 并检查 {}", db.display()))?;
    links::inspect_handle(&pin, &database, false)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        ensure!(
            !root.join(format!("witchdrawer.db{suffix}")).try_exists()?,
            "源库仍有日志，请正常退出 WitchDrawer 后重试"
        );
    }
    let file = shell_path(&database)?
        .to_str()
        .context("路径编码无效")?
        .replace('\\', "/")
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('?', "%3f");
    let c = Connection::open_with_flags(
        format!("file:///{file}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    c.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON")?;
    ensure!(
        !c.prepare(
            "SELECT 1 FROM PendingFileOperations UNION ALL SELECT 1 FROM StorageMigrationState"
        )?
        .exists([])?,
        "WitchDrawer 尚有未完成操作，请先完成恢复"
    );
    let local = Database::reader(p)?;
    let mut known = HashMap::new();
    let mut q = local.prepare("SELECT key,value FROM settings WHERE key GLOB 'witchdrawer/*'")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let (id, _): (String, Option<String>) = serde_json::from_str(&row.get::<_, String>(1)?)?;
        known.insert(row.get::<_, String>(0)?, id);
    }
    let mut plan = Plan {
        groups: vec![],
        skipped: 0,
        problems: vec![],
        _pin: pin,
    };
    let mut boxes =
        c.prepare("SELECT CAST(Id AS TEXT),Name FROM Boxes WHERE Type=0 ORDER BY SortOrder,Id")?;
    let mut items=c.prepare("SELECT CAST(Id AS TEXT),DisplayName,SourcePath,StoredPath,GridColumn,GridRow FROM Items WHERE CAST(BoxId AS TEXT)=? ORDER BY SortOrder,Id")?;
    let mut groups = boxes.query([])?;
    while let Some(row) = groups.next()? {
        let id: String = row.get(0)?;
        let key = format!("witchdrawer/box/{id}");
        let owner = known
            .get(&key)
            .filter(|v| b.box_by_id(v).is_some())
            .cloned();
        let mut group = Group {
            key,
            name: row.get(1)?,
            owner,
            entries: vec![],
        };
        let mut files = items.query([&id])?;
        while let Some(row) = files.next()? {
            let key = format!("witchdrawer/item/{}", row.get::<_, String>(0)?);
            if known
                .get(&key)
                .is_some_and(|v| b.boxes.iter().flat_map(|s| &s.items).any(|i| &i.id == v))
            {
                plan.skipped += 1;
                continue;
            }
            match entry(p, &dir, row, key) {
                Ok(e) => group.entries.push(e),
                Err(e) => plan.problems.push(format!(
                    "{} / {}：{e:#}",
                    group.name,
                    row.get::<_, String>(1).unwrap_or_default()
                )),
            }
        }
        plan.groups.push(group)
    }
    Ok(plan)
}
impl Plan {
    pub fn preview(&self) -> String {
        let mut s = format!(
            "检测到 {} 个盒子，重复 {} 项，缺失或不支持 {} 项。\n",
            self.groups.len(),
            self.skipped,
            self.problems.len()
        );
        for g in self.groups.iter().take(12) {
            s.push_str(&format!("\n{} · {} 项待复制", g.name, g.entries.len()))
        }
        s.push_str("\n\n保留原件、分组和可用格位。同名新盒自动编号。\n是否导入到 DeskCaddy？");
        s
    }
    pub fn apply(
        mut self,
        p: &Paths,
        b: &mut Base,
        place: impl Fn(&mut Base, &str) -> Result<()>,
        mut decide: impl FnMut(&Failure<'_>) -> Decision,
    ) -> Result<(String, Vec<String>)> {
        let mut copied = 0;
        let mut created = 0;
        'groups: for g in self.groups {
            if g.entries.is_empty() {
                continue;
            }
            let owner = if let Some(id) = g.owner {
                id
            } else {
                // 一次保存盒子及来源关联。新盒宽度容纳原列数，超长内容允许滚动。
                let mut next = b.clone();
                let mut title = g.name.trim().to_owned();
                let mut n = 1;
                while next
                    .boxes
                    .iter()
                    .any(|v| v.name.eq_ignore_ascii_case(&title))
                {
                    n += 1;
                    title = format!("{} ({n})", g.name.trim())
                }
                let id = next.create_box(&title)?;
                let size = next.appearance.icon_dip;
                let state = next.box_mut(&id).unwrap();
                let cols = g
                    .entries
                    .iter()
                    .filter_map(|e| e.grid.map(|v| v.0 + 1))
                    .max()
                    .unwrap_or(0)
                    .max(8);
                let (w, h) = crate::model::grid_cell(size, size > 32);
                state.layout.width = 16 + w * cols as i32;
                state.layout.height = 16 + crate::model::GRID_HEADER + 2 * h;
                place(&mut next, &id)?;
                store::save_with_records(p, b, &next, |tx| record(tx, &g.key, &id, None))?;
                *b = next;
                created += 1;
                id
            };
            for e in g.entries {
                let state = b.box_by_id(&owner).context("目标盒不存在")?;
                ensure!(state.kind == Kind::Legacy, "目标盒类型已变化");
                let size = state.icon_dip.unwrap_or(b.appearance.icon_dip);
                let w = crate::model::grid_cell(size, state.filenames.unwrap_or(size > 32)).0;
                let cols = ((state.layout.width - 16) / w).max(1) as usize;
                // 增量导入不挤走用户已摆放的条目，冲突时顺延到末尾。
                let mut pos = 0;
                let slot = e
                    .grid
                    .filter(|&(x, _)| x < cols)
                    .map(|(x, y)| y * cols + x)
                    .filter(|&s| {
                        !state.items.iter().any(|it| {
                            pos = it.slot.unwrap_or(pos) + 1;
                            pos - 1 == s
                        })
                    });
                let mut cancelled = false;
                let result = (|| {
                    let file = transfer::lock_link(p, &e.path)?;
                    ensure!(
                        links::inspect_handle(&file, &e.path, false)?.1 == e.identity,
                        "预览后源文件已变化"
                    );
                    transfer::copy_witchdrawer(p, b, &owner, &e, slot, |f| {
                        let d = decide(f);
                        cancelled = d == Decision::Cancel;
                        d
                    })
                })();
                match result {
                    Ok(_) => copied += 1,
                    Err(err) => self
                        .problems
                        .push(format!("{} / {}：{err:#}", g.name, e.name)),
                }
                if cancelled {
                    self.problems.push("已取消后续导入".into());
                    break 'groups;
                }
            }
        }
        Ok((
            format!(
                "新建 {created} 个盒子，复制 {copied} 项，重复跳过 {} 项，异常 {} 条。原始数据已保留。",
                self.skipped,
                self.problems.len()
            ),
            self.problems,
        ))
    }
}

#[cfg(test)]
fn migrate(p: &Paths, b: &mut Base) -> Result<()> {
    let (_, errors) = scan(p, b)?.apply(p, b, |_, _| Ok(()), |_| Decision::Cancel)?;
    ensure!(errors.is_empty(), "{errors:?}");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    fn schema(c: &Connection) -> Result<()> {
        c.execute_batch("CREATE TABLE Boxes(Id,Name,Type,SortOrder);
            CREATE TABLE Items(Id,BoxId,DisplayName,SourcePath,StoredPath,SortOrder,GridColumn,GridRow);
            CREATE TABLE PendingFileOperations(Id);
            CREATE TABLE StorageMigrationState(Id);
            INSERT INTO Boxes VALUES('g','样例',0,0);")?;
        Ok(())
    }

    // 合成与实机数量相同的两个盒子，另外加入缺失、越界和非法名称。
    #[test]
    fn witchdrawer_two_groups_and_invalid_sources() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = Paths::sandbox(tmp.path())?;
        let dir = root(&p);
        let files = dir.join("Boxes");
        fs::create_dir_all(&files)?;
        let db = dir.join("witchdrawer.db");
        let c = Connection::open(&db)?;
        schema(&c)?;
        c.execute_batch("INSERT INTO Boxes VALUES('h','第二组',0,1); INSERT INTO PendingFileOperations VALUES(1)")?;
        let mut b = Base::default();
        store::save(&p, &b)?;
        drop(c);
        assert!(scan(&p, &b).err().unwrap().to_string().contains("未完成"));
        let c = Connection::open(&db)?;
        c.execute("DELETE FROM PendingFileOperations", [])?;
        for i in 0..16 {
            let ext = if i < 3 { "url" } else { "lnk" };
            let group = if i < 3 { "g" } else { "h" };
            let path = if i == 13 {
                p.desktop.join("outside.lnk")
            } else {
                files.join(format!("file{i}.{ext}"))
            };
            if i != 14 {
                fs::write(&path, format!("synthetic {i}"))?
            }
            let name = if i == 15 {
                "../bad.lnk".to_owned()
            } else {
                format!("显示{i}.{ext}")
            };
            c.execute(
                "INSERT INTO Items VALUES(?1,?2,?3,NULL,?4,?1,?5,?6)",
                params![i, group, name, path.to_str(), i % 9, i / 9],
            )?;
        }
        drop(c);
        let before = fs::read(&db)?;
        let plan = scan(&p, &b)?;
        assert_eq!(plan.problems.len(), 3);
        assert!(plan.preview().contains("10 项待复制"));
        let (_, problems) = plan.apply(&p, &mut b, |_, _| Ok(()), |_| Decision::Cancel)?;
        assert_eq!(problems.len(), 3, "{problems:?}");
        let saved = store::load(&p)?.base;
        let last = saved.boxes.last().unwrap();
        assert_eq!(last.name, "第二组");
        assert_eq!(last.items.len(), 10);
        assert_eq!(saved.boxes[saved.boxes.len() - 2].items.len(), 3);
        assert_eq!(last.items[0].name, "显示3.lnk");
        assert_eq!(
            fs::read(store::item_path(&p, &last.items[0]))?,
            b"synthetic 3"
        );
        assert_eq!(scan(&p, &saved)?.skipped, 13);
        let restore = crate::restore::plan(&p, &saved, None)?;
        assert_eq!(restore.counts.existing, 13);
        assert_eq!(restore.counts.unavailable, 0);
        assert_eq!(before, fs::read(db)?);
        assert_eq!(fs::read(p.desktop.join("outside.lnk"))?, b"synthetic 13");
        assert_eq!(fs::read_dir(&files)?.count(), 14);
        // 模拟源应用移走一项，副本只能还原到样例桌面。
        fs::rename(files.join("file3.lnk"), dir.join("relocated.lnk"))?;
        let restore = crate::restore::plan(&p, &saved, None)?;
        assert_eq!(restore.counts.desktop, 1);
        assert_eq!(restore.counts.existing, 12);
        assert_eq!(restore.counts.original, 0);
        let local = Database::reader(&p)?;
        assert_eq!(
            local.query_row(
                "SELECT count(*) FROM items WHERE import_action=2",
                [],
                |r| r.get::<_, i32>(0)
            )?,
            13
        );
        Ok(())
    }

    #[test]
    fn witchdrawer_copy_restart_incremental() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = Paths::sandbox(tmp.path())?;
        let dir = root(&p);
        let files = dir.join("Boxes").join("group");
        fs::create_dir_all(&files)?;
        let db = dir.join("witchdrawer.db");
        let c = rusqlite::Connection::open(&db)?;
        schema(&c)?;
        drop(c);
        let add = |id: &str, slot: i32| -> Result<()> {
            let path = files.join(id);
            fs::write(&path, b"synthetic")?;
            let c = Connection::open(&db)?;
            c.execute(
                "INSERT INTO Items VALUES(?1,'g',?1,NULL,?2,?3,?3,0)",
                rusqlite::params![id, path.to_str(), slot],
            )?;
            Ok(())
        };
        add("a.url", 2)?;
        let before = fs::read(&db)?;
        let mut b = Base::default();
        b.create_box("样例")?;
        crate::store::save(&p, &b)?;
        let n = b.boxes.len();
        let writer = Connection::open(&db)?;
        assert!(scan(&p, &b).is_err());
        drop(writer);
        migrate(&p, &mut b)?;
        assert_eq!(b.boxes.len(), n + 1);
        assert_ne!(b.boxes[n].name, "样例");
        let it = &b.boxes[n].items[0];
        assert_eq!(it.slot, Some(2));
        assert_eq!(fs::read(crate::store::item_path(&p, it))?, b"synthetic");
        assert_eq!(fs::read(files.join("a.url"))?, b"synthetic");
        assert_eq!(before, fs::read(&db)?);
        let mut b = crate::store::load(&p)?.base;
        add("b.lnk", 0)?;
        migrate(&p, &mut b)?;
        migrate(&p, &mut b)?;
        assert_eq!(b.boxes.len(), n + 1);
        assert_eq!(b.boxes[n].items.len(), 2);
        assert_eq!(b.boxes[n].items[0].name, "b.lnk");
        Ok(())
    }
}
