//! 設定画面とのやり取り。設定ファイルと、Windows 側にある状態（自動起動など）をまとめて扱う。

use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tft_recorder::config::Config;
use tft_recorder::signals::{self, ResidentState};
use tft_recorder::{convert, disk, microphones, startup};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::HSTRING;

const RECORDER_EXE: &str = "tft-recorder.exe";
const PLAYER_EXE: &str = "tft-player.exe";
const LOG_FILE: &str = "tft-recorder.log";

/// 画面から送られる設定の全体。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    config: Config,
    autostart: bool,
    start_menu: bool,
}

#[derive(Clone)]
pub struct Settings {
    app_dir: PathBuf,
}

impl Settings {
    pub fn new(app_dir: PathBuf) -> Self {
        Self { app_dir }
    }

    fn config_path(&self) -> PathBuf {
        self.app_dir.join("config.toml")
    }

    pub fn load(&self) -> Result<Config, String> {
        Config::load(&self.config_path())
    }

    /// 画面に出す内容。
    pub fn read(&self) -> Result<Value, String> {
        let config = self.load()?;
        let (microphones, microphone_error) = match microphones::list() {
            Ok(found) => (found, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        Ok(json!({
            "free": free_bytes(&config.output_dir),
            "config": config,
            "defaults": Config::default(),
            "autostart": startup::autostart(&self.app_dir.join(RECORDER_EXE)),
            "start_menu": startup::in_start_menu(),
            "microphones": microphones
                .iter()
                .map(|m| json!({ "id": m.id, "name": m.name }))
                .collect::<Vec<_>>(),
            "microphone_error": microphone_error,
            "ffmpeg": convert::find_ffmpeg().is_some(),
            "resident": resident(),
            "version": env!("CARGO_PKG_VERSION"),
        }))
    }

    /// 確かめてから保存し、保存した設定を返す。Windows 側の状態は、変わったものだけ書き換える。
    pub fn save(&self, body: &[u8]) -> Result<Config, String> {
        let saved: Saved =
            serde_json::from_slice(body).map_err(|e| format!("設定を読み取れません: {e}"))?;
        saved.config.check()?;
        let dir = &saved.config.output_dir;
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("保存先 {} を使えません: {e}", dir.display()))?;
        saved.config.save(&self.config_path())?;
        let recorder = self.app_dir.join(RECORDER_EXE);
        if startup::autostart(&recorder) != saved.autostart {
            startup::set_autostart(&recorder, saved.autostart)?;
        }
        if startup::in_start_menu() != saved.start_menu {
            startup::set_start_menu(&self.app_dir.join(PLAYER_EXE), saved.start_menu)?;
        }
        Ok(saved.config)
    }

    pub fn start_resident(&self) -> Result<(), String> {
        if signals::resident_state() != ResidentState::Stopped {
            return Ok(());
        }
        let exe = self.app_dir.join(RECORDER_EXE);
        std::process::Command::new(&exe)
            .spawn()
            .map(drop)
            .map_err(|e| format!("{} を起動できません: {e}", exe.display()))
    }

    pub fn open_log(&self) -> Result<(), String> {
        let log = self.app_dir.join(LOG_FILE);
        if !log.is_file() {
            return Err("記録はまだありません".into());
        }
        std::process::Command::new("notepad")
            .arg(&log)
            .spawn()
            .map(drop)
            .map_err(|e| format!("記録を開けません: {e}"))
    }
}

/// まだ無いフォルダーは、作られる場所のドライブの空きを答える。
fn free_bytes(dir: &Path) -> Option<u64> {
    dir.ancestors()
        .find(|d| d.is_dir())
        .and_then(|d| disk::free_bytes(d).ok())
}

pub fn resident() -> &'static str {
    match signals::resident_state() {
        ResidentState::Stopped => "stopped",
        ResidentState::Waiting => "waiting",
        ResidentState::Recording => "recording",
    }
}

/// フォルダーを選ばせる。取り消されたら None。専用のスレッドから呼ぶこと（COM を初期化する）。
pub fn pick_folder(owner: isize, current: &Path) -> Result<Option<PathBuf>, String> {
    let show = || -> windows::core::Result<Option<PathBuf>> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            dialog.SetTitle(&HSTRING::from("録画の保存先"))?;
            // 今の保存先が消えているときは、Windows が覚えている場所から始める
            if let Ok(folder) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(current), None)
            {
                dialog.SetFolder(&folder)?;
            }
            match dialog.Show(Some(HWND(owner as *mut _))) {
                Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
                other => other?,
            }
            let raw = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = String::from_utf16_lossy(raw.as_wide());
            CoTaskMemFree(Some(raw.0.cast()));
            Ok(Some(PathBuf::from(path)))
        }
    };
    show().map_err(|e| format!("フォルダーを選べません: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_settings_do_not_reach_the_file() {
        let dir = std::env::temp_dir().join(format!("tft-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings::new(dir.clone());
        let before = settings.load().unwrap();
        let body = |config: Value| {
            json!({ "config": config, "autostart": false, "start_menu": startup::in_start_menu() })
                .to_string()
                .into_bytes()
        };
        let mut config = serde_json::to_value(&before).unwrap();
        config["fps"] = json!(0);
        assert!(settings.save(&body(config.clone())).is_err());
        config["fps"] = json!("60");
        assert!(settings.save(&body(config.clone())).is_err());
        config["fps"] = json!(60);
        config["unknown"] = json!(1);
        assert!(settings.save(&body(config)).is_err());
        assert_eq!(settings.load().unwrap(), before);

        let mut config = serde_json::to_value(&before).unwrap();
        config["output_dir"] = json!(dir.join("videos"));
        config["keep_recent"] = json!(8);
        let saved = settings.save(&body(config)).unwrap();
        assert_eq!(saved.keep_recent, 8);
        assert_eq!(settings.load().unwrap(), saved);
        assert!(dir.join("videos").is_dir());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
