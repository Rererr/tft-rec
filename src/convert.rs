//! 古い録画を、ffmpeg（この PC のもの）で小さい HEVC に変換する。常駐側から 1 秒ごとに `tick` で進める。
//!
//! - 映像を約 1 分ずつに区切って変換し、最後につなぐ。音声は区切らず、つなぐときに元から写す。
//! - 試合中は動かさない。変換中に試合が始まったら、自分が起動した ffmpeg だけを止める。
//!   済んだ区切りは録画の隣の `.parts` フォルダーに残し、次はその続きから変換する。
//! - 録画全体を読む処理（十数秒かかる）は別スレッドで行い、試合の検知を待たせない。
//! - つないだ一時ファイルが確認に通ったときだけ、元の名前へ置き換える。
//! - 確認に通らなければ元を残し、失敗として記録して自動では繰り返さない。
//!   ffmpeg の異常終了のように一時的でありうる失敗は、区切りを残して間隔を空けて試し直す。

use crate::config::DEFAULT_CONVERT_KBPS;
use crate::disk::free_bytes;
use crate::frames::{self, FrameReader};
use crate::library::{self, Analysis, Entry};
use crate::marks::{self, Conversion, Loaded, Quality, Status};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
/// 変換後の長さが元とこれ以上ずれたら失敗とする（秒）
const MAX_DURATION_DIFF: f64 = 0.5;
/// 変換後の末尾の確認は、終わりのこれだけ手前を復号する（秒）
const TAIL_CHECK: f64 = 1.0;
/// 他のプロセス（プレイヤー）が開いていて置き換えられなかった録画を、次に試すまでの間隔
const BUSY_RETRY: Duration = Duration::from_secs(60);
/// 一時的でありうる失敗のあと、同じ録画を次に試すまでの間隔と、長く休ませるまでの回数
const FAILURE_RETRY: Duration = Duration::from_secs(300);
const MAX_FAILURES: u32 = 3;
/// 続けて `MAX_FAILURES` 回失敗した録画を、次に試すまでの間隔
const LONG_REST: Duration = Duration::from_secs(6 * 3600);
const OTHER_HEADER: &str = "映像の形式が前の区切りと違います";
/// 変換するものが無いとき、録画フォルダーを調べ直す間隔
const IDLE_POLL: Duration = Duration::from_secs(30);
/// 変換中の一時ファイルの名前の目印
const TEMP_MARK: &str = ".converting.mp4";
/// 済んだ区切りを置くフォルダーの名前の目印
const PARTS_MARK: &str = ".parts";
/// 変換中の区切りと、つなぐ順の一覧の名前（`.parts` の中）
const WORK_FILE: &str = "work.mp4";
const LIST_FILE: &str = "list.txt";
/// 済んだ区切りの画質（kbps）を書いておくファイル。設定が変わったら、混ざらないよう最初からやり直す
const RATE_FILE: &str = "kbps.txt";
/// 1 つの区切りの長さの下限（秒）。実際の区切りは、これを過ぎた最初のキーフレーム
const PART_SECONDS: f64 = 60.0;
/// 区切りの先頭のコマの、これだけ手前から読み始める（秒）。時刻の丸めで先頭のコマを落とさないようにする
const PART_MARGIN: f64 = 0.001;
/// 変換後のコマや音声の時刻が元とこれ以上ずれたら失敗とする（秒）。1 コマは約 13〜17 ミリ秒
const MAX_FRAME_DIFF: f64 = 0.005;

/// 映像の 1 コマ。時刻は秒
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Packet {
    pub time: f64,
    pub key: bool,
}

/// 動画の中身の一覧。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Contents {
    /// 映像のコマ。時刻の順
    pub frames: Vec<Packet>,
    /// 音声のパケットの時刻。時刻の順
    pub audio: Vec<f64>,
    /// 映像の復号に使うヘッダーの照合値。区切りごとに違うと、つないでも正しく復号できない
    pub header: String,
}

/// ffmpeg にさせる仕事。
pub enum Step<'a> {
    /// `start` 秒から `end` 秒の手前まで（`None` は最後まで）の映像を変換する
    Part {
        source: &'a Path,
        start: f64,
        end: Option<f64>,
        /// 平均ビットレート
        kbps: u32,
        output: &'a Path,
    },
    /// 区切りを一覧の順につなぎ、元の音声を付ける。`start` は最初のコマの時刻
    Join {
        source: &'a Path,
        list: &'a Path,
        start: f64,
        output: &'a Path,
    },
}

