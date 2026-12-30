//! 録画フォルダーの一覧。新しい順に、目印の状態といっしょに返す。

use crate::clock::started_at;
use crate::marks::{self, Loaded, Marks, marks_path, thumb_path};
use std::path::{Path, PathBuf};

/// 録画ファイルの名前（`TFT 2026-12-29 07-11-18.mp4`）か。変換の一時ファイルなどは含まない。
pub fn is_recording(name: &str) -> bool {
    started_at(name).is_some()
}

#[derive(Debug)]
pub enum Analysis {
    Missing,
    Broken(String),
    Done(Box<Marks>),
}

#[derive(Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub started: f64,
    pub size: u64,
    pub analysis: Analysis,
    pub has_thumb: bool,
}

/// 録画を新しい順に並べる。読めないフォルダーは Err。
pub fn list(dir: &Path) -> Result<Vec<Entry>, String> {
    // 保存先は最初の録画で作る。親も無いときは、ドライブが外れているなどの異常として知らせる
    if !dir.exists() && dir.parent().is_some_and(Path::exists) {
        return Ok(Vec::new());
    }
    let read =
        std::fs::read_dir(dir).map_err(|e| format!("{} を読めません: {e}", dir.display()))?;
    let mut entries: Vec<Entry> = read
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let started = started_at(&name)?;
            let size = entry.metadata().ok()?.len();
            let path = entry.path();
            let analysis = match marks::load(&path) {
                Loaded::Missing => Analysis::Missing,
                Loaded::Broken(e) => Analysis::Broken(e),
                Loaded::Ok(marks) => Analysis::Done(marks),
            };
            Some(Entry {
                has_thumb: thumb_path(&path).exists(),
                name,
                path,
                started,
                size,
                analysis,
            })
        })
        .collect();
    entries.sort_by(|a, b| b.started.total_cmp(&a.started));
    Ok(entries)
}

/// 目印の `.json` の有無（読めるかは問わない）。
pub fn has_marks_file(video: &Path) -> bool {
    marks_path(video).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_newest_first_and_skips_other_files() {
        let dir = std::env::temp_dir().join(format!("tft-lib-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "TFT 2026-12-27 10-00-00.mp4",
            "TFT 2026-12-29 07-11-18.mp4",
            "TFT 2026-12-28 22-00-00.mp4",
            "TFT 2026-12-29 07-11-18.json",
            "TFT 2026-12-29 07-11-18.converting.mp4",
            "memo.mp4",
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let entries = list(&dir).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "TFT 2026-12-29 07-11-18.mp4",
                "TFT 2026-12-28 22-00-00.mp4",
                "TFT 2026-12-27 10-00-00.mp4"
            ]
        );
        // 壊れた目印は未解析と区別して出す
        assert!(matches!(entries[0].analysis, Analysis::Broken(_)));
        assert!(matches!(entries[1].analysis, Analysis::Missing));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_not_made_yet_is_empty_but_a_missing_drive_is_an_error() {
        let base = std::env::temp_dir();
        assert!(list(&base.join("tft-none")).unwrap().is_empty());
        assert!(list(&base.join("tft-none/TFT")).is_err());
    }
}
