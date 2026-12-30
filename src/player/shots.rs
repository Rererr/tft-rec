//! 再生中の 1 コマを画像で残す。画面が作った PNG を、録画フォルダーの中の「スクリーンショット」に保存する。

use crate::clips;
use crate::server::is_valid_name;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const FOLDER: &str = "スクリーンショット";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// まだ使われていない名前。動画の名前に、動画の中での時刻を付けたもの。
fn free_path(folder: &Path, video: &str, ms: u64) -> PathBuf {
    let stem = video.trim_end_matches(".mp4");
    let (minutes, seconds, tenth) = (ms / 60_000, ms / 1000 % 60, ms / 100 % 10);
    let base = format!("{stem} {minutes:02}m{seconds:02}.{tenth}s");
    let mut path = folder.join(format!("{base}.png"));
    let mut number = 2;
    while path.exists() {
        path = folder.join(format!("{base} ({number}).png"));
        number += 1;
    }
    path
}

/// `target` は `<動画の中での時刻（ミリ秒）>/<動画の名前>`。保存した画像はクリップボードにも入れる。
pub fn save(dir: &Path, target: &str, image: &[u8]) -> Result<Value, String> {
    let (ms, video) = target
        .split_once('/')
        .and_then(|(ms, video)| Some((ms.parse().ok()?, video)))
        .filter(|(_, video)| is_valid_name(video) || clips::is_clip_name(video))
        .ok_or("動画の名前か時刻が正しくありません")?;
    if !image.starts_with(PNG) {
        return Err("画像を受け取れませんでした".into());
    }
    let folder = dir.join(FOLDER);
    std::fs::create_dir_all(&folder)
        .map_err(|e| format!("{} を作れません: {e}", folder.display()))?;
    let path = free_path(&folder, video, ms);
    std::fs::write(&path, image).map_err(|e| {
        // 容量不足などで途中まで書けたものを残さない
        let _ = std::fs::remove_file(&path);
        format!("{} に保存できません: {e}", path.display())
    })?;
    // ほかのアプリがクリップボードを使っていても、保存はできている
    let copied = clips::copy_file(&path)
        .inspect_err(|e| eprintln!("{e}"))
        .is_ok();
    Ok(json!({ "copied": copied }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_has_the_time_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("tft-shot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = "TFT 2026-12-29 07-11-18.mp4";
        let first = free_path(&dir, video, 354_090);
        assert!(first.ends_with("TFT 2026-12-29 07-11-18 05m54.0s.png"));
        std::fs::write(&first, PNG).unwrap();
        let second = free_path(&dir, video, 354_090);
        assert!(second.ends_with("TFT 2026-12-29 07-11-18 05m54.0s (2).png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wrong_names_and_other_data_are_refused_before_writing() {
        let dir = std::env::temp_dir().join(format!("tft-shot-bad-{}", std::process::id()));
        let video = "TFT 2026-12-29 07-11-18.mp4";
        for (target, image) in [
            (format!("1000/..\\{video}"), PNG),
            (format!("1000/../{video}"), PNG),
            (format!("-1/{video}"), PNG),
            (video.to_owned(), PNG),
            (format!("1000/{video}"), b"<html>"),
        ] {
            assert!(save(&dir, &target, image).is_err(), "{target}");
        }
        assert!(!dir.exists());
    }
}
