//! 録画の一部を切り出したクリップ。録画フォルダーの中の「クリップ」に、どこでも再生できる H.264 で作る。
//!
//! - 元の録画は HEVC なので、写すだけでは共有先で再生できないことが多く、開始位置もずれる。必ず変換して作る。
//! - GPU を使うので、試合の録画中は作らない。作っている途中で録画が始まったら止める。
//! - 一時ファイルに作り、確認に通ったものだけに名前を付ける。

use crate::server::is_valid_name;
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;
use tft_recorder::frames::FrameReader;
use tft_recorder::signals::{ResidentState, resident_state};
use tft_recorder::{convert, thumb};
use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

const FOLDER: &str = "クリップ";
/// 一覧に出す画像の置き場所（`クリップ` の中）
const THUMBS: &str = ".thumbs";
/// 作りかけのファイル。1 本ずつしか作らないので、残っていれば次に作るときに上書きされる
const TEMP: &str = "making.tmp.mp4";
const MIN_SECONDS: f64 = 1.0;
const MAX_SECONDS: f64 = 600.0;
/// 「10 MB 以内」の上限と、画質が保てる長さの上限
const SMALL_BYTES: u64 = 10_000_000;
const SMALL_MAX_SECONDS: f64 = 100.0;
const SMALL_AUDIO_KBPS: f64 = 96.0;
const SMALL_MAX_KBPS: f64 = 6000.0;
/// 上限を超えたときに、ビットレートを下げて作り直す回数を含めた試行の数
const SMALL_ATTEMPTS: u32 = 3;
const RECORDING: &str = "試合の録画中は作れません。試合が終わってから作ってください";
const STOPPED_BY_MATCH: &str =
    "試合の録画が始まったので、クリップ作りを止めました。試合が終わってから作り直してください";
const CANCELLED: &str = "クリップ作りをやめました";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Quality {
    High,
    Small,
}

/// 変換の担当。NVIDIA の GPU が無い・使えないときは CPU で作る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoder {
    Nvidia,
    Cpu,
}

/// 試す順
const ENCODERS: [Encoder; 2] = [Encoder::Nvidia, Encoder::Cpu];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    name: String,
    start: f64,
    end: f64,
    quality: Quality,
}

impl Order {
    fn seconds(&self) -> f64 {
        self.end - self.start
    }

    fn check(&self) -> Result<(), String> {
        if !is_valid_name(&self.name) {
            return Err("録画の名前が正しくありません".into());
        }
        if !self.start.is_finite() || !self.end.is_finite() || self.start < 0.0 {
            return Err("クリップの範囲が正しくありません".into());
        }
        // 画面の値は小数なので、ちょうど上限の範囲が誤差で弾かれないようにする
        let seconds = self.seconds();
        if !(MIN_SECONDS - 0.01..=MAX_SECONDS + 0.01).contains(&seconds) {
            return Err(format!(
                "クリップの長さは {MIN_SECONDS:.0} 秒から {:.0} 分までです",
                MAX_SECONDS / 60.0
            ));
        }
        if self.quality == Quality::Small && seconds > SMALL_MAX_SECONDS + 0.01 {
            return Err(format!(
                "10 MB 以内にできるのは {SMALL_MAX_SECONDS:.0} 秒までです"
            ));
        }
        Ok(())
    }
}

/// 作っている 1 本の状態。
#[derive(Default)]
struct Making {
    progress: f64,
    child: Option<Child>,
    /// 途中で止めた理由
    stopped: Option<&'static str>,
}

impl Making {
    fn stop(&mut self, reason: &'static str) {
        self.stopped.get_or_insert(reason);
        if let Some(child) = &mut self.child {
            // すでに終わっていれば失敗するが、止まっていることに変わりはない
            let _ = child.kill();
        }
    }
}

#[derive(Clone, Default)]
pub struct Clips {
    making: Arc<Mutex<Option<Making>>>,
}

/// 作り終わるか失敗したら、次を作れるようにする。
struct Turn<'a>(&'a Clips);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

