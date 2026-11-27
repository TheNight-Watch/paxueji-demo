//! 图鉴存储：每条收藏 = `<id>.jpg`（640×480 照片）+ `<id>.json`（知识卡片与时间）。
//!
//! 目录默认 `/root/paxueji_tujian`（不在应用目录里，重新部署不会被覆盖；
//! 可用环境变量 `PAXUEJI_ALBUM_DIR` 改）。id 是收藏时刻（`20261127-193012-345`），
//! 按文件名倒序就是新的在前。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use o5_camera::PreviewFrame;
use o5_ui::{AlbumEntry, Image, KnowledgeCard};
use serde_json::{json, Value};

const DEFAULT_DIR: &str = "/root/paxueji_tujian";
/// 最多保留多少条（超出时删最旧的，板子存储有限）。
pub(super) const MAX_ITEMS: usize = 200;
const PHOTO_QUALITY: u8 = 85;
const THUMB_W: u32 = o5_ui::layout::ALBUM_THUMB_W as u32;
const THUMB_H: u32 = o5_ui::layout::ALBUM_THUMB_H as u32;

pub(super) fn album_dir() -> PathBuf {
    std::env::var("PAXUEJI_ALBUM_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DIR))
}

fn card_json(card: Option<&KnowledgeCard>) -> Value {
    match card {
        Some(c) => json!({"title": c.title, "points": c.points, "source": c.source}),
        None => Value::Null,
    }
}

fn card_from_json(v: &Value) -> Option<KnowledgeCard> {
    let title = v.get("title")?.as_str()?.to_string();
    let points = v
        .get("points")?
        .as_array()?
        .iter()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect();
    let source = v.get("source").and_then(Value::as_str).map(str::to_string);
    Some(KnowledgeCard { title, points, source })
}

fn write_meta(dir: &Path, id: &str, saved_at: &str, card: Option<&KnowledgeCard>) -> std::io::Result<()> {
    let meta = json!({"id": id, "savedAt": saved_at, "card": card_json(card)});
    let tmp = dir.join(format!("{id}.json.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&meta).unwrap_or_default())?;
    std::fs::rename(&tmp, dir.join(format!("{id}.json")))
}

/// 把一帧（640×480 预览）和卡片存进图鉴，返回给界面用的条目。
pub(super) fn save(dir: &Path, frame: &PreviewFrame, card: Option<&KnowledgeCard>) -> Result<AlbumEntry, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败 {}: {e}", dir.display()))?;
    let now = chrono::Local::now();
    let id = now.format("%Y%m%d-%H%M%S-%3f").to_string();
    let saved_at = now.format("%-m月%-d日 %H:%M").to_string();
    let jpeg = frame.to_jpeg(PHOTO_QUALITY).ok_or("照片编码失败")?;
    let photo_path = dir.join(format!("{id}.jpg"));
    std::fs::write(&photo_path, &jpeg).map_err(|e| format!("写照片失败: {e}"))?;
    write_meta(dir, &id, &saved_at, card).map_err(|e| format!("写卡片失败: {e}"))?;
    let img = Image::from_rgb(frame.width, frame.height, frame.data.clone()).ok_or("帧尺寸不对")?;
    let thumb = Arc::new(img.scaled(THUMB_W, THUMB_H));
    prune(dir);
    Ok(AlbumEntry { id, saved_at, card: card.cloned(), thumb, photo_path })
}

/// 收藏时还没卡片，模型讲完后补写。
pub(super) fn set_card(dir: &Path, id: &str, card: &KnowledgeCard) -> Result<(), String> {
    let path = dir.join(format!("{id}.json"));
    let text = std::fs::read_to_string(&path).map_err(|e| format!("读 {id}.json 失败: {e}"))?;
    let meta: Value = serde_json::from_str(&text).map_err(|e| format!("{id}.json 坏了: {e}"))?;
    let saved_at = meta.get("savedAt").and_then(Value::as_str).unwrap_or_default().to_string();
    write_meta(dir, id, &saved_at, Some(card)).map_err(|e| format!("写卡片失败: {e}"))
}

/// 已存的 id，新的在前。
fn list_ids(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut ids: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_string))
        .filter(|id| dir.join(format!("{id}.jpg")).is_file())
        .collect();
    ids.sort_unstable_by(|a, b| b.cmp(a));
    ids
}

fn prune(dir: &Path) {
    for id in list_ids(dir).into_iter().skip(MAX_ITEMS) {
        let _ = std::fs::remove_file(dir.join(format!("{id}.jpg")));
        let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
        log::info!(target: "o5.main", "[图鉴] 超过 {MAX_ITEMS} 条，删掉最旧的 {id}");
    }
}

/// 启动时加载全部收藏（缩略图按 DCT 缩放解码，每张几毫秒）。坏文件跳过。
pub(super) fn load_all(dir: &Path) -> Vec<AlbumEntry> {
    list_ids(dir)
        .into_iter()
        .take(MAX_ITEMS)
        .filter_map(|id| {
            let meta: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(format!("{id}.json"))).ok()?).ok()?;
            let photo_path = dir.join(format!("{id}.jpg"));
            let bytes = std::fs::read(&photo_path).ok()?;
            let small = Image::decode_jpeg(&bytes, Some((THUMB_W as u16, THUMB_H as u16)))?;
            let thumb = Arc::new(small.scaled(THUMB_W, THUMB_H));
            Some(AlbumEntry {
                saved_at: meta.get("savedAt").and_then(Value::as_str).unwrap_or_default().to_string(),
                card: meta.get("card").and_then(card_from_json),
                id,
                thumb,
                photo_path,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> PreviewFrame {
        let data = (0..640 * 480).flat_map(|i| [(i % 640 / 3) as u8, (i / 640 / 2) as u8, 90]).collect();
        PreviewFrame { width: 640, height: 480, data }
    }

    #[test]
    fn save_load_and_fill_card() {
        let dir = std::env::temp_dir().join(format!("pax_album_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let card = KnowledgeCard { title: "苹果".into(), points: vec!["红红的".into(), "很甜".into()], source: None };
        let a = save(&dir, &frame(), Some(&card)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = save(&dir, &frame(), None).unwrap();
        assert_eq!((a.thumb.width, a.thumb.height), (THUMB_W, THUMB_H));

        let all = load_all(&dir);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, b.id, "新的在前");
        assert!(all[0].card.is_none());
        assert_eq!(all[1].card.as_ref().unwrap().title, "苹果");
        assert_eq!((all[1].thumb.width, all[1].thumb.height), (THUMB_W, THUMB_H));

        set_card(&dir, &b.id, &card).unwrap();
        let all = load_all(&dir);
        assert_eq!(all[0].card.as_ref().unwrap().points, vec!["红红的", "很甜"]);
        assert_eq!(all[0].saved_at, b.saved_at);
        // 大图能解回 640×480
        let big = Image::decode_jpeg(&std::fs::read(&all[0].photo_path).unwrap(), None).unwrap();
        assert_eq!((big.width, big.height), (640, 480));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_dir_loads_empty() {
        assert!(load_all(Path::new("/nonexistent/pax_album")).is_empty());
    }
}