pub type CommandBuilder = Box<dyn Fn(&Step) -> Command + Send + Sync>;
pub type Probe = Box<dyn Fn(&Path) -> Result<Contents, String> + Send + Sync>;

/// ffmpeg と ffprobe の起動方法。
pub struct Tool {
    pub command: CommandBuilder,
    pub probe: Probe,
}

impl Tool {
    /// NVENC の HEVC で変換する。
    pub fn ffmpeg(program: PathBuf) -> Self {
        let ffprobe = program.with_file_name("ffprobe.exe");
        Self {
            command: Box::new(move |step| {
                let mut command = Command::new(&program);
                command.args(ffmpeg_args(step));
                command
            }),
            probe: Box::new(move |video| probe(&ffprobe, video)),
        }
    }
}

pub fn ffmpeg_args(step: &Step) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut add = |items: &[&str]| args.extend(items.iter().map(OsString::from));
    add(&["-nostdin", "-loglevel", "error", "-y"]);
    match step {
        Step::Part {
            source,
            start,
            end,
            kbps,
            output,
        } => {
            let from = (start - PART_MARGIN).max(0.0);
            add(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
            add(&["-seek_timestamp", "1", "-ss", &format!("{from:.6}")]);
            if let Some(end) = end {
                add(&["-t", &format!("{:.6}", end - PART_MARGIN - from)]);
            }
            add(&["-i"]);
            args.push(source.into());
            let mut add = |items: &[&str]| args.extend(items.iter().map(OsString::from));
            add(&["-map", "0:v:0", "-c:v", "hevc_nvenc", "-preset", "p5"]);
            let (rate, peak) = (format!("{kbps}k"), format!("{}k", *kbps * 2));
            add(&["-rc", "vbr", "-b:v", &rate, "-maxrate", &peak]);
            add(&["-bufsize", &peak, "-g", "120"]);
            // 既定のままだと時刻が 1/60 秒刻みに丸められ、同じ時刻になったコマが捨てられる
            add(&["-fps_mode", "passthrough", "-enc_time_base", "1:60000"]);
            add(&["-video_track_timescale", "60000"]);
            args.push(output.into());
        }
        Step::Join {
            source,
            list,
            start,
            output,
        } => {
            add(&["-itsoffset", &format!("{start:.6}")]);
            add(&["-f", "concat", "-safe", "0", "-i"]);
            args.push(list.into());
            args.push("-i".into());
            args.push(source.into());
            let mut add = |items: &[&str]| args.extend(items.iter().map(OsString::from));
            add(&["-map", "0:v:0", "-map", "1:a?", "-c", "copy"]);
            add(&["-video_track_timescale", "60000"]);
            add(&["-movflags", "+faststart"]);
            args.push(output.into());
        }
    }
    args
}

fn probe(ffprobe: &Path, video: &Path) -> Result<Contents, String> {
    let output = Command::new(ffprobe)
        .args(["-v", "error", "-show_data_hash", "md5", "-show_entries"])
        .arg("stream=codec_type,extradata_hash:packet=codec_type,pts_time,flags")
        .args(["-of", "csv"])
        .arg(video)
        .creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS)
        .output()
        .map_err(|e| format!("ffprobe を起動できません: {e}"))?;
    if !output.status.success() {
        return Err(format!("ffprobe が失敗しました（{}）", output.status));
    }
    parse_contents(&String::from_utf8_lossy(&output.stdout))
}

fn parse_contents(text: &str) -> Result<Contents, String> {
    let mut contents = Contents::default();
    for line in text.lines() {
        let fields: Vec<&str> = line.split(',').collect();
        let seconds = |text: &str| {
            text.parse::<f64>()
                .map_err(|_| format!("時刻を読めません: {line}"))
        };
        match fields[..] {
            ["packet", "video", time, flags, ..] => contents.frames.push(Packet {
                time: seconds(time)?,
                key: flags.contains('K'),
            }),
            ["packet", "audio", time, ..] => contents.audio.push(seconds(time)?),
            ["stream", "video", hash, ..] => contents.header = hash.to_owned(),
            _ => {}
        }
    }
    contents.frames.sort_by(|a, b| a.time.total_cmp(&b.time));
    contents.audio.sort_by(f64::total_cmp);
    Ok(contents)
}

/// 区切りの先頭にするコマの位置。最初のコマと、前の区切りから `PART_SECONDS` 以上あとのキーフレーム。
fn part_starts(packets: &[Packet]) -> Vec<usize> {
    let mut starts: Vec<usize> = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        let next = match starts.last() {
            None => true,
            Some(&last) => packet.key && packet.time - packets[last].time >= PART_SECONDS,
        };
        if next {
            starts.push(i);
        }
    }
    starts
}

