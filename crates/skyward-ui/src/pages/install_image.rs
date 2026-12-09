//! Image confirmation uses the shared Recovery controls and measures every row.
use super::*;
use crate::app::Choice;

pub fn render(cx: &Ctx, choice: &Choice) -> Frame {
    let mut measure = Canvas::band(cx.t.m.w, u32::MAX, 0..0, 0..0, cx.t.pal.bg);
    let bottom = content(&mut measure, cx, choice, &mut Vec::new());
    let mut c = sheet(cx, fitted(cx.t, bottom), cx.t.pal.bg);
    let mut out = Vec::new();
    content(&mut c, cx, choice, &mut out);
    Frame::new(cx.t, c, out, install_title(cx.state.lang, cx.state.source), cx.t.m.content_top)
}

fn target_detail(l: Lang, target: &skyward_install::ImageTarget, kind: skyward_install::ImageKind) -> String {
    use skyward_install::TargetBlock;
    let slots = if target.slots.is_empty() {
        l.pick(crate::lang::legacy(["无 A/B 槽位", "無 A/B 槽位", "No A/B slots"])).to_string()
    } else { fmt::slots(l, &target.slots) };
    let source = l.pick(if target.logical { crate::lang::legacy(["逻辑分区", "邏輯分割區", "Logical partition"]) } else { crate::lang::legacy(["by-name 分区", "by-name 分割區", "by-name partition"]) });
    let shared = if target.shared { l.pick(crate::lang::legacy(["；含共享分区", "；含共用分割區", "; shared entry"])) } else { "" };
    let reason = l.pick(match target.blocked(kind) {
        None => crate::lang::legacy(["可选择；写入前将核对容量与占用", "可選擇；寫入前將核對容量與佔用", "Selectable; capacity and use checked before writing"]),
        Some(TargetBlock::IncompatibleKind) => crate::lang::legacy(["不可选：与镜像类型不兼容", "不可選：與映像檔類型不相容", "Unavailable: incompatible image type"]),
        Some(TargetBlock::MissingSlots) => crate::lang::legacy(["不可选：缺少完整 A/B 槽位", "不可選：缺少完整 A/B 槽位", "Unavailable: complete A/B slots required"]),
        Some(TargetBlock::LogicalKind) => crate::lang::legacy(["不可选：逻辑分区仅接受兼容文件系统镜像", "不可選：邏輯分割區僅接受相容檔案系統映像檔", "Unavailable: logical target requires a filesystem image"]),
        Some(TargetBlock::Unavailable) if target.logical && target.name.ends_with("-cow") => crate::lang::legacy(["不可选：LP 元数据标记为 COW，仅供显示", "不可選：LP 中繼資料標記為 COW，僅供顯示", "Unavailable: LP metadata marks this copy-on-write entry as display-only"]),
        Some(TargetBlock::Unavailable) if target.logical => crate::lang::legacy(["不可选：LP 元数据标记分区已禁用或为空", "不可選：LP 中繼資料標記分割區已停用或為空", "Unavailable: LP metadata marks this partition disabled or empty"]),
        Some(TargetBlock::Unavailable) => crate::lang::legacy(["不可选：分区链接目标不存在", "不可選：分割區連結目標不存在", "Unavailable: partition link target is missing"]),
        Some(TargetBlock::UnsupportedKind) => crate::lang::legacy(["不可选：此镜像类型暂不支持写入", "不可選：此映像檔類型暫不支援寫入", "Unavailable: this image type is not supported for writing"]),
    });
    format!("{source} · {slots}{shared} · {reason}")
}

