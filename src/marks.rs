//! 録画に付ける目印。動画と同名の `.json` に保存する。位置はすべて動画内の秒。
//! コーデックやファイルサイズには依存しない（変換後の動画にもそのまま使える）。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Defeat,
    NotDefeat,
    /// 決められなかった。推測はしない
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Round {
    pub label: String,
    pub stage: u32,
    pub index: u32,
    /// ドラフトラウンド（戦闘の無いラウンド）
    pub draft: bool,
    pub start: f64,
    /// 準備の終わり＝戦闘の始まり
    pub combat_start: Option<f64>,
    pub end: f64,
    /// 戦闘の結果。Draft には無い
    pub outcome: Option<Outcome>,
    /// この戦闘で脱落して試合が終わった。
    /// 古い `.json` には無いので省略時は false
    #[serde(default)]
    pub eliminated: bool,
}

/// オーグメントを選ぶ時間帯（その準備フェーズ全体）。選んだ内容はログに無いので持たない。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Augment {
    pub round: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    /// 録画したままの画質
    #[default]
    Original,
    Converted,
    Failed,
}

/// 古い録画を小さくする変換の状態。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Conversion {
    pub quality: Quality,
    /// 変換しない印（利用者が付ける）
    pub skip: bool,
    /// 失敗の理由、または変換を始めない理由
    pub message: Option<String>,
    /// 変換中は、変換を始めた時刻（UNIX 秒）。変換していなければ None
    pub started: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Marks {
    pub version: u32,
    pub status: Status,
    /// 失敗の理由、または解析が完了したうえでの注意
    pub note: Option<String>,
    pub video_seconds: f64,
    pub rounds: Vec<Round>,
    pub augments: Vec<Augment>,
    /// 最終順位。確かな根拠があるときだけ入る
    pub rank: Option<u32>,
    pub conversion: Conversion,
}

impl Default for Marks {
    fn default() -> Self {
        Self {
            version: VERSION,
            status: Status::Failed,
            note: None,
            video_seconds: 0.0,
            rounds: Vec::new(),
            augments: Vec::new(),
            rank: None,
            conversion: Conversion::default(),
        }
    }
}

impl Marks {
    pub fn defeats(&self) -> usize {
        self.rounds
            .iter()
            .filter(|r| r.outcome == Some(Outcome::Defeat))
            .count()
    }

    pub fn failed(video_seconds: f64, note: String) -> Self {
        Self {
            video_seconds,
            note: Some(note),
            ..Self::default()
        }
    }
}

pub fn marks_path(video: &Path) -> PathBuf {
    video.with_extension("json")
}

pub fn thumb_path(video: &Path) -> PathBuf {
    video.with_extension("jpg")
}

#[derive(Debug)]
pub enum Loaded {
    Missing,
    Broken(String),
    Ok(Box<Marks>),
}

pub fn load(video: &Path) -> Loaded {
    let path = marks_path(video);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Loaded::Missing,
        Err(e) => return Loaded::Broken(format!("{} を読めません: {e}", path.display())),
    };
    match serde_json::from_str::<Marks>(&text) {
        Ok(marks) if marks.version == VERSION => Loaded::Ok(Box::new(marks)),
        Ok(marks) => Loaded::Broken(format!("目印の版 {} には未対応です", marks.version)),
        Err(e) => Loaded::Broken(format!("{} が壊れています: {e}", path.display())),
    }
}

/// 一時ファイルへ書いてから置き換える。書き込み中の電源断で目印が半端に残らないようにする。
pub fn save(video: &Path, marks: &Marks) -> Result<(), String> {
    let path = marks_path(video);
    let text =
        serde_json::to_string_pretty(marks).map_err(|e| format!("目印を変換できません: {e}"))?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, text).map_err(|e| format!("{} に書けません: {e}", temp.display()))?;
    std::fs::rename(&temp, &path)
        .map_err(|e| format!("{} を置き換えられません: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Marks {
        Marks {
            status: Status::Done,
            video_seconds: 100.5,
            rounds: vec![Round {
                label: "3-5".into(),
                stage: 3,
                index: 5,
                draft: false,
                start: 1.0,
                combat_start: Some(20.0),
                end: 40.0,
                outcome: Some(Outcome::Defeat),
                eliminated: false,
            }],
            ..Marks::default()
        }
    }

    #[test]
    fn round_trips_through_a_file() {
        let dir = std::env::temp_dir().join(format!("tft-marks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("TFT 2026-12-29 07-11-18.mp4");
        assert!(matches!(load(&video), Loaded::Missing));
        save(&video, &sample()).unwrap();
        let Loaded::Ok(marks) = load(&video) else {
            panic!("読めるはず");
        };
        assert_eq!(*marks, sample());
        assert_eq!(marks.defeats(), 1);
        std::fs::write(marks_path(&video), "{ broken").unwrap();
        assert!(matches!(load(&video), Loaded::Broken(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn marks_written_before_elimination_existed_still_load() {
        let json = serde_json::to_string(&sample())
            .unwrap()
            .replace(r#","eliminated":false"#, "");
        assert!(!json.contains("eliminated"));
        let marks: Marks = serde_json::from_str(&json).unwrap();
        assert!(!marks.rounds[0].eliminated);
    }

    #[test]
    fn unknown_future_version_is_not_misread() {
        let dir = std::env::temp_dir().join(format!("tft-marks-v-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("a.mp4");
        std::fs::write(marks_path(&video), r#"{"version": 99}"#).unwrap();
        assert!(matches!(load(&video), Loaded::Broken(m) if m.contains("99")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
