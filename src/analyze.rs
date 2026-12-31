//! 録画の解析。ログからラウンドを復元し、戦闘の結果と順位を決めて、目印の `.json` を書く。
//! 録画中には動かさず、試合のあとに低い優先度で動かす。

use crate::clock::{modified_at, started_at};
use crate::frames::{self, FrameReader};
use crate::identity::own_puuid;
use crate::marks::{self, Augment, Loaded, Marks, Outcome, Round, Status};
use crate::outcome::{Standing, decide, standing_from_eog};
use crate::phases::{
    RoundKind, RoundSpan, find_log, is_tockers_trials, last_browse, reconstruct, scan_phases,
    scan_victories,
};
use crate::thumb;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 準備フェーズがこれ以上長ければオーグメントの選択（実測で通常は 18〜37 秒、選択は 52〜53 秒）
const AUGMENT_PLANNING_SECONDS: f64 = 45.0;
/// 録画の終わりの前後で、試合結果ファイルを同じ試合のものとみなす時間差（秒）
const EOG_BEFORE: f64 = 60.0;
const EOG_AFTER: f64 = 300.0;
/// 録画が終わって間もないとき、試合結果ファイルの書き込みを待つ最長の時間と確認の間隔
const EOG_WAIT: Duration = Duration::from_secs(30);
const EOG_POLL: Duration = Duration::from_secs(1);
/// 最後の戦闘の終わりから録画の終わりまでが、この秒数以内なら試合を終わらせた戦闘とみなす
/// （実測 2.2 秒。途中で抜けると準備フェーズの分だけ開く）
const FINAL_COMBAT_GAP: f64 = 15.0;
/// ログを探す範囲（録画の前後）
const LOG_MARGIN: f64 = 30.0;
const THUMB_AT: f64 = 0.35;

pub struct Environment {
    pub log_dir: PathBuf,
}

impl Environment {
    pub fn from_system() -> Result<Self, String> {
        let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA が未設定です")?;
        Ok(Self {
            log_dir: PathBuf::from(local).join("TFT/Saved/Logs"),
        })
    }
}

struct Failure {
    seconds: f64,
    message: String,
}

fn fail<T>(seconds: f64, message: impl Into<String>) -> Result<T, Failure> {
    Err(Failure {
        seconds,
        message: message.into(),
    })
}

/// 解析して `.json` と `.jpg` を書く。解析自体の失敗も「失敗」の目印として書く。
/// 書き込めなかったときだけ Err。`progress` は 0〜1 の進み具合と現在の作業。
pub fn analyze(
    video: &Path,
    env: &Environment,
    progress: &mut dyn FnMut(f32, &str),
) -> Result<Marks, String> {
    let existing = match marks::load(video) {
        Loaded::Ok(marks) => Some(*marks),
        _ => None,
    };
    // 試合結果ファイルは次の試合で上書きされるので、やり直しの解析では前に読めた順位を使う
    let known_rank = existing.as_ref().and_then(|m| m.rank);
    let mut result = match build(video, env, known_rank, progress) {
        Ok(marks) => marks,
        Err(f) => Marks::failed(f.seconds, f.message),
    };
    if let Some(existing) = existing {
        result.conversion = existing.conversion;
    }
    marks::save(video, &result)?;
    progress(1.0, "完了");
    Ok(result)
}

