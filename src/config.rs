use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONVERT_KBPS: u32 = 1300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// 試合を自動録画するか
    pub enabled: bool,
    /// マイクも録音するか
    pub microphone: bool,
    /// 録音するマイクの ID。空なら Windows の既定のマイク
    pub mic_device: String,
    /// マイクの音量（%）。100 で録ったまま
    pub mic_volume: u32,
    /// マウスカーソルも映すか
    pub capture_cursor: bool,
    pub output_dir: PathBuf,
    pub fps: u32,
    /// 録画の高さの上限（画素）。これより大きい画面は縮めて録る。0 なら縮めない
    pub max_height: u32,
    /// 映像の平均ビットレート。12 で 1 時間あたり約 5.5GB
    pub video_mbps: u32,
    /// 空き容量がこれを下回ったら録画しない（録画中なら止める）
    pub min_free_gb: u64,
    /// 新しい順に `keep_recent` 試合を除いた古い録画を、ffmpeg で小さい HEVC へ変換するか
    pub convert_old: bool,
    /// 変換せずにそのまま残す新しい録画の数
    pub keep_recent: usize,
    /// 変換後の映像の平均ビットレート（kbps）
    pub convert_kbps: u32,
    /// TFT を閉じている間だけ変換するか。false なら、試合の合間（ロビー）にも変換する
    pub convert_only_when_closed: bool,
    /// 常駐側のアイコンをタスクトレイに出すか
    pub tray_icon: bool,
    /// 録画に失敗したときに Windows の通知を出すか
    pub notify_errors: bool,
    /// 試合の録画と解析が終わったら、プレイヤーを開くか
    pub open_after_match: bool,
    /// プレイヤーをタスクバーに出すか
    pub taskbar: bool,
    /// 録画を開いたら、すぐ再生を始めるか
    pub autoplay: bool,
    /// 開いたときの再生速度
    pub default_speed: f64,
    /// 敗北へ飛んだとき、戦闘開始の何秒前から再生するか
    pub defeat_preroll: u32,
    /// 左右キーで進む・戻る秒数
    pub seek_seconds: u32,
}

/// プレイヤーで選べる再生速度。
pub const SPEEDS: [f64; 9] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];

/// 「ビデオ」の実際の場所。別のドライブへ移されていることがある。
/// OneDrive の中なら使わない。1 時間で数 GB の録画が、自動でアップロードされてしまう。
fn videos_folder() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe {
        let text = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None).ok()?;
        let path = text.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(text.0.cast()));
        path.filter(|p| std::env::var_os("OneDrive").is_none_or(|root| !p.starts_with(root)))
    }
}

impl Default for Config {
    fn default() -> Self {
        let videos = videos_folder().unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join("Videos")
        });
        Self {
            enabled: true,
            microphone: false,
            mic_device: String::new(),
            mic_volume: 100,
            capture_cursor: true,
            output_dir: videos.join("TFT"),
            fps: 60,
            max_height: 0,
            video_mbps: 12,
            min_free_gb: 15,
            convert_old: false,
            keep_recent: 3,
            convert_kbps: DEFAULT_CONVERT_KBPS,
            convert_only_when_closed: false,
            tray_icon: true,
            notify_errors: true,
            open_after_match: false,
            taskbar: true,
            autoplay: false,
            default_speed: 1.0,
            defeat_preroll: 4,
            seek_seconds: 5,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| {
                format!(
                    "{} を読めません。このファイルを消すと、初期設定に戻ります。\n{e}",
                    path.display()
                )
            }),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let config = Self::default();
                config.save(path)?;
                Ok(config)
            }
            Err(e) => Err(format!("{} を開けません: {e}", path.display())),
        }
    }

    /// 常駐側とプレイヤーの両方が読むので、書きかけを読ませないよう、別名で書いてから置き換える。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string(self).map_err(|e| format!("設定を変換できません: {e}"))?;
        let temp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
        std::fs::write(&temp, text)
            .and_then(|()| std::fs::rename(&temp, path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&temp);
                format!("{} に保存できません: {e}", path.display())
            })
    }

    /// 保存されている最新の設定を読み、`change` だけを加えて保存する。もう一方のプログラムの変更を消さない。
    pub fn update(path: &Path, change: impl FnOnce(&mut Self)) -> Result<Self, String> {
        let mut config = Self::load(path)?;
        change(&mut config);
        config.save(path)?;
        Ok(config)
    }

    /// 設定画面から受け取った値の範囲を確かめる。
    pub fn check(&self) -> Result<(), String> {
        fn within<T: PartialOrd + std::fmt::Display>(
            name: &str,
            value: T,
            min: T,
            max: T,
        ) -> Result<(), String> {
            if value < min || value > max {
                return Err(format!(
                    "{name}は {min}〜{max} で指定してください（今は {value}）"
                ));
            }
            Ok(())
        }
        if !self.output_dir.is_absolute() {
            return Err("保存先のフォルダーを選んでください".into());
        }
        within("マイクの音量", self.mic_volume, 0, 300)?;
        within("なめらかさ", self.fps, 24, 120)?;
        if self.max_height != 0 {
            within("録画の高さ", self.max_height, 480, 4320)?;
        }
        within("録画の画質", self.video_mbps, 2, 60)?;
        within("空き容量の下限", self.min_free_gb, 1, 10_000)?;
        within("そのまま残す試合の数", self.keep_recent, 0, 9_999)?;
        within("変換後の画質", self.convert_kbps, 500, 20_000)?;
        within("敗北の頭出し", self.defeat_preroll, 0, 60)?;
        within("左右キーの秒数", self.seek_seconds, 1, 120)?;
        if !SPEEDS.contains(&self.default_speed) {
            return Err(format!("再生速度 {} は選べません", self.default_speed));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tft-config-{name}-{}.toml", std::process::id()))
    }

    #[test]
    fn a_file_from_the_previous_version_gets_defaults_for_new_items() {
        let path = temp("old");
        std::fs::write(
            &path,
            "enabled = false\nconvert_old = true\nkeep_recent = 5\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert!(!config.enabled && config.convert_old && config.keep_recent == 5);
        assert!(config.tray_icon && config.taskbar && config.capture_cursor);
        assert_eq!(config.convert_kbps, 1300);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn update_keeps_what_the_other_program_saved() {
        let path = temp("update");
        Config::default().save(&path).unwrap();
        Config::update(&path, |c| c.keep_recent = 7).unwrap();
        let config = Config::update(&path, |c| c.microphone = true).unwrap();
        assert!(config.microphone && config.keep_recent == 7);
        assert_eq!(Config::load(&path).unwrap(), config);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn out_of_range_values_are_rejected() {
        let good = Config {
            output_dir: PathBuf::from(r"C:\Videos"),
            ..Config::default()
        };
        assert_eq!(good.check(), Ok(()));
        for bad in [
            Config {
                fps: 0,
                ..good.clone()
            },
            Config {
                video_mbps: 5000,
                ..good.clone()
            },
            Config {
                max_height: 10,
                ..good.clone()
            },
            Config {
                default_speed: 9.0,
                ..good.clone()
            },
            Config {
                output_dir: PathBuf::from("TFT"),
                ..good.clone()
            },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
    }
}