pub fn folder(dir: &Path) -> PathBuf {
    dir.join(FOLDER)
}

pub fn thumb_path(folder: &Path, name: &str) -> PathBuf {
    folder.join(THUMBS).join(format!("{name}.jpg"))
}

/// クリップの名前として受け付けるものだけを通す。エクスプローラーで名前を変えたものも扱う。
pub fn is_clip_name(name: &str) -> bool {
    !name.contains(['/', '\\', ':']) && name.ends_with(".mp4") && name != TEMP
}

fn clock(seconds: f64) -> String {
    let whole = seconds.round() as u64;
    format!("{:02}m{:02}s", whole / 60, whole % 60)
}

/// まだ使われていない名前。録画の名前に、範囲を付けたもの。
fn free_name(folder: &Path, order: &Order) -> String {
    let stem = order.name.trim_end_matches(".mp4");
    let base = format!("{stem} {}-{}", clock(order.start), clock(order.end));
    let mut name = format!("{base}.mp4");
    let mut number = 2;
    while folder.join(&name).exists() {
        name = format!("{base} ({number}).mp4");
        number += 1;
    }
    name
}

/// 「10 MB 以内」に収めるための映像のビットレート（kbps）。
fn small_kbps(seconds: f64) -> f64 {
    let total = SMALL_BYTES as f64 * 8.0 / 1000.0 * 0.94 / seconds;
    (total - SMALL_AUDIO_KBPS).min(SMALL_MAX_KBPS)
}