/// 変換後のコマが、枚数も時刻も元と揃っているか。`shift` は変換後の時刻へ足す秒数。
fn check_packets(source: &[Packet], converted: &[Packet], shift: f64) -> Result<(), String> {
    if source.len() != converted.len() {
        return Err(format!(
            "コマ数が元と違います（元 {}、変換後 {}）",
            source.len(),
            converted.len()
        ));
    }
    let worst = source
        .iter()
        .zip(converted)
        .map(|(a, b)| (a.time - b.time - shift).abs())
        .fold(0.0, f64::max);
    if worst > MAX_FRAME_DIFF {
        return Err(format!(
            "コマの時刻が元と最大 {:.1} ミリ秒ずれています",
            worst * 1000.0
        ));
    }
    Ok(())
}

/// ffmpeg.exe があり、同じ場所に ffprobe.exe もあるか。
fn has_both(ffmpeg: &Path) -> bool {
    ffmpeg.is_file() && ffmpeg.with_file_name("ffprobe.exe").is_file()
}

/// PATH、無ければ WinGet の配置先から、ffprobe.exe と一緒に置かれた ffmpeg.exe を探す。
pub fn find_ffmpeg() -> Option<PathBuf> {
    let from_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("ffmpeg.exe"))
            .find(|p| has_both(p))
    });
    from_path.or_else(|| {
        let winget = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Microsoft/WinGet");
        let link = winget.join("Links/ffmpeg.exe");
        if has_both(&link) {
            return Some(link);
        }
        std::fs::read_dir(winget.join("Packages"))
            .ok()?
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("Gyan.FFmpeg"))
            .flat_map(|package| std::fs::read_dir(package.path()).into_iter().flatten())
            .filter_map(Result::ok)
            .map(|build| build.path().join("bin/ffmpeg.exe"))
            .find(|p| has_both(p))
    })
}

/// 音声が途中で切れていないか。
fn check_audio(source: &[f64], converted: &[f64]) -> Result<(), String> {
    let same_end = match (source.last(), converted.last()) {
        (Some(a), Some(b)) => (a - b).abs() <= MAX_FRAME_DIFF,
        (None, None) => true,
        _ => false,
    };
    if source.len() == converted.len() && same_end {
        return Ok(());
    }
    Err(format!(
        "音声が元と揃っていません（元 {} 個、変換後 {} 個）",
        source.len(),
        converted.len()
    ))
}

/// 変換する録画を選ぶ。`entries` は新しい順。新しい `keep_recent` 試合は対象外で、
/// 解析が正常に終わっていて、変換しない印が無く、まだ元の画質のものから、いちばん古いものを返す。
/// `excluded` が true の録画は選ばないが、新しい順の数には数える。
pub fn select(
    entries: &[Entry],
    keep_recent: usize,
    excluded: &dyn Fn(&Entry) -> bool,
) -> Option<usize> {
    entries
        .iter()
        .enumerate()
        .skip(keep_recent)
        .filter(|(_, entry)| !excluded(entry))
        .filter(|(_, entry)| is_target(entry))
        .map(|(i, _)| i)
        .next_back()
}

/// 解析が正常に終わっていて、変換しない印が無く、まだ元の画質か。
fn is_target(entry: &Entry) -> bool {
    matches!(&entry.analysis, Analysis::Done(m) if m.status == Status::Done
        && !m.conversion.skip
        && m.conversion.quality == Quality::Original)
}

/// 失敗の扱い。
enum Failure {
    /// 時間を置けば直りうる。済んだ区切りは残す
    Temporary(String),
    /// 繰り返しても直らない
    Permanent(String),
}

struct Job {
    video: PathBuf,
    kbps: u32,
    temp: PathBuf,
    seconds: f64,
    source: Contents,
    /// 区切りの先頭のコマの位置
    starts: Vec<usize>,
    /// 済んだ区切りの数。`starts` と同じ数なら、残りはつなぐだけ
    done: usize,
    /// 済んだ区切りの映像ヘッダー
    header: Option<String>,
}

