//! WebView に返す内容。ページ・一覧と目印の JSON・動画（Range 応答）・サムネイル。外部とは通信しない。

use crate::clips::{self, Clips};
use crate::jobs::Jobs;
use crate::settings::{self, Settings};
use crate::shots;
use crate::trash;
use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use tft_recorder::config::Config;
use tft_recorder::library::{self, Analysis, Entry, is_recording};
use tft_recorder::marks::{self, Loaded, Outcome, Status, thumb_path};
use wry::http::{Method, Request, Response, StatusCode, header};

const PAGE: &str = include_str!("ui.html");
/// 通常の配置で数字と見出しに使うドット文字（DotGothic16、SIL OFL 1.1。必要な文字だけに絞ってある）
const DOT_FONT: &[u8] = include_bytes!("dot.woff2");
/// 大きい配置で使うドット文字（Ark Pixel Font 12px、SIL OFL 1.1。0 は斜線なしに差し替え済み）
const ARK_FONT: &[u8] = include_bytes!("ark.woff2");
/// 1 回の応答で返す動画の最大バイト数。3GB の動画を丸ごとメモリに載せない
const CHUNK: u64 = 8 * 1024 * 1024;

pub type Reply = Response<Vec<u8>>;

/// 設定が保存されたときに呼ぶ処理
pub type OnSaved = Arc<dyn Fn(&Config) + Send + Sync>;

#[derive(Clone)]
pub struct Server {
    /// 録画のフォルダー。設定画面で変わる
    dir: Arc<RwLock<PathBuf>>,
    pub jobs: Jobs,
    pub clips: Clips,
    settings: Settings,
    on_saved: OnSaved,
    /// Windows の確認画面の親にするウィンドウ
    pub window: Arc<OnceLock<isize>>,
}

fn reply(status: StatusCode, content_type: &str, body: Vec<u8>) -> Reply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap_or_default()
}

fn json_reply(value: &Value) -> Reply {
    reply(
        StatusCode::OK,
        "application/json; charset=utf-8",
        value.to_string().into_bytes(),
    )
}

