use super::*;
use crate::restore::{Counts, Destination, Outcome, Plan, Policy, Summary};
use std::path::PathBuf;

#[test]
fn db11_result_text() {
    let mut result = Summary::default();
    for (kind, path) in [
        (Destination::Original, "原目录/长中文名称 (2).lnk"),
        (Destination::Desktop, "桌面/链接.lnk"),
        (Destination::Unmap, "文档/保留.txt"),
        (Destination::Existing, "公共/副本.url"),
    ] {
        let path = PathBuf::from(path);
        if kind == Destination::Existing {
            result.skipped.push("副本".into());
        } else {
            result.saved.push(path.clone());
        }
        result.outcomes.push((
            "id".into(),
            Outcome {
                destination: kind,
                path,
                reason: (kind == Destination::Desktop).then(|| "原目录离线".into()),
                renamed: kind == Destination::Original,
            },
        ));
    }
    result.failed.push("保管目录/错误.lnk  占用".into());
    result.cancelled = 2;
    let (header, rows) = summary_text(&result, false);
    for word in ["还原 2", "解除映射 1", "跳过 1", "失败 1", "未开始 2"] {
        assert!(header.contains(word), "{header}");
    }
    let body = rows.join("\n");
    for word in [
        "自动编号",
        "原目录离线",
        "保留原件",
        "保管目录/错误.lnk",
        "重试",
        "长中文名称 (2).lnk",
    ] {
        assert!(body.contains(word), "{body}");
    }
    assert!(
        !rows
            .iter()
            .any(|v| v.contains("保留.txt") && v.contains("已移动"))
    );
}

#[test]
fn db11_preview_text() {
    let plan = Plan {
        items: vec![crate::model::Item::new("异常.url")],
        conflicts: vec![],
        policy: Policy::Desktop,
        previews: vec![Err("保管身份不符".into())],
        counts: Counts {
            unavailable: 1,
            ..Default::default()
        },
    };
    let msg = restore_preview(&plan, "测试", true);
    for word in ["本次全部到个人桌面", "异常.url", "保管身份不符", "删除"] {
        assert!(msg.contains(word), "{msg}");
    }
}
