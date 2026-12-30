use super::*;
use crate::marks::{Marks, Round};

fn entry(name: &str, marks: Option<Marks>) -> Entry {
    Entry {
        name: name.to_owned(),
        path: PathBuf::from(name),
        started: 0.0,
        size: 1,
        analysis: marks.map_or(Analysis::Missing, |m| Analysis::Done(Box::new(m))),
        has_thumb: false,
    }
}

fn done() -> Marks {
    Marks {
        status: Status::Done,
        video_seconds: 40.0,
        rounds: Vec::<Round>::new(),
        ..Marks::default()
    }
}

fn with(change: impl FnOnce(&mut Marks)) -> Option<Marks> {
    let mut marks = done();
    change(&mut marks);
    Some(marks)
}

fn never(_: &Entry) -> bool {
    false
}

#[test]
fn newest_three_are_kept_and_the_oldest_eligible_is_chosen() {
    // 新しい順に 5 本。3 本目まで（0,1,2）は対象外
    let entries: Vec<Entry> = (0..5)
        .map(|i| entry(&format!("{i}"), Some(done())))
        .collect();
    assert_eq!(select(&entries, 3, &never), Some(4));
    assert_eq!(select(&entries[..3], 3, &never), None);
    assert_eq!(select(&entries[..4], 3, &never), Some(3));
    assert_eq!(select(&entries, 0, &never), Some(4));
}

#[test]
fn skipped_unanalyzed_failed_and_finished_are_not_chosen() {
    let entries = vec![
        entry("new", Some(done())),
        entry("skip", with(|m| m.conversion.skip = true)),
        entry("missing", None),
        entry("analysis failed", with(|m| m.status = Status::Failed)),
        entry(
            "converted",
            with(|m| m.conversion.quality = Quality::Converted),
        ),
        entry(
            "conversion failed",
            with(|m| m.conversion.quality = Quality::Failed),
        ),
        entry("ok", Some(done())),
    ];
    assert_eq!(select(&entries, 1, &never), Some(6));
    assert_eq!(select(&entries[..6], 1, &never), None);
    // 使用中として除いた録画は選ばない。新しい順の数は変わらない
    let busy = |e: &Entry| e.name == "ok";
    assert_eq!(select(&entries, 1, &busy), None);
}

fn joined_args(step: &Step) -> String {
    let args: Vec<String> = ffmpeg_args(step)
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    args.join(" ")
}

#[test]
fn ffmpeg_arguments_match_the_chosen_quality() {
    let part = |start, end| {
        joined_args(&Step::Part {
            source: Path::new("a.mp4"),
            start,
            end,
            kbps: 1300,
            output: Path::new("b.mp4"),
        })
    };
    let middle = part(60.5, Some(121.0));
    assert!(middle.contains("-ss 60.499000 -t 60.500000 -i a.mp4"));
    assert!(middle.contains(
        "-c:v hevc_nvenc -preset p5 -rc vbr -b:v 1300k -maxrate 2600k -bufsize 2600k -g 120"
    ));
    assert!(middle.contains("-fps_mode passthrough -enc_time_base 1:60000"));
    assert!(middle.ends_with(" b.mp4"));
    // 先頭は 0 より前へ戻らず、次の区切りの最初のコマも含まない。最後の区切りは終わりを決めない
    assert!(part(0.0, Some(60.0)).contains("-ss 0.000000 -t 59.999000 "));
    assert!(!part(60.0, None).contains("-t "));
    let join = joined_args(&Step::Join {
        source: Path::new("a.mp4"),
        list: Path::new("list.txt"),
        start: 0.04,
        output: Path::new("b.mp4"),
    });
    assert!(join.contains("-itsoffset 0.040000 -f concat -safe 0 -i list.txt -i a.mp4"));
    assert!(join.contains("-map 0:v:0 -map 1:a? -c copy"));
}

fn packets(times: &[(f64, bool)]) -> Vec<Packet> {
    times
        .iter()
        .map(|&(time, key)| Packet { time, key })
        .collect()
}

#[test]
fn parts_start_at_the_first_keyframe_after_a_minute() {
    let found = packets(&[
        (0.1, false),
        (30.0, true),
        (60.0, true),
        (60.2, false),
        (61.0, true),
        (120.9, true),
        (125.0, true),
    ]);
    assert_eq!(part_starts(&found), [0, 4, 6]);
    assert!(part_starts(&[]).is_empty());
}