fn content(c: &mut Canvas, cx: &Ctx, choice: &Choice, out: &mut Vec<Hit>) -> f32 {
    let (t, f, s, i, l) = (cx.t, cx.f, cx.state, cx.info, cx.state.lang);
    let (name, holds) = fmt::image_kind(l, choice.kind);
    let size = fmt::bytes(choice.size);
    let detail = crate::tr!(l, "{size}，{holds}", "{size}，{holds}", "{size} · {holds}");
    let y = widgets::list(c, t, f, t.m.content_top, &[standing(name, GREEN, Icon::Install, &detail)]).bottom;
    let y = widgets::section(c, t, f, y, l.pick(crate::texts::flash::PARTITION));
    let details: Vec<_> = choice.partitions.iter().map(|target| target_detail(l, target, choice.kind)).collect();
    let rows: Vec<Row> = choice.partitions.iter().zip(&details).enumerate()
        .map(|(k, (target, detail))| {
            let enabled = target.partition(choice.kind).is_some();
            Row::new(&target.name).subtitle(detail)
                .trail(if enabled { Trail::Check(k == choice.partition) } else { Trail::None })
                .tint(if enabled { t.pal.text } else { t.pal.subtitle })
        }).collect();
    let parts = widgets::list(c, t, f, y, &rows);
    for (k, target) in choice.partitions.iter().enumerate() {
        if target.partition(choice.kind).is_some() {
            out.push(Hit { rect: parts.rows[k], action: Action::FlashPartition(k) });
        }
    }
    let Some(selected) = choice.selected() else {
        return widgets::footnote(c, t, f, parts.bottom, l.pick(crate::lang::legacy([
            "暂无兼容目标；请核对镜像类型与已检测槽位。返回可取消刷入。",
            "暫無相容目標；請核對映像檔類型與已偵測槽位。返回可取消刷入。",
            "No compatible target. Check the image type and detected slots. Go back to cancel.",
        ])));
    };
    // Slot choices reflect the installer's public target placement. Logical
    // partitions go to the running slot; the whole super device has no slot.
    let bottom = match selected.place {
        FlashPlace::Slotted => {
            let y = widgets::section(c, t, f, parts.bottom, l.pick(texts::slot::TITLE));
            let titles = Pick::ALL.map(|p| if p == Pick::Both {
                l.pick(crate::lang::legacy(["两个槽位 A 和 B", "兩個槽位 A 和 B", "Both slots A and B"])).into()
            } else { pick_title(l, p, i.slot) });
            let rows: Vec<Row> = Pick::ALL.iter().zip(&titles).map(|(p, title)| Row::new(title).trail(Trail::Check(*p == choice.pick))).collect();
            let picks = widgets::list(c, t, f, y, &rows);
            out.extend(hits(&picks.rows, &Pick::ALL.map(Action::FlashSlots)));
            picks.bottom
        }
        FlashPlace::Logical => {
            let y = widgets::section(c, t, f, parts.bottom, l.pick(texts::slot::TITLE));
            let title = pick_title(l, Pick::Current, i.slot);
            widgets::list(c, t, f, y, &[Row::new(&title).trail(Trail::Check(true))]).bottom
        }
        FlashPlace::Single => parts.bottom,
    };
    let (label, danger) = confirm_label(Confirm::Flash, s);
    let track = widgets::confirm(c, t, f, bottom + t.m.dp(28.0), label, danger, s.confirm);
    out.push(Hit { rect: track, action: Action::Confirm(Confirm::Flash) });
    let note = l.pick(match s.source {
        Source::Computer => crate::texts::flash::OVERWRITES_ENDS_SIDELOAD,
        Source::Rescue => crate::texts::flash::OVERWRITES_LEAVES_RESCUE,
        Source::File(_) | Source::Opened { .. } | Source::Asked { .. } => crate::texts::flash::OVERWRITES,
    });
    widgets::footnote(c, t, f, track.y + track.h, note)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cow_inventory_explains_why_the_row_is_display_only() {
        let target = skyward_install::ImageTarget {
            name: "odm-cow".into(), slots: vec![Slot::A], shared: false, logical: true, unavailable: true,
        };
        let kind = skyward_install::ImageKind::Filesystem(skyward_install::Filesystem::Ext4);
        let detail = target_detail(Lang::Hans, &target, kind);
        assert!(detail.contains("COW，仅供显示"), "{detail}");
        assert!(target.partition(kind).is_none());
    }
}
