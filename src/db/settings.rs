use crate::model::{Appearance, Base, Theme};
use anyhow::{Context, Result, bail};
use rusqlite::{
    Transaction, params,
    types::{FromSql, Value},
};
use std::path::PathBuf;

// 三个独立标记保留“未设置”和“已保存空布局”的差异。
const PRESETS: [&str; 3] = ["preset_0", "preset_1", "preset_2"];

pub(super) fn save(tx: &Transaction<'_>, base: &Base) -> Result<()> {
    let a = &base.appearance;
    // 类型码与 schema.sql 一致。只更新 Base 拥有的设置，不改其他模块的键。
    let mut stmt = tx.prepare("INSERT INTO settings(key,value,value_type,updated_at)
        VALUES(?1,?2,?3,CAST(unixepoch('subsec')*1000 AS INTEGER))
        ON CONFLICT(key) DO UPDATE SET value=excluded.value,value_type=excluded.value_type,updated_at=excluded.updated_at
        WHERE settings.value IS NOT excluded.value OR settings.value_type<>excluded.value_type")?;
    let mut put = |key: &str, value: Value, kind: i32| -> Result<()> {
        stmt.execute(params![key, value, kind])
            .with_context(|| format!("保存设置 {key} 失败"))?;
        Ok(())
    };
    put("hotkey", base.hotkey.clone().into(), 0)?;
    if let Some(path) = &base.backup {
        put(
            "backup",
            path.to_str()
                .context("备份路径无法无损编码")?
                .to_owned()
                .into(),
            0,
        )?;
    } else {
        put("backup", Value::Null, 4)?;
    }
    for (key, flag) in [
        ("resident", base.resident),
        ("desktop_gesture", base.desktop_gesture),
        ("search_on_summon", base.search_on_summon),
        ("follow", a.follow),
        ("frosted", a.frosted),
    ] {
        put(key, flag.into(), 1)?;
    }
    for (key, preset) in PRESETS.into_iter().zip(&base.layouts) {
        put(key, preset.is_some().into(), 1)?;
    }
    for (key, n) in [
        ("border_opacity", a.border_opacity),
        ("tile_opacity", a.tile_opacity),
        ("icon_dip", a.icon_dip),
        ("opacity", a.opacity),
        (
            "theme",
            match a.theme {
                Theme::Dark => 0,
                Theme::Light => 1,
                Theme::Glass => 2,
            },
        ),
    ] {
        put(key, n.into(), 2)?;
    }
    put("radius_dip", a.radius_dip.into(), 3)
}

/// 不使用默认值填补损坏设置，保留出错键名以便定位。
fn get<T: FromSql>(tx: &Transaction<'_>, key: &str, kind: i32) -> Result<T> {
    tx.query_row(
        "SELECT value FROM settings WHERE key=? AND value_type=?",
        params![key, kind],
        |r| r.get(0),
    )
    .with_context(|| format!("设置 {key} 缺失或类型不符"))
}

pub(super) fn load(tx: &Transaction<'_>) -> Result<Base> {
    let flag = |key: &str| -> Result<bool> {
        match get::<i64>(tx, key, 1)? {
            0 => Ok(false),
            1 => Ok(true),
            v => bail!("设置 {key} 布尔值无效 {v}"),
        }
    };
    let mut base = Base {
        boxes: Vec::new(),
        layouts: Default::default(),
        resident: flag("resident")?,
        desktop_gesture: flag("desktop_gesture")?,
        search_on_summon: flag("search_on_summon")?,
        hotkey: get(tx, "hotkey", 0)?,
        backup: tx
            .query_row(
                "SELECT value FROM settings WHERE key='backup' AND
            ((value_type=4 AND value IS NULL) OR (value_type=0 AND typeof(value)='text'))",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .context("备份路径设置无效")?
            .map(PathBuf::from),
        appearance: Appearance {
            follow: flag("follow")?,
            frosted: flag("frosted")?,
            border_opacity: get(tx, "border_opacity", 2)?,
            tile_opacity: get(tx, "tile_opacity", 2)?,
            icon_dip: get(tx, "icon_dip", 2)?,
            opacity: get(tx, "opacity", 2)?,
            radius_dip: get(tx, "radius_dip", 3)?,
            theme: match get::<i64>(tx, "theme", 2)? {
                0 => Theme::Dark,
                1 => Theme::Light,
                2 => Theme::Glass,
                n => bail!("主题编码无效 {n}"),
            },
        },
    };
    for (key, preset) in PRESETS.into_iter().zip(&mut base.layouts) {
        if flag(key)? {
            *preset = Some(Default::default());
        }
    }
    Ok(base)
}