fn build(
    video: &Path,
    env: &Environment,
    known_rank: Option<u32>,
    progress: &mut dyn FnMut(f32, &str),
) -> Result<Marks, Failure> {
    frames::init().map_err(|e| Failure {
        seconds: 0.0,
        message: e,
    })?;
    let reader = FrameReader::open(video).map_err(|e| Failure {
        seconds: 0.0,
        message: e,
    })?;
    let seconds = reader.duration();
    let name = video
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let Some(start) = started_at(name) else {
        return fail(
            seconds,
            format!("ファイル名 {name} から録画の開始時刻を読めません"),
        );
    };

    progress(0.02, "ログを読んでいます");
    let log_path = find_log(&env.log_dir, start).map_err(|e| Failure {
        seconds,
        message: e,
    })?;
    let log = std::fs::read(&log_path).map_err(|e| Failure {
        seconds,
        message: format!("TFT のログを読めません: {e}"),
    })?;
    // 終わりに余裕を足すと、すぐ次に始めた試合のモードを拾う
    if is_tockers_trials(&log, start - LOG_MARGIN, start + seconds) {
        return Ok(unmarked(&reader, video, seconds));
    }
    // 録画は接続より少し遅れて始まることがあるので余裕を見るが、接続より前は直前の試合のもの。
    // 開始時刻は秒未満を切り捨てた値なので、接続がその 1 秒以内に続くこともある
    let earliest = start - LOG_MARGIN;
    let from = last_browse(&log, earliest, start + 1.0).unwrap_or(earliest);
    let events = scan_phases(&log, from, start + seconds + LOG_MARGIN);
    if events.is_empty() {
        return fail(
            seconds,
            "録画の時間帯のフェーズがログにありません（ログが残っていない可能性があります）",
        );
    }
    let spans = reconstruct(&events, start).map_err(|message| Failure { seconds, message })?;
    // 録画が途中で終わっていたら、最後まで揃ったラウンドだけを使う
    let complete = spans.len();
    let spans: Vec<RoundSpan> = spans
        .into_iter()
        .filter(|r| r.end - start <= seconds + 1.0)
        .collect();
    let cut_short = spans.len() < complete;
    if spans.is_empty() {
        return fail(seconds, "録画の範囲に完結したラウンドがありません");
    }

    let at = |unix: f64| (unix - start).max(0.0);
    let victories = scan_victories(&log, start - LOG_MARGIN, start + seconds);
    let mut outcomes = decide(&spans, &victories);

    let mut note = None;
    let rank = match final_standing(env, &log, start + seconds) {
        Ok(found) => found.map(|s| s.rank).or(known_rank),
        Err(e) => {
            note = Some(e);
            known_rank
        }
    };
    // 試合を終わらせた戦闘は、順位で決まる（1 位なら勝ち残り、2 位以下なら脱落）
    let mut eliminated = false;
    if ends_with_final_combat(&spans, cut_short, start + seconds)
        && let (Some(rank), Some(last)) = (rank, outcomes.last_mut())
        // 勝ったのに 2 位以下なら、その戦闘は脱落したあとに観戦していた他人のもの
        && (rank == 1 || *last != Some(Outcome::NotDefeat))
    {
        eliminated = rank > 1;
        *last = Some(if eliminated {
            Outcome::Defeat
        } else {
            Outcome::NotDefeat
        });
    }

    let mut rounds = Vec::with_capacity(spans.len());
    let mut augments = Vec::new();
    for (i, span) in spans.iter().enumerate() {
        if let Some(planning_end) = span.planning_end
            && planning_end - span.start >= AUGMENT_PLANNING_SECONDS
        {
            augments.push(Augment {
                round: span.label(),
                start: at(span.start),
                end: at(planning_end),
            });
        }
        rounds.push(Round {
            label: span.label(),
            stage: span.stage,
            index: span.index,
            draft: span.kind == RoundKind::Draft,
            start: at(span.start),
            combat_start: span.planning_end.map(at),
            end: at(span.end),
            outcome: outcomes[i],
            eliminated: eliminated && i + 1 == spans.len(),
        });
    }

    progress(0.95, "サムネイルを作っています");
    if let Err(e) = write_thumbnail(&reader, video, seconds) {
        note = Some(note.map_or(e.clone(), |n| format!("{n} / {e}")));
    }
    Ok(Marks {
        status: Status::Done,
        note,
        video_seconds: seconds,
        rounds,
        augments,
        rank,
        ..Marks::default()
    })
}

/// ラウンドの並びが通常の試合と違うモードの録画。印を付けずに、解析は済んだことにする
/// （済んでいれば、古くなったときに変換の対象になる）。
fn unmarked(reader: &FrameReader, video: &Path, seconds: f64) -> Marks {
    let mut note = "トッカーの試練のため、印は付きません".to_owned();
    if let Err(e) = write_thumbnail(reader, video, seconds) {
        note = format!("{note} / {e}");
    }
    Marks {
        status: Status::Done,
        note: Some(note),
        video_seconds: seconds,
        ..Marks::default()
    }
}