impl Job {
    /// 元の録画と、残っている区切りを調べる。録画全体を読むので十数秒かかる。
    fn prepare(video: PathBuf, seconds: f64, kbps: u32, tool: &Tool) -> Result<Self, String> {
        let source =
            (tool.probe)(&video).map_err(|e| format!("元の録画のコマを調べられません: {e}"))?;
        let mut job = Self {
            temp: temp_path(&video),
            kbps,
            seconds,
            starts: part_starts(&source.frames),
            source,
            done: 0,
            header: None,
            video,
        };
        let dir = parts_dir(&job.video);
        if parts_rate(&dir) != kbps {
            remove_parts(&dir)?;
        }
        while job.done < job.starts.len() {
            let part = dir.join(part_name(job.done));
            if !part.is_file() || job.accept_part(&part, tool).is_err() {
                break;
            }
        }
        Ok(job)
    }

    fn name(&self) -> String {
        file_name(&self.video)
    }

    fn part_packets(&self, index: usize) -> &[Packet] {
        let end = self.starts.get(index + 1).copied();
        let frames = &self.source.frames;
        &frames[self.starts[index]..end.unwrap_or(frames.len())]
    }

    /// 次にする仕事のコマンドを作る。つなぐ前には一覧も書く。
    fn next_command(&self, tool: &Tool) -> Result<Command, String> {
        let dir = parts_dir(&self.video);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("{} を作れません: {e}", dir.display()))?;
        let time = |index: usize| self.starts.get(index).map(|&i| self.source.frames[i].time);
        let first = time(0).ok_or("元の録画に映像のコマがありません")?;
        if let Some(start) = time(self.done) {
            let rate = dir.join(RATE_FILE);
            std::fs::write(&rate, self.kbps.to_string())
                .map_err(|e| format!("{} を書けません: {e}", rate.display()))?;
            return Ok((tool.command)(&Step::Part {
                source: &self.video,
                start,
                end: time(self.done + 1),
                kbps: self.kbps,
                output: &dir.join(WORK_FILE),
            }));
        }
        let mut text = String::from("ffconcat version 1.0\n");
        for index in 0..self.starts.len() {
            text += &format!("file '{}'\n", part_name(index));
            if let (Some(start), Some(end)) = (time(index), time(index + 1)) {
                text += &format!("duration {:.6}\n", end - start);
            }
        }
        let list = dir.join(LIST_FILE);
        std::fs::write(&list, text).map_err(|e| format!("{} を書けません: {e}", list.display()))?;
        Ok((tool.command)(&Step::Join {
            source: &self.video,
            list: &list,
            start: first,
            output: &self.temp,
        }))
    }

    /// 次の区切り（すべて済んでいれば、つなぐ処理）の ffmpeg を起動する。
    fn spawn_next(&self, tool: &Tool) -> Result<Child, String> {
        self.next_command(tool)?
            .creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS)
            .spawn()
            .map_err(|e| format!("ffmpeg を起動できません: {e}"))
    }

    /// 次の区切りの動画が元と揃っているかを確かめ、済んだ数に入れる。
    fn accept_part(&mut self, part: &Path, tool: &Tool) -> Result<(), String> {
        let source = self.part_packets(self.done);
        let converted = (tool.probe)(part)?;
        let shift = match (source.first(), converted.frames.first()) {
            (Some(a), Some(b)) => a.time - b.time,
            _ => 0.0,
        };
        check_packets(source, &converted.frames, shift)
            .map_err(|e| format!("{} 番目の区切りの{e}", self.done + 1))?;
        if self.header.as_ref().is_some_and(|h| *h != converted.header) {
            return Err(OTHER_HEADER.into());
        }
        self.header = Some(converted.header);
        self.done += 1;
        Ok(())
    }

    /// 変換し終えた区切りを確かめ、名前を付けて残す。
    fn keep_part(&mut self, tool: &Tool) -> Result<(), String> {
        let dir = parts_dir(&self.video);
        let work = dir.join(WORK_FILE);
        let name = part_name(self.done);
        if let Err(e) = self.accept_part(&work, tool) {
            if e == OTHER_HEADER {
                // ffmpeg やドライバーが途中で更新された場合。前の区切りとはつなげないので最初からにする
                remove_parts(&dir)?;
            }
            return Err(e);
        }
        std::fs::rename(&work, dir.join(name)).map_err(|e| format!("区切りを保存できません: {e}"))
    }

    /// つないだ動画を元と突き合わせ、ディスクへ書き切る。
    fn verify(&self, tool: &Tool) -> Result<(), Failure> {
        verify(&self.temp, self.seconds, !self.source.audio.is_empty())
            .map_err(Failure::Permanent)?;
        let converted = (tool.probe)(&self.temp).map_err(Failure::Temporary)?;
        check_packets(&self.source.frames, &converted.frames, 0.0).map_err(Failure::Permanent)?;
        check_audio(&self.source.audio, &converted.audio).map_err(Failure::Permanent)?;
        // 置き換えた直後に電源が落ちても、元と変換後の両方を失わないようにする
        std::fs::OpenOptions::new()
            .write(true)
            .open(&self.temp)
            .and_then(|file| file.sync_all())
            .map_err(|e| Failure::Temporary(format!("変換後の動画をディスクへ書き切れません: {e}")))
    }
}

