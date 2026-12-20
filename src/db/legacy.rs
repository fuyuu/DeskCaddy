//! 旧格式只读取证。绝不调用会补写索引或清理日志的启动恢复流程。
use crate::{
    backup, links,
    model::{Base, Item, Target},
    session::{Paths, shell_path},
    store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
struct State {
    schema: u32,
    base: Base,
}

pub(super) struct Source {
    pub base: Base,
    pub version: u32,
    pub report: Vec<String>,
    pub json: [Option<Vec<u8>>; 2],
}

pub(super) const FILES: [&str; 2] = ["state.json", "state.json.bak"];

/// 区分缺失和空文件，摘要覆盖两份原始字节及其边界。
pub(super) fn hash(json: &[Option<Vec<u8>>; 2]) -> Vec<u8> {
    let mut h = Sha256::new();
    for bytes in json {
        if let Some(bytes) = bytes {
            h.update([1]);
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        } else {
            h.update([0]);
        }
    }
    h.finalize().to_vec()
}

pub(super) fn read(p: &Paths, dir: &Path) -> Result<[Option<Vec<u8>>; 2]> {
    let mut json = [None, None];
    for (i, name) in FILES.iter().enumerate() {
        let path = p.checked_path(&dir.join(name))?;
        if path.try_exists()? {
            links::inspect(p, &path, false)?;
            json[i] = Some(fs::read(&path).with_context(|| format!("读取 {name} 失败"))?);
        }
    }
    Ok(json)
}

pub(super) fn source(p: &Paths, initial: Option<&Base>) -> Result<Source> {
    let json = read(p, &p.data)?;
    let mut report = Vec::new();
    for (i, bytes) in json.iter().enumerate() {
        let Some(bytes) = bytes else { continue };
        let name = FILES[i];
        let value = serde_json::from_slice::<serde_json::Value>(bytes).ok();
        if let Some(v) = value
            .as_ref()
            .and_then(|v| v.get("schema"))
            .and_then(|v| v.as_u64())
        {
            ensure!(
                (1..=store::SCHEMA as u64).contains(&v),
                "{name} 版本 {v} 不支持，已保留现场"
            );
        }
        match serde_json::from_slice::<State>(bytes) {
            Ok(s) if (1..=store::SCHEMA).contains(&s.schema) && s.base.validate().is_ok() => {
                if let Some(root) = &s.base.backup {
                    p.check_path(root)?;
                }
                ensure!(initial.is_none(), "存在旧配置，请先加载并迁移");
                if i == 1 {
                    report.push("主配置缺失或损坏，采用 state.json.bak，最后一次保存的变更可能缺失，请核对。".into());
                }
                return Ok(Source {
                    base: s.base,
                    version: s.schema,
                    report,
                    json,
                });
            }
            _ => report.push(format!("{name} 无法解析或常驻模型无效")),
        }
    }
    ensure!(
        json.iter().all(Option::is_none),
        "旧配置不可用，禁止初始化：{}",
        report.join("；")
    );
    for name in [
        "Items",
        "Vault",
        "Journal",
        "state.json.tmp",
        "state.json.bak.tmp",
        "deskcaddy.tmp.db",
    ] {
        let path = p.checked_path(&p.data.join(name))?;
        ensure!(
            !path.try_exists()? || (path.is_dir() && fs::read_dir(path)?.next().is_none()),
            "发现遗留 {name}，请先核对恢复，禁止初始化空库"
        );
    }
    if p.backup.is_dir() {
        for entry in fs::read_dir(&p.backup)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            ensure!(
                !(name.starts_with("Files-")
                    || name == "Database"
                    || uuid::Uuid::parse_str(&name).is_ok()),
                "发现历史备份，禁止初始化空库"
            );
        }
    }
    Ok(Source {
        base: initial.cloned().unwrap_or_default(),
        version: 0,
        json,
        report,
    })
}

pub(super) type Inventory = BTreeMap<PathBuf, String>;

/// 递归核对实体、凭证和日志；包括空目录，遇到重解析点或不可读取文件立即停止。
pub(super) fn inventory(p: &Paths) -> Result<Inventory> {
    let mut files = BTreeMap::new();
    let mut stack = vec![
        PathBuf::from("Items"),
        PathBuf::from("Vault"),
        PathBuf::from("Journal"),
    ];
    while let Some(rel) = stack.pop() {
        let path = p.checked_path(&p.data.join(&rel))?;
        if !path.try_exists()? {
            continue;
        }
        let dir = path.is_dir();
        links::inspect(p, &path, dir)?;
        if dir {
            for e in fs::read_dir(path)? {
                stack.push(rel.join(e?.file_name()));
            }
            files.insert(rel, String::new());
        } else {
            files.insert(rel, backup::digest(fs::File::open(path)?)?);
        }
    }
    Ok(files)
}

#[derive(Deserialize)]
struct Journal {
    operation_id: String,
    box_id: String,
    name: String,
    source: PathBuf,
    sha256: String,
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().context("证据路径无法无损编码")
}