/// 録画の最後のラウンドが、試合を終わらせた戦闘か。録画が途中で切れておらず、最後のフェーズが
/// 戦闘で、その終わりが録画の終わりの直前のときだけ。途中で抜けた場合は準備フェーズの途中で
/// 録画が終わるので、この間隔が開く。
fn ends_with_final_combat(spans: &[RoundSpan], cut_short: bool, video_end: f64) -> bool {
    !cut_short
        && spans
            .last()
            .is_some_and(|s| s.kind == RoundKind::Normal && video_end - s.end <= FINAL_COMBAT_GAP)
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// 同じ試合の試合結果ファイルの中身。ファイルは試合の終了後に書かれるので、まだ前の試合のまま
/// （または無い）で録画が終わって間もないときは、`wait` までは書き込みを待つ。
fn read_fresh_eog(path: &Path, video_end: f64, wait: Duration) -> Result<Option<String>, String> {
    let deadline = Instant::now() + wait;
    loop {
        match modified_at(path) {
            Some(m) if m > video_end + EOG_AFTER => return Ok(None),
            Some(m) if m >= video_end - EOG_BEFORE => {
                return std::fs::read_to_string(path)
                    .map(Some)
                    .map_err(|e| format!("試合結果を読めません: {e}"));
            }
            _ => {}
        }
        if unix_now() > video_end + EOG_AFTER || Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(EOG_POLL);
    }
}

/// 試合結果ファイルが同じ試合のものなら、ログから特定した自分の PUUID で順位を決める。
/// ファイルが別の試合のもの（または無い）ときは Ok(None)。自分を特定できないときは Err。
fn final_standing(
    env: &Environment,
    log: &[u8],
    video_end: f64,
) -> Result<Option<Standing>, String> {
    let path = env.log_dir.join("TFTEoGStats.json");
    let Some(text) = read_fresh_eog(&path, video_end, EOG_WAIT)? else {
        return Ok(None);
    };
    standing_from_eog(&text, &own_puuid(log)?).map(Some)
}

fn write_thumbnail(reader: &FrameReader, video: &Path, seconds: f64) -> Result<(), String> {
    let frame = reader.frame_at(seconds * THUMB_AT)?;
    thumb::write_jpeg(&frame, &marks::thumb_path(video))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn span(kind: RoundKind, end: f64) -> RoundSpan {
        RoundSpan {
            stage: 6,
            index: 3,
            kind,
            start: end - 40.0,
            planning_end: Some(end - 20.0),
            end,
        }
    }

    #[test]
    fn only_a_combat_that_ends_the_recording_is_the_final_one() {
        let end = 1000.0;
        let normal = |gap: f64| [span(RoundKind::Normal, end - gap)];
        assert!(ends_with_final_combat(&normal(2.2), false, end));
        // 準備フェーズの途中で抜けた・録画が途中で切れた・最後がドラフトラウンド
        assert!(!ends_with_final_combat(&normal(40.0), false, end));
        assert!(!ends_with_final_combat(&normal(2.2), true, end));
        assert!(!ends_with_final_combat(
            &[span(RoundKind::Draft, end - 2.0)],
            false,
            end
        ));
        assert!(!ends_with_final_combat(&[], false, end));
    }

    fn eog_file(name: &str, age_seconds: f64) -> (PathBuf, f64) {
        let dir = std::env::temp_dir().join(format!("tft-eog-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("TFTEoGStats.json");
        std::fs::write(&path, "{}").unwrap();
        let now = SystemTime::now();
        let mtime = now - Duration::from_secs_f64(age_seconds);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        (
            path,
            mtime.duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
        )
    }

    #[test]
    fn eog_from_the_same_match_is_read_at_once() {
        let (path, written) = eog_file("same", 5.0);
        let read = read_fresh_eog(&path, written + 1.0, Duration::ZERO).unwrap();
        assert_eq!(read.as_deref(), Some("{}"));
    }

    #[test]
    fn eog_of_another_match_is_not_used() {
        // 前の試合のまま（録画の終わりが新しい）・録画の終わりより何分も後に書かれた
        let (path, written) = eog_file("other", 3600.0);
        assert_eq!(
            read_fresh_eog(&path, written + 3600.0, Duration::ZERO).unwrap(),
            None
        );
        assert_eq!(
            read_fresh_eog(&path, written - 1000.0, Duration::ZERO).unwrap(),
            None
        );
        // 無い
        let missing = path.with_file_name("none.json");
        assert_eq!(
            read_fresh_eog(&missing, written, Duration::ZERO).unwrap(),
            None
        );
    }

    #[test]
    fn eog_written_after_the_analysis_started_is_waited_for() {
        let (path, _) = eog_file("late", 3600.0);
        let video_end = unix_now();
        let writer = path.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(&writer, "{\"late\":1}").unwrap();
        });
        let read = read_fresh_eog(&path, video_end, Duration::from_secs(10)).unwrap();
        handle.join().unwrap();
        assert_eq!(read.as_deref(), Some("{\"late\":1}"));
    }

    #[test]
    fn an_old_recording_does_not_wait_for_the_file() {
        let (path, _) = eog_file("old", 3600.0);
        let started = Instant::now();
        let video_end = unix_now() - 2.0 * EOG_AFTER;
        assert_eq!(
            read_fresh_eog(&path, video_end, Duration::from_secs(30)).unwrap(),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