enum State {
    Idle,
    /// 録画と、残っている区切りを別スレッドで調べている
    Preparing {
        video: PathBuf,
        result: Receiver<Result<Job, String>>,
    },
    Running {
        child: Child,
        job: Job,
    },
    /// つないだ動画を別スレッドで確かめている
    Checking {
        video: PathBuf,
        result: Receiver<(Job, Result<(), Failure>)>,
    },
    /// 変換と確認は済み。元の録画が使われていて置き換えられないので待っている
    Replacing {
        job: Job,
    },
}

pub struct Context<'a> {
    pub dir: &'a Path,
    pub enabled: bool,
    pub keep_recent: usize,
    /// 変換後の映像の平均ビットレート
    pub kbps: u32,
    pub in_match: bool,
    /// 解析が動いている間は変換を始めない
    pub analyzing: bool,
}

pub struct Converter {
    tool: Option<Arc<Tool>>,
    /// ffmpeg が見つからないときの理由
    missing: Option<String>,
    state: State,
    busy_until: Vec<(PathBuf, std::time::Instant)>,
    /// 続けて失敗した回数。区切りが 1 つ進めば数え直す
    failures: HashMap<PathBuf, u32>,
    failure_retry: Duration,
    long_rest: Duration,
    /// 片付けられないと一度記録した区切りのフォルダー
    reported: HashSet<PathBuf>,
    /// 変換するものが無いとき、次に探すまでの間隔と、その時刻
    poll: Duration,
    next_search: std::time::Instant,
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn temp_path(video: &Path) -> PathBuf {
    let name = file_name(video);
    video.with_file_name(format!("{}{TEMP_MARK}", name.trim_end_matches(".mp4")))
}

pub fn parts_dir(video: &Path) -> PathBuf {
    let name = file_name(video);
    video.with_file_name(format!("{}{PARTS_MARK}", name.trim_end_matches(".mp4")))
}

fn part_name(index: usize) -> String {
    format!("{index:03}.mp4")
}

/// 済んだ区切りの画質。書かれていないのは、画質を選べなかった版が作ったもの。
fn parts_rate(dir: &Path) -> u32 {
    std::fs::read_to_string(dir.join(RATE_FILE))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(DEFAULT_CONVERT_KBPS)
}

/// 途中までのファイル（変換中の区切りと、つないだ動画）を消す。済んだ区切りは残す。
fn discard_unfinished(video: &Path) {
    let _ = std::fs::remove_file(temp_path(video));
    let _ = std::fs::remove_file(parts_dir(video).join(WORK_FILE));
}

/// 区切りのフォルダーを消す。自分が作る名前のファイルだけを消し、ほかの物があればフォルダーごと残す。
pub fn remove_parts(dir: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{} を消せません: {e}", dir.display());
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let numbered = name
            .strip_suffix(".mp4")
            .is_some_and(|n| n.len() >= 3 && n.bytes().all(|b| b.is_ascii_digit()));
        if numbered || [WORK_FILE, LIST_FILE, RATE_FILE].contains(&name.as_str()) {
            std::fs::remove_file(entry.path()).map_err(failed)?;
        }
    }
    std::fs::remove_dir(dir).map_err(failed)
}

/// 変換の対象でなくなった録画（消した・「変換しない」にした・変換済み）の区切りのフォルダー。
fn unneeded_parts(dir: &Path, entries: &[Entry]) -> Result<Vec<PathBuf>, String> {
    let read =
        std::fs::read_dir(dir).map_err(|e| format!("{} を読めません: {e}", dir.display()))?;
    Ok(read
        .filter_map(Result::ok)
        .filter(|found| {
            let name = found.file_name().to_string_lossy().into_owned();
            name.starts_with("TFT ") && name.ends_with(PARTS_MARK)
        })
        .map(|found| found.path())
        .filter(|path| path.is_dir())
        .filter(|path| {
            !entries
                .iter()
                .any(|e| parts_dir(&e.path) == *path && is_target(e))
        })
        .collect())
}

/// 変換の途中で「変換しない」の印が付いたか。
fn is_skipped(video: &Path) -> bool {
    matches!(marks::load(video), Loaded::Ok(m) if m.conversion.skip)
}

