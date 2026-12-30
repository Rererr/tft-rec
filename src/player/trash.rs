//! 録画とクリップの削除。ファイルは Windows のごみ箱へ移すので、間違えても戻せる。

use crate::clips;
use crate::server::is_valid_name;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tft_recorder::convert;
use tft_recorder::marks::{self, Loaded, marks_path, thumb_path};
use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::WindowsProgramming::DRIVE_FIXED;
use windows::Win32::UI::Shell::{
    COPYENGINE_E_USER_CANCELLED, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IShellItem,
    SHCreateItemFromParsingName,
};
use windows::core::HSTRING;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Recordings,
    Clips,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    kind: Kind,
    names: Vec<String>,
}

impl Order {
    /// 1 本を消すときに、いっしょに移すファイル。先頭が動画。
    fn files(&self, dir: &Path, name: &str) -> Result<Vec<PathBuf>, String> {
        let known = match self.kind {
            Kind::Recordings => is_valid_name(name),
            Kind::Clips => clips::is_clip_name(name),
        };
        if !known {
            return Err("名前が正しくありません".into());
        }
        let (video, others) = match self.kind {
            Kind::Recordings => {
                let video = dir.join(name);
                let others = vec![marks_path(&video), thumb_path(&video)];
                (video, others)
            }
            Kind::Clips => {
                let folder = clips::folder(dir);
                (folder.join(name), vec![clips::thumb_path(&folder, name)])
            }
        };
        if !video.is_file() {
            return Err("見つかりません".into());
        }
        if self.kind == Kind::Recordings
            && matches!(marks::load(&video), Loaded::Ok(m) if m.conversion.started.is_some())
        {
            return Err("小さくしている途中です。終わってから消してください".into());
        }
        if !convert::is_free(&video) {
            return Err("録画中か、ほかのアプリが使っています".into());
        }
        let mut files = vec![video];
        files.extend(others.into_iter().filter(|p| p.is_file()));
        Ok(files)
    }
}

/// ごみ箱を使える場所か。共有フォルダーや USB メモリーでは、確認も出ずに完全に消えることがある。
fn has_recycle_bin(dir: &Path) -> bool {
    let full = match dir.canonicalize() {
        // リンクの先が別のドライブや共有フォルダーのことがある
        Ok(full) => full,
        Err(_) => return false,
    };
    let mut root = std::path::PathBuf::new();
    root.extend(full.components().take(2));
    unsafe { GetDriveTypeW(&HSTRING::from(root.as_path())) == DRIVE_FIXED }
}

/// 専用のスレッドから呼ぶこと（COM を初期化する）。
fn recycle(owner: isize, files: &[PathBuf]) -> Result<(), String> {
    let run = || -> windows::core::Result<()> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let operation: IFileOperation =
                CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            operation.SetOwnerWindow(HWND(owner as *mut _))?;
            // 確認は画面で済ませている。大きすぎるなどでごみ箱に入らず、完全に消えるときだけ、Windows に確認させる
            operation.SetOperationFlags(
                FOF_NOCONFIRMATION
                    | FOF_NOERRORUI
                    | FOF_SILENT
                    | FOF_WANTNUKEWARNING
                    | FOFX_RECYCLEONDELETE,
            )?;
            for file in files {
                let item: IShellItem =
                    SHCreateItemFromParsingName(&HSTRING::from(file.as_path()), None)?;
                operation.DeleteItem(&item, None)?;
            }
            operation.PerformOperations()
        }
    };
    run().map_err(|e| match e.code() {
        COPYENGINE_E_USER_CANCELLED => "ごみ箱に入らないため、消しませんでした".into(),
        _ => format!("ごみ箱へ移せません: {e}"),
    })
}