#[test]
fn contents_are_read_in_time_order() {
    let found = parse_contents(
        "packet,video,0.071200,K__\r\npacket,audio,0.000000,K__\npacket,video,0.105000,___\n\
         packet,video,0.088000,___\npacket,audio,0.021333,K__\n\
         stream,video,MD5:aa\nstream,audio,MD5:bb\n",
    )
    .unwrap();
    assert_eq!(
        found,
        Contents {
            frames: packets(&[(0.0712, true), (0.088, false), (0.105, false)]),
            audio: vec![0.0, 0.021333],
            header: "MD5:aa".into(),
        }
    );
    assert!(parse_contents("packet,video,N/A,K__\n").is_err());
}

#[test]
fn audio_cut_short_is_detected() {
    assert!(check_audio(&[0.0, 0.02], &[0.0, 0.02]).is_ok());
    assert!(check_audio(&[], &[]).is_ok());
    assert!(check_audio(&[0.0, 0.02], &[0.0]).is_err());
    assert!(check_audio(&[0.0, 0.02], &[]).is_err());
}

#[test]
fn missing_or_shifted_frames_are_detected() {
    let source = packets(&[(1.0, true), (1.016, false), (1.033, false)]);
    let near = packets(&[(1.0005, true), (1.0165, false), (1.0335, false)]);
    let late = packets(&[(1.0, true), (1.016, false), (1.043, false)]);
    assert!(check_packets(&source, &near, 0.0).is_ok());
    assert!(check_packets(&source, &near[..2], 0.0).is_err());
    assert!(check_packets(&source, &late, 0.0).is_err());
}