/// 目印の変換の状態だけを書き換える。目印が無い・読めないときは何もしない。
fn update_conversion(video: &Path, change: impl FnOnce(&mut Conversion)) -> Result<(), String> {
    let Loaded::Ok(mut found) = marks::load(video) else {
        return Ok(());
    };
    let before = found.conversion.clone();
    change(&mut found.conversion);
    if found.conversion == before {
        return Ok(());
    }
    marks::save(video, &found)
}

/// 起動時の後始末。前回の作りかけの一時ファイルと「変換中」の印を消す。済んだ区切りは続きに使うので残す。
pub fn clean_up(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let read =
        std::fs::read_dir(dir).map_err(|e| format!("{} を読めません: {e}", dir.display()))?;
    for entry in read.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("TFT ") && name.ends_with(TEMP_MARK) {
            std::fs::remove_file(entry.path()).map_err(|e| format!("{name} を消せません: {e}"))?;
        }
    }
    for entry in library::list(dir)? {
        update_conversion(&entry.path, |c| c.started = None)?;
    }
    Ok(())
}

/// 他のプロセスが開いたままでも置き換えられるか（削除の権限で共有なしに開けるか）を調べる。
pub fn is_free(video: &Path) -> bool {
    const DELETE: u32 = 0x0001_0000;
    std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(0)
        .open(video)
        .is_ok()
}

/// 変換後の動画の確認。映像と音声があり、長さが元と合い、先頭・中央・末尾付近を復号できること。
pub fn verify(temp: &Path, original_seconds: f64, expect_audio: bool) -> Result<(), String> {
    frames::init()?;
    let reader = FrameReader::open(temp)?;
    if expect_audio && !reader.has_audio() {
        return Err("変換後の動画に音声がありません".into());
    }
    let diff = (reader.duration() - original_seconds).abs();
    if diff > MAX_DURATION_DIFF {
        return Err(format!(
            "長さが元と {diff:.2} 秒ずれています（元 {original_seconds:.2} 秒、変換後 {:.2} 秒）",
            reader.duration()
        ));
    }
    let end = (reader.duration() - TAIL_CHECK).max(0.0);
    for at in [0.0, reader.duration() / 2.0, end] {
        reader
            .frame_at(at)
            .map_err(|e| format!("変換後の動画を {at:.1} 秒付近で復号できません: {e}"))?;
    }
    Ok(())
}

impl Converter {
    pub fn new(tool: Option<Tool>) -> Self {
        Self {
            missing: tool
                .is_none()
                .then(|| "ffmpeg と ffprobe が見つからないため変換できません".to_owned()),
            tool: tool.map(Arc::new),
            state: State::Idle,
            busy_until: Vec::new(),
            failures: HashMap::new(),
            failure_retry: FAILURE_RETRY,
            long_rest: LONG_REST,
            reported: HashSet::new(),
            poll: IDLE_POLL,
            next_search: std::time::Instant::now(),
        }
    }

    /// 変換するものを探す間隔を変える（試験用）。
    pub fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    pub fn is_running(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    /// 1 秒ごとに呼ぶ。起きたことを日本語の 1 行ずつで返す。
    pub fn tick(&mut self, ctx: &Context) -> Vec<String> {
        let mut log = Vec::new();
        if ctx.in_match || !ctx.enabled {
            log.extend(self.cancel());
            return log;
        }
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle => {
                if !ctx.analyzing && std::time::Instant::now() >= self.next_search {
                    self.start(ctx, &mut log);
                    if matches!(self.state, State::Idle) {
                        self.next_search = std::time::Instant::now() + self.poll;
                    }
                }
            }
            State::Preparing { video, result } => match result.try_recv() {
                Err(TryRecvError::Empty) => self.state = State::Preparing { video, result },
                Err(TryRecvError::Disconnected) => {
                    let failure = Failure::Temporary("元の録画を調べる処理が止まりました".into());
                    self.fail(&video, failure, &mut log);
                }
                Ok(Err(e)) => self.fail(&video, Failure::Temporary(e), &mut log),
                Ok(Ok(job)) => self.begin(job, &mut log),
            },
            State::Running { mut child, job } => match child.try_wait() {
                Ok(None) => self.state = State::Running { child, job },
                Ok(Some(status)) if status.success() => self.advance(job, &mut log),
                Ok(Some(status)) => {
                    let failure = Failure::Temporary(format!("ffmpeg が失敗しました（{status}）"));
                    self.fail(&job.video, failure, &mut log);
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let failure = Failure::Temporary(format!("ffmpeg の状態を取得できません: {e}"));
                    self.fail(&job.video, failure, &mut log);
                }
            },
            State::Checking { video, result } => match result.try_recv() {
                Err(TryRecvError::Empty) => self.state = State::Checking { video, result },
                Err(TryRecvError::Disconnected) => {
                    let failure = Failure::Temporary("変換後の確認が途中で止まりました".into());
                    self.fail(&video, failure, &mut log);
                }
                Ok((job, Ok(()))) => self.replace(job, &mut log),
                Ok((job, Err(failure))) => self.fail(&job.video, failure, &mut log),
            },
            State::Replacing { job } => self.replace(job, &mut log),
        }
        log
    }

