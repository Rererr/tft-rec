//! 録画フォルダーの一覧。新しい順に、目印の状態といっしょに返す。

use crate::clock::started_at;
use crate::marks::{self, Loaded, Marks, Status, marks_path, thumb_path};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::ERROR_SHARING_VIOLATION;

/// 録画ファイルの名前（`TFT 2026-12-29 07-11-18.mp4`）か。変換の一時ファイルなどは含まない。
pub fn is_recording(name: &str) -> bool {
    started_at(name).is_some()
}

#[derive(Debug)]
pub enum Analysis {
    /// 録画中で、まだ解析できない
    Recording,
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

/// 書き込み中のファイルか（書き込みを許さない共有の指定では開けないことで見分ける）。
fn is_being_written(path: &Path) -> bool {
    const SHARE_READ_AND_DELETE: u32 = 0x1 | 0x4;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_AND_DELETE)
        .open(path)
        .is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32))
}

/// 解析が済んでいない録画（失敗したものを含み、録画中のものは含まない）の名前。
pub fn unanalyzed(dir: &Path) -> Result<Vec<String>, String> {
    Ok(list(dir)?
        .into_iter()
        .filter(|e| match &e.analysis {
            Analysis::Recording => false,
            Analysis::Missing | Analysis::Broken(_) => true,
            Analysis::Done(marks) => marks.status == Status::Failed,
        })
        .map(|e| e.name)
        .collect())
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
                Loaded::Missing if is_being_written(&path) => Analysis::Recording,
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
    fn a_recording_in_progress_is_not_offered_for_analysis() {
        let dir = std::env::temp_dir().join(format!("tft-lib-writing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let [writing, missing, failed, broken, done] = [
            "TFT 2026-12-29 07-11-18.mp4",
            "TFT 2026-12-28 22-00-00.mp4",
            "TFT 2026-12-27 10-00-00.mp4",
            "TFT 2026-12-26 10-00-00.mp4",
            "TFT 2026-12-25 10-00-00.mp4",
        ];
        for name in [missing, failed, broken, done] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        marks::save(&dir.join(failed), &Marks::failed(1.0, "x".into())).unwrap();
        std::fs::write(marks_path(&dir.join(broken)), b"{").unwrap();
        let analyzed = Marks {
            status: Status::Done,
            ..Marks::default()
        };
        marks::save(&dir.join(done), &analyzed).unwrap();
        let writer = std::fs::File::create(dir.join(writing)).unwrap();
        // 再生や解析で読んでいるだけのものは、録画中とみなさない
        let reader = std::fs::File::open(dir.join(missing)).unwrap();

        let entries = list(&dir).unwrap();
        assert!(matches!(entries[0].analysis, Analysis::Recording));
        assert!(matches!(entries[1].analysis, Analysis::Missing));
        assert_eq!(unanalyzed(&dir).unwrap(), [missing, failed, broken]);

        drop(writer);
        assert_eq!(
            unanalyzed(&dir).unwrap(),
            [writing, missing, failed, broken]
        );
        drop(reader);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_not_made_yet_is_empty_but_a_missing_drive_is_an_error() {
        let base = std::env::temp_dir();
        assert!(list(&base.join("tft-none")).unwrap().is_empty());
        assert!(list(&base.join("tft-none/TFT")).is_err());
    }
}