fn error_reply(status: StatusCode, message: &str) -> Reply {
    reply(
        status,
        "text/plain; charset=utf-8",
        message.as_bytes().to_vec(),
    )
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 録画ファイルの名前として受け付けるものだけを通す（フォルダーの外を指させない）。
pub fn is_valid_name(name: &str) -> bool {
    !name.contains(['/', '\\']) && is_recording(name)
}

fn recording_name(encoded: &str) -> Option<String> {
    percent_decode(encoded).filter(|name| is_valid_name(name))
}

fn clip_name(encoded: &str) -> Option<String> {
    percent_decode(encoded).filter(|name| clips::is_clip_name(name))
}

fn entry_json(entry: &Entry) -> Value {
    let (analysis, note, seconds, rank, defeats, unknown, conversion) = match &entry.analysis {
        Analysis::Recording => ("recording", None, 0.0, None, 0, 0, Value::Null),
        Analysis::Missing => ("missing", None, 0.0, None, 0, 0, Value::Null),
        Analysis::Broken(message) => (
            "broken",
            Some(message.clone()),
            0.0,
            None,
            0,
            0,
            Value::Null,
        ),
        Analysis::Done(m) => {
            let unknown = m
                .rounds
                .iter()
                .filter(|r| r.outcome == Some(Outcome::Unknown))
                .count();
            (
                if m.status == Status::Done {
                    "done"
                } else {
                    "failed"
                },
                m.note.clone(),
                m.video_seconds,
                m.rank,
                m.defeats(),
                unknown,
                json!({
                    "quality": m.conversion.quality,
                    "skip": m.conversion.skip,
                    "message": m.conversion.message,
                    "converting": m.conversion.started.is_some(),
                }),
            )
        }
    };
    let conversion = if conversion.is_null() {
        json!({ "quality": "original", "skip": false, "message": null, "converting": false })
    } else {
        conversion
    };
    json!({
        "name": entry.name,
        "started": entry.name.trim_start_matches("TFT ").trim_end_matches(".mp4").replacen('-', "/", 2).replacen('-', ":", 2),
        "size": entry.size,
        "analysis": analysis,
        "note": note,
        "seconds": seconds,
        "rank": rank,
        "defeats": defeats,
        "unknown": unknown,
        "unmarked": matches!(&entry.analysis, Analysis::Done(m) if m.status == Status::Done && m.rounds.is_empty()),
        "thumb": entry.has_thumb,
        "conversion": conversion,
    })
}

impl Server {
    pub fn new(dir: PathBuf, settings: Settings, on_saved: OnSaved) -> Self {
        Self {
            dir: Arc::new(RwLock::new(dir)),
            jobs: Jobs::default(),
            clips: Clips::default(),
            settings,
            on_saved,
            window: Arc::default(),
        }
    }

    pub fn dir(&self) -> PathBuf {
        self.dir
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn save_settings(&self, body: &[u8]) -> Result<Value, String> {
        let config = self.settings.save(body)?;
        *self.dir.write().unwrap_or_else(PoisonError::into_inner) = config.output_dir.clone();
        (self.on_saved)(&config);
        self.settings.read()
    }

    fn owner(&self) -> isize {
        self.window.get().copied().unwrap_or(0)
    }

    fn pick_folder(&self) -> Result<Value, String> {
        settings::pick_folder(self.owner(), &self.dir()).map(|path| json!({ "path": path }))
    }

    /// 本文の `name` のクリップをクリップボードに入れる。
    fn copy_clip(&self, body: &[u8]) -> Result<(), String> {
        let name: String = serde_json::from_slice(body)
            .map_err(|e| format!("クリップの名前を読み取れません: {e}"))?;
        clips::copy(&self.dir(), &name)
    }

    /// 画面からの要求。失敗は 400 と、そのまま画面に出せる日本語で返す。
    fn action(&self, path: &str, body: &[u8]) -> Reply {
        let done = |()| Value::Null;
        let result = match path {
            "/api/settings" => self.save_settings(body),
            "/api/pick-folder" => self.pick_folder(),
            "/api/resident/start" => self.settings.start_resident().map(done),
            "/api/resident/quit" => tft_recorder::signals::request_quit().map(done),
            "/api/delete" => trash::delete(self.owner(), &self.dir(), body),
            "/api/clip" => self.clips.make(&self.dir(), body),
            "/api/clip/cancel" => {
                self.clips.cancel();
                Ok(Value::Null)
            }
            "/api/clip/copy" => self.copy_clip(body).map(done),
            "/api/log" => self.settings.open_log().map(done),
            _ => match path.strip_prefix("/api/shot/").and_then(percent_decode) {
                Some(target) => shots::save(&self.dir(), &target, body),
                None => return error_reply(StatusCode::NOT_FOUND, "見つかりません"),
            },
        };
        match result {
            Ok(value) => json_reply(&value),
            Err(e) => error_reply(StatusCode::BAD_REQUEST, &e),
        }
    }

    pub fn handle(&self, request: &Request<Vec<u8>>) -> Reply {
        let path = request.uri().path();
        if request.method() == Method::POST {
            return self.action(path, request.body());
        }
        match path {
            "/" => reply(
                StatusCode::OK,
                "text/html; charset=utf-8",
                PAGE.as_bytes().to_vec(),
            ),
            "/font/dot.woff2" => reply(StatusCode::OK, "font/woff2", DOT_FONT.to_vec()),
            "/font/ark.woff2" => reply(StatusCode::OK, "font/woff2", ARK_FONT.to_vec()),
            "/api/list" => self.list(),
            "/api/settings" => match self.settings.read() {
                Ok(value) => json_reply(&value),
                Err(e) => error_reply(StatusCode::INTERNAL_SERVER_ERROR, &e),
            },
            "/api/resident" => json_reply(&json!(settings::resident())),
            "/api/clip" => json_reply(&json!(self.clips.progress())),
            "/api/clips" => match clips::list(&self.dir()) {
                Ok(value) => json_reply(&value),
                Err(e) => error_reply(StatusCode::INTERNAL_SERVER_ERROR, &e),
            },
            "/api/jobs" => json_reply(&self.jobs.snapshot()),
            _ => {
                if let Some(name) = path.strip_prefix("/api/marks/") {
                    return self.marks(name);
                }
                if let Some(name) = path.strip_prefix("/video/") {
                    return self.video(name, request);
                }
                if let Some(name) = path.strip_prefix("/thumb/") {
                    return self.thumb(name);
                }
                if let Some(name) = path.strip_prefix("/clip/") {
                    return self.clip(name, request);
                }
                if let Some(name) = path.strip_prefix("/clip-thumb/") {
                    return self.clip_thumb(name);
                }
                error_reply(StatusCode::NOT_FOUND, "見つかりません")
            }
        }
    }

    fn list(&self) -> Reply {
        let dir = self.dir();
        match library::list(&dir) {
            Ok(entries) => json_reply(&json!({
                "folder": dir.display().to_string(),
                "entries": entries.iter().map(entry_json).collect::<Vec<_>>(),
            })),
            Err(e) => error_reply(StatusCode::INTERNAL_SERVER_ERROR, &e),
        }
    }

    fn marks(&self, encoded: &str) -> Reply {
        let Some(name) = recording_name(encoded) else {
            return error_reply(StatusCode::BAD_REQUEST, "録画の名前が正しくありません");
        };
        let value = match marks::load(&self.dir().join(name)) {
            Loaded::Missing => json!({ "state": "missing" }),
            Loaded::Broken(message) => json!({ "state": "broken", "message": message }),
            Loaded::Ok(m) if m.status == Status::Failed => {
                json!({ "state": "failed", "message": m.note })
            }
            Loaded::Ok(m) => json!({ "state": "done", "marks": m }),
        };
        json_reply(&value)
    }

    fn thumb(&self, encoded: &str) -> Reply {
        let Some(name) = recording_name(encoded) else {
            return error_reply(StatusCode::BAD_REQUEST, "録画の名前が正しくありません");
        };
        match std::fs::read(thumb_path(&self.dir().join(name))) {
            Ok(bytes) => reply(StatusCode::OK, "image/jpeg", bytes),
            Err(_) => error_reply(StatusCode::NOT_FOUND, "サムネイルがありません"),
        }
    }

    fn video(&self, encoded: &str, request: &Request<Vec<u8>>) -> Reply {
        let Some(name) = recording_name(encoded) else {
            return error_reply(StatusCode::BAD_REQUEST, "録画の名前が正しくありません");
        };
        video_reply(&self.dir().join(name), request)
    }

    fn clip(&self, encoded: &str, request: &Request<Vec<u8>>) -> Reply {
        let Some(name) = clip_name(encoded) else {
            return error_reply(StatusCode::BAD_REQUEST, "クリップの名前が正しくありません");
        };
        video_reply(&clips::folder(&self.dir()).join(name), request)
    }

    fn clip_thumb(&self, encoded: &str) -> Reply {
        let Some(name) = clip_name(encoded) else {
            return error_reply(StatusCode::BAD_REQUEST, "クリップの名前が正しくありません");
        };
        match clips::read_thumb(&self.dir(), &name) {
            Ok(bytes) => reply(StatusCode::OK, "image/jpeg", bytes),
            Err(_) => error_reply(StatusCode::NOT_FOUND, "サムネイルがありません"),
        }
    }
}

fn video_reply(path: &Path, request: &Request<Vec<u8>>) -> Reply {
    let range = request
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());
    match read_range(path, range) {
        Ok(reply) => reply,
        Err(e) => error_reply(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// `bytes=N-M` を (先頭, 末尾) にする。複数範囲や接尾辞指定（`bytes=-N`）は先頭からの範囲に読み替えない。
fn parse_range(header: &str, len: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        len.checked_sub(1)?
    } else {
        end.parse().ok()?
    };
    (start <= end && start < len).then(|| (start, end.min(len - 1)))
}

fn read_range(path: &Path, range: Option<&str>) -> Result<Reply, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("{} を開けません: {e}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|e| format!("大きさを取得できません: {e}"))?
        .len();
    let (start, end) = match range {
        Some(header) => match parse_range(header, len) {
            Some((start, end)) => (start, end.min(start + CHUNK - 1)),
            None => {
                return Ok(Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                    .body(Vec::new())
                    .unwrap_or_default());
            }
        },
        None => (0, len.saturating_sub(1).min(CHUNK - 1)),
    };
    let mut body = vec![0u8; (end + 1 - start) as usize];
    file.seek(SeekFrom::Start(start))
        .and_then(|_| file.read_exact(&mut body))
        .map_err(|e| format!("{} を読めません: {e}", path.display()))?;
    Ok(Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
        .body(body)
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_recording_names_are_accepted() {
        assert_eq!(
            recording_name("TFT%202026-12-29%2007-11-18.mp4").as_deref(),
            Some("TFT 2026-12-29 07-11-18.mp4")
        );
        assert_eq!(recording_name("..%2F..%2Fsecret.mp4"), None);
        assert_eq!(
            recording_name("TFT%202026-12-29%2007-11-18.mp4%5C..%5Cx"),
            None
        );
        assert_eq!(recording_name("config.toml"), None);
        assert_eq!(recording_name("%zz"), None);
    }

    #[test]
    fn dot_fonts_are_embedded_as_woff2_and_every_page_icon_is_defined() {
        assert_eq!(&DOT_FONT[..4], b"wOF2");
        assert_eq!(&ARK_FONT[..4], b"wOF2");
        // ui.html で名前を指定しているアイコン（data-icon と iconSvg/iconEl/sideRow の第1引数）が ICONS にあること
        let defined: Vec<&str> = PAGE
            .split("const ICONS = {")
            .nth(1)
            .and_then(|rest| rest.split("/* ICONS-END */").next())
            .unwrap()
            .lines()
            .filter_map(|l| {
                l.strip_prefix("  ")?
                    .split_once(": { tone:")
                    .map(|(n, _)| n)
            })
            .collect();
        assert!(defined.len() >= 16, "{defined:?}");
        for part in PAGE.split("data-icon=\"").skip(1) {
            let name = part.split('"').next().unwrap();
            assert!(defined.contains(&name), "未定義のアイコン: {name}");
        }
        for call in [
            "iconEl(\"",
            "iconSvg(\"",
            "sideRow(\"",
            "heading(\"",
            "scoreItem(\"",
        ] {
            for part in PAGE.split(call).skip(1) {
                let name = part.split('"').next().unwrap();
                assert!(defined.contains(&name), "未定義のアイコン: {name}");
            }
        }
    }

    #[test]
    fn range_header_is_clamped_to_the_file() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 19)));
        assert_eq!(parse_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=-5", 100), None);
        assert_eq!(parse_range("bytes=5-1", 100), None);
    }

    #[test]
    fn range_reads_only_the_requested_bytes() {
        let path = std::env::temp_dir().join(format!("tft-range-{}.bin", std::process::id()));
        std::fs::write(&path, (0..=255u8).collect::<Vec<_>>()).unwrap();
        let response = read_range(&path, Some("bytes=250-")).unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.body(), &vec![250, 251, 252, 253, 254, 255]);
        assert_eq!(
            response.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 250-255/256"
        );
        let bad = read_range(&path, Some("bytes=300-")).unwrap();
        assert_eq!(bad.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        std::fs::remove_file(&path).unwrap();
    }
}