    /// 動いている変換を止める。止めたことを日本語の 1 行で返す。元の録画には触れず、済んだ区切りは残す。
    pub fn cancel(&mut self) -> Option<String> {
        let video = match std::mem::replace(&mut self.state, State::Idle) {
            // 調べているだけなら、まだ何も作っていない
            State::Idle | State::Preparing { .. } => return None,
            State::Running { mut child, job } => {
                let _ = child.kill();
                let _ = child.wait();
                job.video
            }
            State::Checking { video, .. } => video,
            State::Replacing { job } => job.video,
        };
        discard_unfinished(&video);
        let _ = update_conversion(&video, |c| c.started = None);
        Some(format!(
            "{} の変換を中断しました（済んだ分は残し、次は続きから）",
            file_name(&video)
        ))
    }

    fn start(&mut self, ctx: &Context, log: &mut Vec<String>) {
        if !ctx.dir.exists() {
            return;
        }
        let entries = match library::list(ctx.dir) {
            Ok(entries) => entries,
            Err(e) => return log.push(e),
        };
        self.busy_until
            .retain(|(_, until)| *until > std::time::Instant::now());
        match unneeded_parts(ctx.dir, &entries) {
            Ok(unneeded) => unneeded.iter().for_each(|dir| self.clear_parts(dir, log)),
            Err(e) => log.push(e),
        }
        let busy = &self.busy_until;
        let excluded = |e: &Entry| busy.iter().any(|(p, _)| *p == e.path);
        let Some(i) = select(&entries, ctx.keep_recent, &excluded) else {
            return;
        };
        let entry = &entries[i];
        let Some(tool) = &self.tool else {
            let message = self.missing.clone();
            let _ = update_conversion(&entry.path, |c| c.message = message);
            return;
        };
        let Analysis::Done(found) = &entry.analysis else {
            return;
        };
        match free_bytes(ctx.dir) {
            Ok(free) if free >= entry.size => {}
            Ok(_) => {
                let _ = update_conversion(&entry.path, |c| {
                    c.message = Some("空き容量が足りないため変換を始めません".into());
                });
                return;
            }
            Err(e) => return log.push(e),
        }
        if !is_free(&entry.path) {
            self.busy_until
                .push((entry.path.clone(), std::time::Instant::now() + BUSY_RETRY));
            return;
        }
        discard_unfinished(&entry.path);
        let video = entry.path.clone();
        let (seconds, kbps, tool) = (found.video_seconds, ctx.kbps, Arc::clone(tool));
        let (sender, result) = channel();
        self.state = State::Preparing {
            video: video.clone(),
            result,
        };
        std::thread::spawn(move || {
            // 受け取る側が中断していれば、結果は捨ててよい
            let _ = sender.send(Job::prepare(video, seconds, kbps, &tool));
        });
    }

    fn begin(&mut self, job: Job, log: &mut Vec<String>) {
        let done = match job.done {
            0 => "変換を始めました".to_owned(),
            done => format!(
                "変換を続きから始めました（{done}/{} まで済み）",
                job.starts.len()
            ),
        };
        // 目印を書けないまま進めると、変換済みと記録できず、同じ録画を何度も変換してしまう
        let started = now_unix();
        let marked = update_conversion(&job.video, |c| {
            c.started = Some(started);
            c.message = None;
        });
        if let Err(e) = marked {
            return self.fail(&job.video, Failure::Temporary(e), log);
        }
        log.push(format!("{} の{done}", job.name()));
        self.run_next(job, log);
    }

    /// 次の区切り（すべて済んでいれば、つなぐ処理）へ進む。
    fn run_next(&mut self, job: Job, log: &mut Vec<String>) {
        if is_skipped(&job.video) {
            return self.stop_skipped(&job.video, log);
        }
        let Some(tool) = &self.tool else { return };
        match job.spawn_next(tool) {
            Ok(child) => self.state = State::Running { child, job },
            Err(e) => self.fail(&job.video, Failure::Temporary(e), log),
        }
    }