#[test]
fn only_our_files_are_removed_from_the_parts_folder() {
    let dir = std::env::temp_dir().join(format!("tft-parts-{}.parts", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["000.mp4", "001.mp4", "003.mp4", WORK_FILE, LIST_FILE] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    let other = dir.join("memo.txt");
    std::fs::write(&other, b"x").unwrap();
    assert!(remove_parts(&dir).is_err());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_file(&other).unwrap();
    assert!(remove_parts(&dir).is_ok());
    assert!(!dir.exists());
    assert!(remove_parts(&dir).is_ok());
}

// ---- 実際の mp4 を使う試験。TFT_SAMPLE_MP4 に 40 秒ほどの mp4 を指定して --ignored で動かす ----

struct Sandbox {
    dir: PathBuf,
    video: PathBuf,
    original: Vec<u8>,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let sample = std::env::var("TFT_SAMPLE_MP4").expect("TFT_SAMPLE_MP4 が必要です");
        let dir = std::env::temp_dir().join(format!("tft-convert-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("TFT 2026-12-20 10-00-00.mp4");
        std::fs::copy(&sample, &video).unwrap();
        frames::init().unwrap();
        let seconds = FrameReader::open(&video).unwrap().duration();
        let marks = Marks {
            video_seconds: seconds,
            status: Status::Done,
            ..Marks::default()
        };
        marks::save(&video, &marks).unwrap();
        let original = std::fs::read(&video).unwrap();
        Self {
            dir,
            video,
            original,
        }
    }

    fn untouched(&self) -> bool {
        std::fs::read(&self.video).unwrap() == self.original
    }

    fn conversion(&self) -> Conversion {
        let Loaded::Ok(m) = marks::load(&self.video) else {
            panic!("目印を読めません")
        };
        m.conversion
    }

    fn temp_files(&self) -> usize {
        std::fs::read_dir(&self.dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.ends_with(TEMP_MARK) || name.ends_with(PARTS_MARK)
            })
            .count()
    }

    fn context(&self, in_match: bool) -> Context<'_> {
        Context {
            dir: &self.dir,
            enabled: true,
            keep_recent: 0,
            kbps: 1300,
            in_match,
            analyzing: false,
        }
    }

    /// ffmpeg が動き出すまで進める。
    fn run_until_started(&self, converter: &mut Converter) -> Vec<String> {
        let mut log = Vec::new();
        for _ in 0..600 {
            log.extend(converter.tick(&self.context(false)));
            if matches!(converter.state, State::Running { .. }) {
                return log;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("変換が始まりません: {log:?}")
    }

    fn part(&self, index: usize) -> PathBuf {
        parts_dir(&self.video).join(part_name(index))
    }

    fn run_until_idle(&self, converter: &mut Converter) -> Vec<String> {
        let mut log = Vec::new();
        for _ in 0..12_000 {
            log.extend(converter.tick(&self.context(false)));
            if !converter.is_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        log
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 元は 3 つの区切りに分かれる 6 コマ、と答える偽の ffprobe。区切りの動画は、書かれた番号の分だけ答える。
fn fake_probe() -> Probe {
    Box::new(|path| {
        let frames = packets(&[
            (0.0, true),
            (30.0, false),
            (60.0, true),
            (90.0, false),
            (120.0, true),
            (150.0, false),
        ]);
        let in_parts = path
            .parent()
            .unwrap()
            .to_string_lossy()
            .ends_with(PARTS_MARK);
        let frames = if in_parts {
            let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
            let start: f64 = text.trim().parse().map_err(|_| "壊れた区切り")?;
            let first = frames.iter().position(|p| p.time == start).unwrap();
            frames[first..first + 2].to_vec()
        } else {
            frames
        };
        Ok(Contents {
            frames,
            ..Contents::default()
        })
    })
}

/// 区切りには開始時刻だけを書き、つなぐ処理では `join` のコマンドを動かす偽の ffmpeg。
fn fake(join: fn(&Path, &Path) -> String) -> Tool {
    Tool {
        command: Box::new(move |step| {
            let mut command = Command::new("cmd");
            command.raw_arg(match step {
                Step::Part { start, output, .. } => {
                    format!("/C >\"{}\" echo {start}", output.display())
                }
                Step::Join { source, output, .. } => join(source, output),
            });
            command
        }),
        probe: fake_probe(),
    }
}

fn slow() -> Tool {
    Tool {
        command: Box::new(|_| {
            let mut command = Command::new("ping");
            command.args(["-n", "60", "127.0.0.1"]);
            command
        }),
        probe: fake_probe(),
    }
}

fn copy_line(source: &Path, output: &Path) -> String {
    format!(
        "/C copy /Y \"{}\" \"{}\" >nul",
        source.display(),
        output.display()
    )
}

fn garbage_line(_: &Path, output: &Path) -> String {
    format!("/C echo garbage> \"{}\"", output.display())
}

fn hold(video: &Path) -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(video)
        .unwrap()
}

#[test]
#[ignore = "TFT_SAMPLE_MP4 が必要"]
fn converted_file_replaces_the_original_after_verification() {
    let sandbox = Sandbox::new("ok");
    let mut converter = Converter::new(Some(fake(copy_line))).with_poll(Duration::ZERO);
    let log = sandbox.run_until_idle(&mut converter);
    assert!(log.iter().any(|l| l.contains("変換しました")), "{log:?}");
    assert_eq!(sandbox.conversion().quality, Quality::Converted);
    assert_eq!(sandbox.conversion().started, None);
    assert_eq!(sandbox.temp_files(), 0);
    // 変換済みになったので、もう選ばれない
    assert!(converter.tick(&sandbox.context(false)).is_empty());
    assert!(!converter.is_running());
}

#[test]
#[ignore = "TFT_SAMPLE_MP4 が必要"]
fn failed_verification_keeps_the_original_and_is_not_retried() {
    let sandbox = Sandbox::new("bad");
    let mut converter = Converter::new(Some(fake(garbage_line))).with_poll(Duration::ZERO);
    let log = sandbox.run_until_idle(&mut converter);
    assert!(log.iter().any(|l| l.contains("変換に失敗")), "{log:?}");
    assert!(sandbox.untouched());
    assert_eq!(sandbox.temp_files(), 0);
    assert_eq!(sandbox.conversion().quality, Quality::Failed);
    // 自動では繰り返さない
    assert!(converter.tick(&sandbox.context(false)).is_empty());
    assert!(!converter.is_running());
}

#[test]
#[ignore = "TFT_SAMPLE_MP4 が必要"]
fn match_start_stops_only_our_process_and_removes_the_partial_file() {
    let sandbox = Sandbox::new("cancel");
    let mut converter = Converter::new(Some(slow())).with_poll(Duration::ZERO);
    sandbox.run_until_started(&mut converter);
    assert!(sandbox.conversion().started.is_some());
    std::fs::write(temp_path(&sandbox.video), b"partial").unwrap();
    let log = converter.tick(&sandbox.context(true));
    assert!(log.iter().any(|l| l.contains("中断")), "{log:?}");
    assert!(!converter.is_running());
    assert!(!temp_path(&sandbox.video).exists());
    assert!(!parts_dir(&sandbox.video).join(WORK_FILE).exists());
    assert!(sandbox.untouched());
    assert_eq!(sandbox.conversion().started, None);
    assert_eq!(sandbox.conversion().quality, Quality::Original);
    // 試合が終われば、済んだ区切りの続きから始める。壊れた区切りは済んだものと数えない
    std::fs::write(sandbox.part(0), b"0").unwrap();
    std::fs::write(sandbox.part(1), b"").unwrap();
    let again = sandbox.run_until_started(&mut converter);
    assert!(again.iter().any(|l| l.contains("1/3")), "{again:?}");
    converter.cancel();
    assert!(sandbox.part(0).exists());
    // 画質の設定が変わったら、違う画質の区切りをつながないよう最初から始める
    let mut sharper = sandbox.context(false);
    sharper.kbps = 3000;
    let mut log = Vec::new();
    for _ in 0..600 {
        log.extend(converter.tick(&sharper));
        if matches!(converter.state, State::Running { .. }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        log.iter().any(|l| l.contains("変換を始めました")),
        "{log:?}"
    );
    assert!(!sandbox.part(0).exists());
    assert_eq!(parts_rate(&parts_dir(&sandbox.video)), 3000);
    converter.cancel();
    // 「変換しない」にすると、残した区切りも消える
    update_conversion(&sandbox.video, |c| c.skip = true).unwrap();
    converter.tick(&sandbox.context(false));
    assert!(!converter.is_running());
    assert_eq!(sandbox.temp_files(), 0);
}

#[test]
#[ignore = "TFT_SAMPLE_MP4 が必要"]
fn skipping_during_conversion_keeps_the_original() {
    let sandbox = Sandbox::new("skip");
    let mut converter = Converter::new(Some(fake(copy_line))).with_poll(Duration::ZERO);
    for _ in 0..600 {
        converter.tick(&sandbox.context(false));
        if matches!(converter.state, State::Checking { .. }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // 残りは置き換えだけのところで「変換しない」にされた
    assert!(matches!(converter.state, State::Checking { .. }));
    update_conversion(&sandbox.video, |c| c.skip = true).unwrap();
    let log = sandbox.run_until_idle(&mut converter);
    assert!(log.iter().any(|l| l.contains("やめました")), "{log:?}");
    assert!(sandbox.untouched());
    assert_eq!(sandbox.conversion().quality, Quality::Original);
    assert_eq!(sandbox.conversion().started, None);
    assert_eq!(sandbox.temp_files(), 0);
}

#[test]
#[ignore = "TFT_SAMPLE_MP4 が必要"]
fn temporary_failures_keep_the_parts_and_then_rest() {
    let sandbox = Sandbox::new("retry");
    // つなぐ処理だけが必ず異常終了する
    let mut converter =
        Converter::new(Some(fake(|_, _| "/C exit 1".into()))).with_poll(Duration::ZERO);
    converter.failure_retry = Duration::ZERO;
    for _ in 1..MAX_FAILURES {
        let log = sandbox.run_until_idle(&mut converter);
        assert!(log.iter().any(|l| l.contains("試し直します")), "{log:?}");
        assert!(sandbox.part(2).exists());
        assert_eq!(sandbox.conversion().quality, Quality::Original);
        assert!(sandbox.conversion().message.is_some());
    }
    // 続けて失敗したら長く休む。失敗と決めつけず、区切りも残す
    let log = sandbox.run_until_idle(&mut converter);
    assert!(log.iter().any(|l| l.contains("360 分後")), "{log:?}");
    assert!(converter.tick(&sandbox.context(false)).is_empty());
    assert!(!converter.is_running());
    assert_eq!(sandbox.conversion().quality, Quality::Original);
    assert!(sandbox.part(2).exists());
    assert!(sandbox.untouched());
}

#[test]
#[ignore = "TFT_SAMPLE_MP4 が必要"]
fn recording_in_use_by_the_player_is_not_replaced() {
    let sandbox = Sandbox::new("busy");
    // 始める前から開かれている録画は変換を始めない
    let held = hold(&sandbox.video);
    let mut converter = Converter::new(Some(fake(copy_line))).with_poll(Duration::ZERO);
    assert!(converter.tick(&sandbox.context(false)).is_empty());
    assert!(!converter.is_running());
    drop(held);

    // 変換の途中で開かれたら、置き換えずに待つ
    converter.busy_until.clear();
    for _ in 0..600 {
        converter.tick(&sandbox.context(false));
        if matches!(converter.state, State::Checking { .. }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let held = hold(&sandbox.video);
    for _ in 0..600 {
        converter.tick(&sandbox.context(false));
        if matches!(converter.state, State::Replacing { .. }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        matches!(converter.state, State::Replacing { .. }),
        "置き換えを待つはず"
    );
    assert!(sandbox.untouched());
    assert_eq!(sandbox.conversion().quality, Quality::Original);
    drop(held);
    let log = sandbox.run_until_idle(&mut converter);
    assert!(log.iter().any(|l| l.contains("変換しました")), "{log:?}");
    assert_eq!(sandbox.temp_files(), 0);
}

#[test]
#[ignore = "TFT_SAMPLE_MP4 と ffmpeg（NVENC）が必要"]
fn real_ffmpeg_conversion_makes_a_smaller_verified_file() {
    let sandbox = Sandbox::new("ffmpeg");
    let before = sandbox.original.len() as u64;
    let ffmpeg = find_ffmpeg().expect("ffmpeg が見つかりません");
    let mut converter = Converter::new(Some(Tool::ffmpeg(ffmpeg))).with_poll(Duration::ZERO);
    let started = std::time::Instant::now();
    let log = sandbox.run_until_idle(&mut converter);
    println!("{log:?} {:?}", started.elapsed());
    assert_eq!(sandbox.conversion().quality, Quality::Converted, "{log:?}");
    let after = std::fs::metadata(&sandbox.video).unwrap().len();
    assert!(after < before / 4, "{before} -> {after}");
    assert_eq!(sandbox.temp_files(), 0);
}

#[test]
#[ignore = "TFT_SAMPLE_MP4（2 分以上）と ffmpeg（NVENC）が必要"]
fn interrupted_conversion_resumes_and_keeps_every_frame() {
    let sandbox = Sandbox::new("resume");
    let tool = Tool::ffmpeg(find_ffmpeg().expect("ffmpeg が見つかりません"));
    let source = (tool.probe)(&sandbox.video).unwrap();
    let total = part_starts(&source.frames).len();
    assert!(total >= 2, "2 分以上の mp4 が必要です");
    let mut converter = Converter::new(Some(tool)).with_poll(Duration::ZERO);
    let first = parts_dir(&sandbox.video).join(part_name(0));
    for _ in 0..12_000 {
        converter.tick(&sandbox.context(false));
        if first.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // 2 つ目の途中で試合が始まり、アプリも起動し直した
    std::thread::sleep(Duration::from_secs(1));
    println!("{:?}", converter.tick(&sandbox.context(true)));
    assert!(sandbox.untouched());
    let kept = std::fs::metadata(&first).unwrap().modified().unwrap();
    clean_up(&sandbox.dir).unwrap();
    assert_eq!(std::fs::metadata(&first).unwrap().modified().unwrap(), kept);
    let tool = Tool::ffmpeg(find_ffmpeg().unwrap());
    let mut converter = Converter::new(Some(tool)).with_poll(Duration::ZERO);
    let log = sandbox.run_until_idle(&mut converter);
    println!("{log:?}");
    assert!(log.iter().any(|l| l.contains("続きから")), "{log:?}");
    assert_eq!(sandbox.conversion().quality, Quality::Converted, "{log:?}");
    let tool = Tool::ffmpeg(find_ffmpeg().unwrap());
    let converted = (tool.probe)(&sandbox.video).unwrap();
    check_packets(&source.frames, &converted.frames, 0.0).unwrap();
    check_audio(&source.audio, &converted.audio).unwrap();
    assert_eq!(sandbox.temp_files(), 0);
}