/// `small` は「10 MB 以内」で作るときの映像のビットレート。
fn ffmpeg_args(
    encoder: Encoder,
    order: &Order,
    source: &Path,
    small: Option<f64>,
    output: &Path,
) -> Vec<OsString> {
    let gpu = encoder == Encoder::Nvidia;
    let mut args: Vec<OsString> = Vec::new();
    let mut add = |items: &[&str]| args.extend(items.iter().map(OsString::from));
    add(&["-nostdin", "-loglevel", "error", "-y"]);
    add(&["-progress", "pipe:1", "-nostats"]);
    if gpu {
        add(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
    }
    add(&["-ss", &format!("{:.3}", order.start)]);
    add(&["-t", &format!("{:.3}", order.seconds()), "-i"]);
    args.push(source.into());
    let mut add = |items: &[&str]| args.extend(items.iter().map(OsString::from));
    add(&["-map", "0:v:0", "-map", "0:a:0?"]);
    if small.is_some() {
        // 出力側の -r で間引くと、絵が約 40 ミリ秒遅れる
        let scale = if gpu { "scale_cuda" } else { "scale" };
        add(&["-vf", &format!("fps=30,{scale}=w=-2:h='min(720,ih)'")]);
    }
    if gpu {
        add(&["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr"]);
    } else {
        add(&["-c:v", "libx264", "-preset", "veryfast"]);
        add(&["-pix_fmt", "yuv420p"]);
    }
    add(&["-profile:v", "high", "-g", "120"]);
    if let Some(kbps) = small {
        add(&["-b:v", &format!("{kbps:.0}k")]);
        add(&["-maxrate", &format!("{:.0}k", kbps * 1.5)]);
        add(&["-bufsize", &format!("{:.0}k", kbps * 2.0)]);
        if gpu {
            add(&["-multipass", "fullres"]);
        }
        // 読む側の長さだけだと、コマの間隔を揃えるときに終わりへ数コマ余分に付く
        add(&["-t", &format!("{:.3}", order.seconds())]);
        add(&["-c:a", "aac", "-b:a", &format!("{SMALL_AUDIO_KBPS:.0}k")]);
    } else {
        if gpu {
            add(&["-cq", "26", "-b:v", "0"]);
        } else {
            add(&["-crf", "21"]);
        }
        add(&["-maxrate", "40M"]);
        add(&["-bufsize", "80M"]);
        // 録画のコマの間隔は一定ではない。既定のままだと丸められて、コマが捨てられる
        add(&["-fps_mode", "passthrough", "-enc_time_base", "1:60000"]);
        add(&["-video_track_timescale", "60000"]);
        add(&["-c:a", "aac", "-b:a", "192k"]);
    }
    add(&["-movflags", "+faststart"]);
    args.push(output.into());
    args
}

impl Clips {
    fn lock(&self) -> MutexGuard<'_, Option<Making>> {
        self.making.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 作っている途中なら、進み具合（0〜1）。
    pub fn progress(&self) -> Option<f64> {
        self.lock().as_ref().map(|m| m.progress)
    }

    /// 作っているクリップがあれば止める。
    pub fn cancel(&self) {
        if let Some(making) = self.lock().as_mut() {
            making.stop(CANCELLED);
        }
    }

    /// クリップを作り、できたものを返す。終わるまで戻らない。
    pub fn make(&self, dir: &Path, body: &[u8]) -> Result<Value, String> {
        self.make_with(&ENCODERS, dir, body)
    }

    /// `encoders` を前から試し、最初に動いたもので作る。
    fn make_with(&self, encoders: &[Encoder], dir: &Path, body: &[u8]) -> Result<Value, String> {
        let order: Order =
            serde_json::from_slice(body).map_err(|e| format!("範囲を読み取れません: {e}"))?;
        order.check()?;
        if resident_state() == ResidentState::Recording {
            return Err(RECORDING.into());
        }
        let ffmpeg =
            convert::find_ffmpeg().ok_or("ffmpeg が見つからないため、クリップを作れません")?;
        let turn = {
            let mut making = self.lock();
            if making.is_some() {
                return Err("ほかのクリップを作っています。終わるまで待ってください".into());
            }
            *making = Some(Making::default());
            Turn(self)
        };
        let folder = folder(dir);
        std::fs::create_dir_all(folder.join(THUMBS))
            .map_err(|e| format!("{} を作れません: {e}", folder.display()))?;
        let temp = folder.join(TEMP);
        let source = dir.join(&order.name);
        let mut result = Err("クリップを作る方法がありません".to_owned());
        for &encoder in encoders {
            // 止められていたら、次のものも始める前に同じ理由で断られる
            result = self.build(encoder, &ffmpeg, &order, &source, &folder, &temp);
            if result.is_ok() {
                break;
            }
        }
        if result.is_err() {
            // 作り始める前に失敗していれば、もともと無い
            let _ = std::fs::remove_file(&temp);
        }
        drop(turn);
        result
    }

    fn build(
        &self,
        encoder: Encoder,
        ffmpeg: &Path,
        order: &Order,
        source: &Path,
        folder: &Path,
        temp: &Path,
    ) -> Result<Value, String> {
        let size = || {
            std::fs::metadata(temp)
                .map(|m| m.len())
                .map_err(|e| format!("できたクリップを確かめられません: {e}"))
        };
        match order.quality {
            Quality::High => {
                self.encode(
                    ffmpeg,
                    &ffmpeg_args(encoder, order, source, None, temp),
                    order,
                )?;
            }
            Quality::Small => {
                let mut kbps = small_kbps(order.seconds());
                for attempt in 1.. {
                    let args = ffmpeg_args(encoder, order, source, Some(kbps), temp);
                    self.encode(ffmpeg, &args, order)?;
                    let made = size()?;
                    if made <= SMALL_BYTES {
                        break;
                    }
                    if attempt == SMALL_ATTEMPTS {
                        return Err("10 MB 以内に収まりませんでした。範囲を短くしてください".into());
                    }
                    kbps *= SMALL_BYTES as f64 / made as f64 * 0.92;
                }
            }
        }
        convert::verify(temp, order.seconds(), false)?;
        let name = free_name(folder, order);
        // 画像が無くても一覧と再生には困らないので、作れなくてもクリップは残す
        let thumbnail = FrameReader::open(temp)
            .and_then(|reader| reader.frame_at(reader.duration() / 2.0))
            .and_then(|frame| thumb::write_jpeg(&frame, &thumb_path(folder, &name)));
        if let Err(e) = thumbnail {
            eprintln!("{name}: {e}");
        }
        let bytes = size()?;
        std::fs::rename(temp, folder.join(&name))
            .map_err(|e| format!("クリップを保存できません: {e}"))?;
        Ok(json!({ "name": name, "size": bytes }))
    }

    /// ffmpeg を 1 回動かす。進み具合を記録し、止められたらその理由を返す。
    fn encode(&self, ffmpeg: &Path, args: &[OsString], order: &Order) -> Result<(), String> {
        let (stdout, stderr) = {
            let mut state = self.lock();
            let making = state.as_mut().ok_or(CANCELLED)?;
            if let Some(reason) = making.stopped {
                return Err(reason.into());
            }
            let mut child = Command::new(ffmpeg)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW.0 | BELOW_NORMAL_PRIORITY_CLASS.0)
                .spawn()
                .map_err(|e| format!("ffmpeg を起動できません: {e}"))?;
            let pipes = (child.stdout.take(), child.stderr.take());
            making.child = Some(child);
            making.progress = 0.0;
            pipes
        };
        let (Some(stdout), Some(mut stderr)) = (stdout, stderr) else {
            self.cancel();
            return Err("ffmpeg の出力を受け取れません".into());
        };
        let errors = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let recording = resident_state() == ResidentState::Recording;
            if let Some(making) = self.lock().as_mut() {
                if recording {
                    making.stop(STOPPED_BY_MATCH);
                }
                if let Some(done) = line
                    .strip_prefix("out_time_us=")
                    .and_then(|t| t.parse::<f64>().ok())
                {
                    making.progress = (done / 1e6 / order.seconds()).clamp(0.0, 1.0);
                }
            }
        }
        // 出力が閉じたあとなので、待つのは終了処理のあいだだけ
        let (child, stopped) = {
            let mut state = self.lock();
            let making = state.as_mut().ok_or(CANCELLED)?;
            (making.child.take(), making.stopped)
        };
        let status = child
            .ok_or("ffmpeg の状態が分かりません")?
            .wait()
            .map_err(|e| format!("ffmpeg の状態を取得できません: {e}"))?;
        if let Some(reason) = stopped {
            return Err(reason.into());
        }
        if status.success() {
            return Ok(());
        }
        let errors = errors.join().unwrap_or_default();
        let reason = errors.lines().next().unwrap_or("理由は不明です");
        Err(format!("クリップを作れませんでした: {reason}"))
    }
}