/// 仅操作 ID、文件名及实体摘要一致时才提取旧链接来源。证据本身不赋予文件操作权限。
pub(super) fn evidence(
    tx: &Transaction<'_>,
    p: &Paths,
    s: &mut Source,
    files: &Inventory,
) -> Result<()> {
    let mut candidates: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    let indexed: BTreeMap<_, _> = s
        .base
        .boxes
        .iter()
        .flat_map(|b| &b.items)
        .map(|it| (it.id.as_str(), it))
        .collect();
    let mut consider = |id: &str, name: &str, path: &Path, digest: &str| {
        if let Some(it) = indexed.get(id)
            && it.target.is_none()
            && it.name == name
            && shell_path(path).is_ok()
            && path.file_name() == Some(name.as_ref())
            && files
                .get(&PathBuf::from("Items").join(id).join(name))
                .is_some_and(|h| h == digest)
        {
            candidates
                .entry(id.into())
                .or_default()
                .insert(path.to_owned());
        }
    };
    let mut roots = vec![p.backup.clone()];
    if let Some(root) = &s.base.backup
        && *root != p.backup
    {
        roots.push(root.clone());
    }
    let mut records = BTreeMap::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let (good, bad) = backup::scan(p, &root)?;
        if !bad.is_empty() {
            s.report
                .push(format!("{} 条备份清单异常，保留原目录。", bad.len()));
        }
        for rec in good {
            if let Some(prev) = records.get(&rec.operation_id) {
                ensure!(
                    prev == &rec,
                    "备份操作 ID 重复且证据冲突，需核对 {}",
                    rec.operation_id
                );
                continue;
            }
            let id = &rec.operation_id;
            consider(id, &rec.name, &rec.source, &rec.sha256);
            let item = indexed.contains_key(id.as_str()).then_some(id);
            tx.execute("INSERT INTO backups(id,item_id,original_name,original_path,backup_path,box_id,box_name,file_hash,created_at,status)
                VALUES(?,?,?,?,?,?,?,?,?,0)",params![id,item,rec.name,text(&rec.source)?,text(&rec.path)?,rec.box_id,rec.box_name,rec.sha256.as_bytes(),i64::try_from(rec.created_ms)?])?;
            records.insert(id.clone(), rec);
        }
    }
    for (rel, digest) in files {
        if digest.is_empty() {
            continue;
        }
        let path = p.data.join(rel);
        if rel.parent() == Some(Path::new("Journal")) && rel.extension() == Some("json".as_ref()) {
            let parsed = serde_json::from_slice::<Journal>(&fs::read(&path)?)
                .ok()
                .filter(|j| {
                    uuid::Uuid::parse_str(&j.operation_id).is_ok()
                        && rel.file_stem() == Some(j.operation_id.as_ref())
                        && backup::valid_link_name(&j.name)
                });
            if let Some(j) = parsed {
                consider(&j.operation_id, &j.name, &j.source, &j.sha256);
                tx.execute("INSERT INTO file_operations(id,item_id,box_id,operation_type,source_path,phase,expected_hash,error_message)
                    VALUES(?1,?1,?2,0,?3,8,?4,?5)",params![j.operation_id,j.box_id,text(&j.source)?,j.sha256.as_bytes(),text(rel)?])?;
            } else {
                s.report
                    .push(format!("无法识别移入日志 {}，保留待核对。", rel.display()));
            }
        } else if rel.starts_with("Vault")
            && rel.components().count() == 3
            && rel.file_name() == Some("entry.json".as_ref())
        {
            let record = serde_json::from_slice::<(String, Item)>(&fs::read(&path)?);
            if let Ok((owner, it)) = record
                && rel.parent().and_then(Path::file_name) == Some(it.id.as_ref())
                && uuid::Uuid::parse_str(&it.id).is_ok()
                && let Some(Target::Stored { origin, identity }) = &it.target
            {
                if !indexed
                    .get(it.id.as_str())
                    .is_some_and(|old| old.target == it.target && old.name == it.name)
                    || !files.contains_key(
                        &PathBuf::from("Vault")
                            .join(&it.id)
                            .join("content")
                            .join(&it.name),
                    )
                {
                    tx.execute("INSERT INTO file_operations(id,item_id,box_id,operation_type,source_path,phase,expected_identity,error_message)
                        VALUES(?,?,?,0,?,8,?,?)",params![format!("vault-{}",it.id),it.id,owner,text(origin)?,serde_json::to_vec(identity)?,text(rel)?])?;
                    s.report.push(format!(
                        "保管凭证 {} 与索引或实体不一致，保留待核对。",
                        rel.display()
                    ));
                }
            } else {
                s.report
                    .push(format!("保管凭证 {} 异常，保留待核对。", rel.display()));
            }
        }
    }
    for (id, paths) in candidates {
        if paths.len() == 1 {
            tx.execute(
                "UPDATE items SET source_path=? WHERE id=?",
                params![text(paths.first().unwrap())?, id],
            )?;
        } else {
            s.report
                .push(format!("条目 {id} 的来源证据冲突，保持未知。"));
        }
    }
    Ok(())
}