/// 頼まれたものをごみ箱へ移し、移せた名前と、移せなかった名前・理由を返す。
pub fn delete(owner: isize, dir: &Path, body: &[u8]) -> Result<Value, String> {
    let order: Order =
        serde_json::from_slice(body).map_err(|e| format!("消すものを読み取れません: {e}"))?;
    let mut failed = Vec::new();
    let mut found = Vec::new();
    for name in &order.names {
        match order.files(dir, name) {
            Ok(files) => found.push((name, files)),
            Err(reason) => failed.push(json!({ "name": name, "reason": reason })),
        }
    }
    let mut deleted = Vec::new();
    if !found.is_empty() {
        let videos: Vec<PathBuf> = found.iter().map(|(_, f)| f[0].clone()).collect();
        let result = match has_recycle_bin(dir) {
            true => recycle(owner, &videos),
            false => {
                Err("この保存先にはごみ箱がありません。エクスプローラーで消してください".into())
            }
        };
        // 動画が残ったときに、解析の結果だけを失わないよう、消えたものの分だけあとから移す
        let others: Vec<PathBuf> = found
            .iter()
            .filter(|(_, files)| !files[0].exists())
            .flat_map(|(_, files)| files[1..].iter().cloned())
            .collect();
        if !others.is_empty()
            && let Err(e) = recycle(owner, &others)
        {
            // 動画が無ければ一覧には出ないので、残っても害はない
            eprintln!("{e}");
        }
        // まとめて頼んでも一部だけ失敗することがあるので、動画が無くなったかで 1 本ずつ決める
        for (name, files) in found {
            if !files[0].exists() {
                if order.kind == Kind::Recordings {
                    // 済んだ区切りだけの作業用。残っても、常駐側が次に変換を探すときに片付ける
                    let _ = convert::remove_parts(&convert::parts_dir(&files[0]));
                }
                deleted.push(name);
                continue;
            }
            let reason = match &result {
                Ok(()) => "ごみ箱へ移しませんでした".to_owned(),
                Err(e) => e.clone(),
            };
            failed.push(json!({ "name": name, "reason": reason }));
        }
    }
    Ok(json!({ "deleted": deleted, "failed": failed }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};
    use windows::core::w;

    fn folder(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tft-trash-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("クリップ/.thumbs")).unwrap();
        dir
    }

    fn order(kind: Kind) -> Order {
        Order {
            kind,
            names: Vec::new(),
        }
    }

    #[test]
    fn only_known_names_and_unused_files_can_be_deleted() {
        let dir = folder("check");
        let name = "TFT 2026-12-29 07-11-18.mp4";
        let video = dir.join(name);
        std::fs::write(&video, b"x").unwrap();
        std::fs::write(marks_path(&video), b"{").unwrap();
        let recordings = order(Kind::Recordings);
        assert_eq!(
            recordings.files(&dir, name).unwrap(),
            [video.clone(), marks_path(&video)]
        );
        for bad in ["config.toml", "..\\TFT 2026-12-29 07-11-18.mp4", "memo.mp4"] {
            assert!(recordings.files(&dir, bad).is_err(), "{bad}");
        }
        assert!(
            recordings
                .files(&dir, "TFT 2026-12-28 07-11-18.mp4")
                .is_err()
        );
        assert!(order(Kind::Clips).files(&dir, "..\\a.mp4").is_err());

        let open = std::fs::File::open(&video).unwrap();
        assert!(recordings.files(&dir, name).is_err());
        drop(open);

        let mut converting = marks::Marks::default();
        converting.conversion.started = Some(1.0);
        marks::save(&video, &converting).unwrap();
        assert!(recordings.files(&dir, name).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 小さなファイルを、実際のごみ箱へ移す。
    #[test]
    #[ignore = "この PC のごみ箱を使う"]
    fn files_go_to_the_recycle_bin_and_the_rest_stay() {
        let dir = folder("real");
        let names = ["TFT 2026-12-29 07-11-18.mp4", "TFT 2026-12-28 07-11-18.mp4"];
        for name in names {
            std::fs::write(dir.join(name), b"test").unwrap();
            std::fs::write(thumb_path(&dir.join(name)), b"test").unwrap();
        }
        let kept = dir.join("TFT 2026-12-27 07-11-18.mp4");
        std::fs::write(&kept, b"test").unwrap();
        let used = std::fs::File::open(dir.join(names[1])).unwrap();
        let body = json!({ "kind": "recordings", "names": names }).to_string();
        let result = delete(0, &dir, body.as_bytes()).unwrap();
        assert_eq!(result["deleted"], json!([names[0]]));
        assert_eq!(result["failed"][0]["name"], names[1]);
        assert!(!dir.join(names[0]).exists() && !thumb_path(&dir.join(names[0])).exists());
        assert!(dir.join(names[1]).exists() && kept.exists());
        drop(used);
        println!("dir: {}", dir.display());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_local_disk_has_a_recycle_bin() {
        assert!(has_recycle_bin(&std::env::temp_dir()));
        assert!(!has_recycle_bin(Path::new(r"\\no-such-host\share\TFT")));
    }

    /// 中身の無い巨大なファイル（ディスクは使わない）で、ごみ箱の上限を超えたときを確かめる。
    #[test]
    #[ignore = "この PC のごみ箱を使う"]
    fn a_file_too_big_for_the_recycle_bin_is_kept_when_refused() {
        let dir = folder("huge");
        let name = "TFT 2026-12-29 07-11-18.mp4";
        let video = dir.join(name);
        std::fs::write(&video, b"x").unwrap();
        std::fs::write(marks_path(&video), b"{").unwrap();
        let sparse = std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(&video)
            .output()
            .unwrap();
        assert!(sparse.status.success());
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&video)
            .unwrap();
        file.set_len(8 << 40).unwrap();
        drop(file);
        let body = json!({ "kind": "recordings", "names": [name] }).to_string();
        // Windows の確認が出たら、消さずに閉じる
        let asked = std::thread::spawn(|| {
            for _ in 0..100 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if let Ok(window) = unsafe { FindWindowW(None, w!("ファイルの削除")) } {
                    let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                    return true;
                }
            }
            false
        });
        let result = delete(0, &dir, body.as_bytes()).unwrap();
        println!("{result}");
        let kept = video.exists() && marks_path(&video).exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(asked.join().unwrap() && kept);
        assert_eq!(result["failed"][0]["name"], name);
    }
}