/// 新しい順。フォルダーがまだ無ければ空。
pub fn list(dir: &Path) -> Result<Value, String> {
    let folder = folder(dir);
    if !folder.is_dir() {
        return Ok(json!([]));
    }
    let read = std::fs::read_dir(&folder)
        .map_err(|e| format!("{} を読めません: {e}", folder.display()))?;
    let mut found: Vec<(u64, Value)> = read
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let data = entry.metadata().ok()?;
            if !is_clip_name(&name) || !data.is_file() {
                return None;
            }
            let modified = data.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            let thumb = thumb_path(&folder, &name).is_file();
            let value = json!({ "name": name, "size": data.len(), "thumb": thumb });
            Some((modified.as_millis() as u64, value))
        })
        .collect();
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    Ok(found.into_iter().map(|(_, value)| value).collect())
}

pub fn read_thumb(dir: &Path, name: &str) -> std::io::Result<Vec<u8>> {
    std::fs::read(thumb_path(&folder(dir), name))
}

/// `CF_HDROP` の中身。ヘッダー（DROPFILES）のあとに、パスを UTF-16 で並べ、空の文字列で終える。
fn drop_files(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    const HEADER: u32 = 20;
    let mut bytes = Vec::new();
    // 文字の始まる位置、落とした座標 x・y、座標の種類、UTF-16 かどうか
    for value in [HEADER, 0, 0, 0, 1] {
        bytes.extend(value.to_le_bytes());
    }
    for unit in path.as_os_str().encode_wide().chain([0, 0]) {
        bytes.extend(unit.to_le_bytes());
    }
    bytes
}