    /// 途中で「変換しない」にされた録画の変換をやめる。元の録画には触れない。
    fn stop_skipped(&mut self, video: &Path, log: &mut Vec<String>) {
        discard_unfinished(video);
        self.clear_parts(&parts_dir(video), log);
        let _ = update_conversion(video, |c| c.started = None);
        log.push(format!(
            "{} は「変換しない」にされたため、変換をやめました",
            file_name(video)
        ));
    }

    /// 区切りのフォルダーを消す。消せない理由は、同じフォルダーについて一度だけ記録する。
    fn clear_parts(&mut self, dir: &Path, log: &mut Vec<String>) {
        if let Err(e) = remove_parts(dir)
            && self.reported.insert(dir.to_owned())
        {
            log.push(e);
        }
    }

    /// ffmpeg が 1 つ終わったあとの処理。区切りなら次へ進み、つなぎ終わったなら確かめる。
    fn advance(&mut self, mut job: Job, log: &mut Vec<String>) {
        let Some(tool) = &self.tool else { return };
        if job.done < job.starts.len() {
            return match job.keep_part(tool) {
                Ok(()) => {
                    self.failures.remove(&job.video);
                    self.run_next(job, log);
                }
                Err(e) => self.fail(&job.video, Failure::Temporary(e), log),
            };
        }
        let tool = Arc::clone(tool);
        let (sender, result) = channel();
        self.state = State::Checking {
            video: job.video.clone(),
            result,
        };
        std::thread::spawn(move || {
            let checked = job.verify(&tool);
            // 受け取る側が中断していれば、結果は捨ててよい
            let _ = sender.send((job, checked));
        });
    }

    fn replace(&mut self, job: Job, log: &mut Vec<String>) {
        if is_skipped(&job.video) {
            return self.stop_skipped(&job.video, log);
        }
        let name = job.name();
        let Ok(before) = std::fs::metadata(&job.video).map(|m| m.len()) else {
            // 途中で録画が消された。変換後の動画で復活させない
            discard_unfinished(&job.video);
            log.push(format!("{name} が無くなったため、変換をやめました"));
            return self.clear_parts(&parts_dir(&job.video), log);
        };
        // 再生中のプレイヤーが開いたままなら、置き換えは失敗する。元は残したまま次の機会を待つ
        if let Err(e) = std::fs::rename(&job.temp, &job.video) {
            if is_free(&job.video) {
                let failure = Failure::Temporary(format!("元の録画を置き換えられません: {e}"));
                return self.fail(&job.video, failure, log);
            }
            self.state = State::Replacing { job };
            return;
        }
        let after = std::fs::metadata(&job.video).map_or(0, |m| m.len());
        let saved = update_conversion(&job.video, |c| {
            c.quality = Quality::Converted;
            c.started = None;
            c.message = None;
        });
        match saved {
            Ok(()) => log.push(format!(
                "{name} を変換しました（{:.0} MB → {:.0} MB）",
                before as f64 / 1e6,
                after as f64 / 1e6
            )),
            Err(e) => log.push(format!(
                "{name} を変換しましたが、目印を更新できません: {e}"
            )),
        }
        self.clear_parts(&parts_dir(&job.video), log);
    }

    fn fail(&mut self, video: &Path, failure: Failure, log: &mut Vec<String>) {
        discard_unfinished(video);
        let name = file_name(video);
        let message = match failure {
            Failure::Permanent(message) => message,
            Failure::Temporary(message) => {
                let count = self.failures.entry(video.to_owned()).or_default();
                *count += 1;
                let wait = if *count < MAX_FAILURES {
                    self.failure_retry
                } else {
                    // ffmpeg の更新や GPU の不調など、録画のせいではない失敗が続いている
                    *count = 0;
                    self.long_rest
                };
                let until = std::time::Instant::now() + wait;
                self.busy_until.push((video.to_owned(), until));
                log.push(format!(
                    "{name} の変換が止まりました。{} 分後か次の起動後に試し直します: {message}",
                    wait.as_secs() / 60
                ));
                let _ = update_conversion(video, |c| {
                    c.started = None;
                    c.message = Some(message);
                });
                return;
            }
        };
        self.failures.remove(video);
        self.clear_parts(&parts_dir(video), log);
        log.push(format!("{name} の変換に失敗しました: {message}"));
        let _ = update_conversion(video, |c| {
            c.quality = Quality::Failed;
            c.started = None;
            c.message = Some(message);
        });
    }
}

#[cfg(test)]
#[path = "convert_tests.rs"]
mod tests;