/// クリップのファイルをクリップボードに入れる。
pub fn copy(dir: &Path, name: &str) -> Result<(), String> {
    let path = folder(dir).join(name);
    if !is_clip_name(name) || !path.is_file() {
        return Err("クリップが見つかりません".into());
    }
    copy_file(&path)
}

/// ファイルをクリップボードに入れる。チャットなどに Ctrl+V で貼り付けられる。
pub fn copy_file(path: &Path) -> Result<(), String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_HDROP;

    let bytes = drop_files(path);
    let put = || unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let target = GlobalLock(memory).cast::<u8>();
        if target.is_null() {
            return Err(windows::core::Error::from_win32());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
        // 戻り値は「まだ固定されているか」で、0 でも失敗ではない
        let _ = GlobalUnlock(memory);
        let given = OpenClipboard(None).and_then(|()| {
            let result = EmptyClipboard()
                .and_then(|()| SetClipboardData(CF_HDROP.0.into(), Some(HANDLE(memory.0))));
            let _ = CloseClipboard();
            result
        });
        if given.is_err() {
            // 渡せなかったメモリは自分で片付ける。渡せたものは Windows が持つ
            let _ = GlobalFree(Some(memory));
        }
        given.map(drop)
    };
    put().map_err(|e| format!("クリップボードに入れられません: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tft_recorder::library::is_recording;

    fn order(start: f64, end: f64, quality: Quality) -> Order {
        Order {
            name: "TFT 2026-12-29 07-11-18.mp4".into(),
            start,
            end,
            quality,
        }
    }

    #[test]
    fn the_cpu_path_never_asks_for_an_nvidia_gpu() {
        for small in [None, Some(1000.0)] {
            let clip = order(0.0, 10.0, Quality::High);
            let args = ffmpeg_args(
                Encoder::Cpu,
                &clip,
                Path::new("a.mp4"),
                small,
                Path::new("b.mp4"),
            );
            for word in ["cuda", "nvenc", "-cq", "multipass"] {
                assert!(args.iter().all(|a| !a.to_string_lossy().contains(word)));
            }
        }
    }

    #[test]
    fn ranges_outside_the_limits_are_refused() {
        assert!(order(10.0, 40.0, Quality::High).check().is_ok());
        assert!(order(0.1, 600.1, Quality::High).check().is_ok());
        assert!(order(10.0, 10.5, Quality::High).check().is_err());
        assert!(order(40.0, 10.0, Quality::High).check().is_err());
        assert!(order(0.0, 601.0, Quality::High).check().is_err());
        assert!(order(-1.0, 10.0, Quality::High).check().is_err());
        assert!(order(f64::NAN, 10.0, Quality::High).check().is_err());
        assert!(order(0.0, 100.0, Quality::Small).check().is_ok());
        assert!(order(0.0, 101.0, Quality::Small).check().is_err());
        let mut outside = order(0.0, 10.0, Quality::High);
        outside.name = "..\\TFT 2026-12-29 07-11-18.mp4".into();
        assert!(outside.check().is_err());
    }

    #[test]
    fn clips_are_named_by_range_and_never_overwrite_or_look_like_recordings() {
        let dir = std::env::temp_dir().join(format!("tft-clips-{}", std::process::id()));
        let folder = folder(&dir);
        std::fs::create_dir_all(&folder).unwrap();
        let order = order(754.0, 3784.4, Quality::High);
        let first = free_name(&folder, &order);
        assert_eq!(first, "TFT 2026-12-29 07-11-18 12m34s-63m04s.mp4");
        assert!(is_clip_name(&first) && !is_recording(&first));
        std::fs::write(folder.join(&first), b"x").unwrap();
        assert_eq!(
            free_name(&folder, &order),
            "TFT 2026-12-29 07-11-18 12m34s-63m04s (2).mp4"
        );
        std::fs::write(folder.join(TEMP), b"x").unwrap();
        std::fs::write(folder.join("memo.txt"), b"x").unwrap();
        let listed = list(&dir).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["name"], first);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_names_inside_the_folder_are_accepted() {
        assert!(is_clip_name("名場面.mp4"));
        for name in ["../a.mp4", "..\\a.mp4", "C:a.mp4", "a.txt", TEMP] {
            assert!(!is_clip_name(name), "{name}");
        }
    }

    #[test]
    fn clipboard_data_ends_with_two_nulls() {
        let bytes = drop_files(Path::new("C:\\あ.mp4"));
        assert_eq!(bytes[..4], 20u32.to_le_bytes());
        assert_eq!(bytes[16..20], 1u32.to_le_bytes());
        assert_eq!(
            bytes.len(),
            20 + ("C:\\あ.mp4".encode_utf16().count() + 2) * 2
        );
        assert_eq!(bytes[bytes.len() - 4..], [0; 4]);
    }

    /// 実物の ffmpeg と GPU を使う。`TFT_TEST_VIDEO` に録画（写しでよい）を指定する。
    /// できたクリップの最初と最後のコマが、元の録画の同じ時刻のコマと同じ絵であることを確かめる。
    #[test]
    #[ignore = "GPU と実際の録画が必要"]
    fn a_real_clip_matches_the_source() {
        let source = PathBuf::from(std::env::var_os("TFT_TEST_VIDEO").unwrap());
        let dir = source.parent().unwrap();
        let start: f64 = std::env::var("TFT_TEST_START").unwrap().parse().unwrap();
        let encoders: &[Encoder] = match std::env::var("TFT_TEST_CPU") {
            Ok(_) => &[Encoder::Cpu],
            Err(_) => &ENCODERS,
        };
        tft_recorder::frames::init().unwrap();
        let original = FrameReader::open(&source).unwrap();
        for (quality, seconds) in [("high", 12.0), ("small", 30.0), ("small", 100.0)] {
            let body = json!({
                "name": source.file_name().unwrap().to_str().unwrap(),
                "start": start, "end": start + seconds, "quality": quality,
            });
            let begun = std::time::Instant::now();
            let made = Clips::default()
                .make_with(encoders, dir, body.to_string().as_bytes())
                .unwrap();
            let took = begun.elapsed().as_secs_f64();
            let name = made["name"].as_str().unwrap();
            let clip = FrameReader::open(&folder(dir).join(name)).unwrap();
            assert!(clip.has_audio());
            assert!((clip.duration() - seconds).abs() < 0.1);
            assert!(quality == "high" || made["size"].as_u64().unwrap() <= SMALL_BYTES);
            let gray = |frame: &tft_recorder::frames::Frame| -> Vec<f64> {
                // 大きさが違っても比べられるよう、160x90 の升目ごとの平均にする
                let mut cells = vec![(0.0, 0.0); 160 * 90];
                for (i, pixel) in frame.bgra.as_chunks::<4>().0.iter().enumerate() {
                    let (x, y) = (i % frame.width, i / frame.width);
                    let cell = &mut cells[y * 90 / frame.height * 160 + x * 160 / frame.width];
                    cell.0 += pixel[..3].iter().map(|&b| f64::from(b)).sum::<f64>() / 3.0;
                    cell.1 += 1.0;
                }
                cells.iter().map(|(sum, count)| sum / count).collect()
            };
            for at in [0.0, seconds / 2.0, seconds - 0.2] {
                let shown = gray(&clip.frame_at(at).unwrap());
                let differs = |shift: f64| {
                    let frame = gray(&original.frame_at(start + at + shift).unwrap());
                    let sum: f64 = frame.iter().zip(&shown).map(|(a, b)| (a - b).abs()).sum();
                    sum / shown.len() as f64
                };
                println!(
                    "{quality} {seconds}秒 {at:.1}: 差 {:.2}（0.5秒ずらすと {:.2} / {:.2}） {} バイト、{took:.1} 秒で作成",
                    differs(0.0),
                    differs(-0.5),
                    differs(0.5),
                    made["size"]
                );
                assert!(differs(0.0) < 5.0);
            }
            assert!(thumb_path(&folder(dir), name).is_file());
        }
        assert!(!folder(dir).join(TEMP).exists());
    }
}
