#![windows_subsystem = "windows"]

mod audio;
mod log_watch;
mod recorder;
mod session_end;
mod timeline;
mod win;

use log_watch::{LogTail, MatchEvent};
use recorder::{Recorder, Summary, Warning};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tft_recorder::analysis_queue::AnalysisQueue;
use tft_recorder::config::Config;
use tft_recorder::convert::{self, Context, Converter, Tool};
use tft_recorder::signals::Resident;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{
    NIF_INFO, NIIF_WARNING, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, GetSystemMetrics, MB_ICONERROR, MB_OK, MSG, MessageBoxW,
    PostQuitMessage, SM_CXSMICON, SetTimer, TranslateMessage, WM_TIMER,
};
use windows::core::{HSTRING, w};

const TFT_EXE: &str = "TFTClient-Win64-Shipping.exe";
const SLOW_CHECK: Duration = Duration::from_secs(5);
/// 録画に失敗してからやり直すまでの時間。続けて失敗するたびに倍にする
const RETRY_FIRST: Duration = Duration::from_secs(15);
const RETRY_LONGEST: Duration = Duration::from_secs(120);
/// 起動直後はログの入れ替え中で、無いことがある
const LOG_GRACE: Duration = Duration::from_secs(60);
const UNREADABLE_LOG: &str = "TFT のログを読めません";
const NO_LOG: &str = "TFT のログが見つからず、試合の始まりが分かりません";
const PLAYER_EXE: &str = "tft-player.exe";
/// tray-icon がアイコンに付ける番号は公開されていないので、通知を出すときにこの範囲を順に試す
const TRAY_UIDS: std::ops::RangeInclusive<u32> = 1..=4;
const GB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Waiting,
    Recording,
    Error(String),
    Exited,
}

struct Shared {
    config: Config,
    /// これから通知すること
    notices: Vec<Warning>,
    status: Status,
    quit: bool,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Logger(PathBuf);

impl Logger {
    fn write(&self, message: &str) {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let (h, m, s) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
        let line = format!("{h:02}:{m:02}:{s:02} UTC {message}\n");
        let result = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)
            .and_then(|mut f| f.write_all(line.as_bytes()));
        if let Err(e) = result {
            eprintln!("ログに書けません: {e}: {line}");
        }
    }
}

/// 録画に失敗したとき、いつやり直すか。
struct Retry {
    at: Option<Instant>,
    wait: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            at: None,
            wait: RETRY_FIRST,
        }
    }
}

impl Retry {
    fn ready(&self, now: Instant) -> bool {
        self.at.is_none_or(|at| now >= at)
    }

    /// 始めるたびに呼ぶ。次に始められる時刻を先へ延ばす。
    fn started(&mut self, now: Instant) {
        self.at = Some(now + self.wait);
        self.wait = (self.wait * 2).min(RETRY_LONGEST);
    }
}

struct Worker {
    shared: Arc<Mutex<Shared>>,
    logger: Logger,
    tail: LogTail,
    in_match: bool,
    /// TFT が動いているのにログが無い状態が始まった時刻
    log_missing_since: Option<Instant>,
    retry: Retry,
    /// 最後にログへ書いた失敗。同じ失敗を毎秒書かないために覚えておく
    last_error: Option<String>,
    /// この試合（または試合の合間）で、失敗をもう通知したか
    notified: bool,
    recorder: Option<Recorder>,
    /// 録画中のファイルの保存先。途中で設定が変わっても、空き容量はこちらを見る
    recording_dir: PathBuf,
    /// TFT が起動しているか。閉じている間だけ変換する設定のときに調べる
    game_open: bool,
    last_game_check: Option<Instant>,
    /// 解析が終わったらプレイヤーを開く
    open_player_next: bool,
    app_dir: PathBuf,
    /// 録画が終わったあとの解析（別プロセス）
    analyses: AnalysisQueue,
    /// 古い録画の変換
    converter: Converter,
}

impl Worker {
    fn run(mut self) {
        let mut last_slow_check: Option<Instant> = None;
        loop {
            let was_in_match = self.in_match;
            match self.tail.poll() {
                Ok(Some(event)) => self.in_match = event == MatchEvent::Started,
                Ok(None) => self.recovered(UNREADABLE_LOG),
                Err(e) => self.fail(format!("{UNREADABLE_LOG}: {e}")),
            }
            if last_slow_check.is_none_or(|t| t.elapsed() >= SLOW_CHECK) {
                last_slow_check = Some(Instant::now());
                if self.in_match {
                    self.check_environment();
                } else {
                    self.check_log();
                }
            }
            if let Some(warning) = self.recorder.as_ref().and_then(Recorder::warning) {
                self.logger
                    .write(&format!("{}: {}", warning.title, warning.message));
                lock(&self.shared).notices.push(warning);
            }
            if self.in_match != was_in_match {
                self.notified = false;
                self.last_error = None;
            }
            if self.in_match && !was_in_match {
                self.retry = Retry::default();
                // 前の試合の失敗を、今の試合の状態として見せ続けない
                let mut shared = lock(&self.shared);
                if matches!(shared.status, Status::Error(_)) {
                    shared.status = Status::Waiting;
                }
            }

            let (config, quit) = {
                let shared = lock(&self.shared);
                (shared.config.clone(), shared.quit)
            };
            let wanted = self.in_match && config.enabled && !quit;
            if wanted && self.recorder.is_none() && self.retry.ready(Instant::now()) {
                self.retry.started(Instant::now());
                self.start(&config);
            } else if !wanted && let Some(recorder) = self.recorder.take() {
                self.stop(recorder);
            }
            if !config.enabled {
                // 手動で切って入れ直したら、同じ試合でも録画を再開できるようにする
                self.retry = Retry::default();
            }
            self.follow_up(&config, quit);
            if quit {
                if let Some(message) = self.converter.cancel() {
                    self.logger.write(&message);
                }
                lock(&self.shared).status = Status::Exited;
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// 解析と変換を進める。どちらも、試合中は動かさない。
    fn follow_up(&mut self, config: &Config, quit: bool) {
        if config.convert_old
            && config.convert_only_when_closed
            && self
                .last_game_check
                .is_none_or(|t| t.elapsed() >= SLOW_CHECK)
        {
            self.last_game_check = Some(Instant::now());
            // 調べられないときは変換しない側に倒す
            self.game_open = win::find_process(TFT_EXE).map_or(true, |pid| pid.is_some());
        }
        let allowed = !(config.convert_only_when_closed && self.game_open);
        let in_match = self.in_match || quit;
        let mut messages = self.analyses.tick(in_match);
        let context = Context {
            dir: &config.output_dir,
            enabled: config.convert_old && allowed,
            keep_recent: config.keep_recent,
            kbps: config.convert_kbps,
            in_match,
            analyzing: self.analyses.busy(),
        };
        messages.extend(self.converter.tick(&context));
        for message in messages {
            self.logger.write(&message);
        }
        if self.open_player_next && !in_match && !self.analyses.busy() {
            self.open_player_next = false;
            if config.open_after_match
                && let Err(e) = open_player(&self.app_dir, &[])
            {
                self.logger.write(&format!("エラー: {e}"));
            }
        }
    }

    /// ログの置き場所が変わると試合の始まりに気づけないので、待ち続けずに知らせる。
    fn check_log(&mut self) {
        let missing = lock(&self.shared).config.enabled
            && !self.tail.exists()
            && matches!(win::find_process(TFT_EXE), Ok(Some(_pid)));
        if !missing {
            // 知らせたあとでログができたら、試合待ちに戻す
            if self.log_missing_since.take().is_some() {
                self.recovered(NO_LOG);
            }
            return;
        }
        let since = *self.log_missing_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= LOG_GRACE {
            self.fail(NO_LOG.into());
        }
    }

    /// `problem` で始まる失敗を表示していたら、試合待ちに戻す。
    fn recovered(&self, problem: &str) {
        let mut shared = lock(&self.shared);
        if matches!(&shared.status, Status::Error(e) if e.starts_with(problem)) {
            shared.status = Status::Waiting;
        }
    }

    fn check_environment(&mut self) {
        // クライアントが落ちると終了の行が残らないので、プロセスの有無でも試合終了とみなす
        match win::find_process(TFT_EXE) {
            Ok(pid) => self.in_match = pid.is_some(),
            Err(e) => self.fail(e),
        }
        if let Some(recorder) = self.recorder.take_if(|r| r.finished()) {
            self.stop(recorder);
        }
        if self.recorder.is_none() {
            return;
        }
        let min_free_gb = lock(&self.shared).config.min_free_gb;
        if let Err(e) = check_space(&self.recording_dir, min_free_gb) {
            if let Some(recorder) = self.recorder.take() {
                self.stop(recorder);
            }
            self.fail(e);
        }
    }

    fn start(&mut self, config: &Config) {
        let started = Instant::now();
        let result = std::fs::create_dir_all(&config.output_dir)
            .map_err(|e| format!("保存先 {} を作れません: {e}", config.output_dir.display()))
            .and_then(|()| check_space(&config.output_dir, config.min_free_gb))
            .and_then(|()| win::find_process(TFT_EXE))
            .and_then(|pid| pid.ok_or_else(|| "TFT が起動していません".into()))
            .and_then(|pid| Recorder::start(config, pid));
        match result {
            Ok(recorder) => {
                self.logger.write(&format!(
                    "録画開始 (準備 {:.1} 秒)",
                    started.elapsed().as_secs_f32()
                ));
                self.recorder = Some(recorder);
                self.recording_dir = config.output_dir.clone();
                self.last_error = None;
                lock(&self.shared).status = Status::Recording;
            }
            Err(e) => self.fail(e),
        }
    }

    fn stop(&mut self, recorder: Recorder) {
        match recorder.stop() {
            Ok(summary) => {
                self.logger
                    .write(&format!("録画終了 {}", describe(&summary)));
                self.analyses.enqueue(summary.path.clone());
                self.open_player_next = true;
                match summary.failure {
                    Some(e) => self.fail(format!("録画が途中で止まりました: {e}")),
                    None => lock(&self.shared).status = Status::Waiting,
                }
            }
            Err(e) => self.fail(e),
        }
    }

    fn fail(&mut self, message: String) {
        if self.last_error.as_ref() != Some(&message) {
            self.logger.write(&format!("エラー: {message}"));
            self.last_error = Some(message.clone());
        }
        // 録画そのものは続いているので、「録画中」の表示は変えない
        if self.recorder.is_some() {
            return;
        }
        let mut shared = lock(&self.shared);
        shared.status = Status::Error(message.clone());
        if !self.notified {
            self.notified = true;
            shared.notices.push(Warning {
                title: "TFT を録画できません",
                message,
            });
        }
    }
}

fn describe(summary: &Summary) -> String {
    format!(
        "{} ({:.1} 秒, {} 枚, 欠落 {} 枚, 時刻重複 {} 枚)",
        summary.path.display(),
        summary.seconds,
        summary.frames,
        summary.dropped,
        summary.stale
    )
}

fn check_space(dir: &Path, min_free_gb: u64) -> Result<(), String> {
    let free = tft_recorder::disk::free_bytes(dir)? / GB;
    if free < min_free_gb {
        return Err(format!(
            "空き容量が {free}GB で下限 {min_free_gb}GB を下回ったため録画しません"
        ));
    }
    Ok(())
}

/// build.rs で埋め込んだアイコンの番号
fn icon(status: &Status) -> Result<Icon, String> {
    let ordinal = match status {
        Status::Waiting | Status::Exited => 2,
        Status::Recording => 3,
        Status::Error(_) => 4,
    };
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) } as u32;
    Icon::from_resource(ordinal, Some((size, size)))
        .map_err(|e| format!("アイコンを読めません: {e}"))
}

/// トレイのアイコンから Windows の通知を出す。アイコンを隠している間は出せない。
fn notify(tray: &TrayIcon, title: &str, message: &str) -> Result<(), String> {
    fn fill(to: &mut [u16], text: &str) {
        // 末尾の 0 を残し、長い文は切る
        let room = to.len() - 1;
        for (slot, unit) in to[..room].iter_mut().zip(text.encode_utf16()) {
            *slot = unit;
        }
    }
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(tray.window_handle().cast()),
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_WARNING,
        ..Default::default()
    };
    fill(&mut data.szInfoTitle, title);
    fill(&mut data.szInfo, message);
    let shown = TRAY_UIDS.into_iter().any(|id| {
        data.uID = id;
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool()
    });
    if shown {
        Ok(())
    } else {
        Err("通知を出せません".into())
    }
}

fn show_status(tray: &TrayIcon, status: &Status) -> Result<(), String> {
    let text = match status {
        Status::Waiting | Status::Exited => "TFT 自動録画: 試合待ち".to_owned(),
        Status::Recording => "TFT 自動録画: 録画中".to_owned(),
        // Windows のツールチップは 127 文字まで
        Status::Error(e) => format!("TFT 自動録画: {e}").chars().take(120).collect(),
    };
    tray.set_tooltip(Some(text))
        .and_then(|()| tray.set_icon(Some(icon(status).map_err(std::io::Error::other)?)))
        .map_err(|e| format!("トレイ表示を更新できません: {e}"))
}

/// 同じ場所の tft-player.exe を起動する（多重起動はプレイヤー側が防ぐ）。
fn open_player(app_dir: &Path, args: &[&str]) -> Result<(), String> {
    let player = app_dir.join(PLAYER_EXE);
    std::process::Command::new(&player)
        .args(args)
        .spawn()
        .map(drop)
        .map_err(|e| format!("{} を起動できません: {e}", player.display()))
}

fn run(app_dir: &Path, logger: &Logger) -> Result<(), String> {
    let config_path = app_dir.join("config.toml");
    let config = Config::load(&config_path)?;
    // 前回の作りかけの変換ファイルと「変換中」の印を片付ける
    if let Err(e) = convert::clean_up(&config.output_dir) {
        logger.write(&format!("エラー: 変換の後始末に失敗しました: {e}"));
    }
    let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA が未設定です")?;
    let log_path = PathBuf::from(local).join("TFT/Saved/Logs/TFT.log");

    let enabled = CheckMenuItem::new("試合を自動録画", true, config.enabled, None);
    let microphone = CheckMenuItem::new(
        "マイクも録音（次の録画から）",
        true,
        config.microphone,
        None,
    );
    let watch = MenuItem::new("録画を見る", true, None);
    let settings = MenuItem::new("設定", true, None);
    let open = MenuItem::new("保存先を開く", true, None);
    let quit = MenuItem::new("終了", true, None);
    let menu = Menu::with_items(&[
        &enabled,
        &microphone,
        &watch,
        &open,
        &settings,
        &PredefinedMenuItem::separator(),
        &quit,
    ])
    .map_err(|e| format!("メニューを作れません: {e}"))?;

    let resident = Resident::new()?;
    let tray_visible = config.tray_icon;
    let shared = Arc::new(Mutex::new(Shared {
        config,
        notices: Vec::new(),
        status: Status::Waiting,
        quit: false,
    }));
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon(&Status::Waiting)?)
        .build()
        .map_err(|e| format!("トレイに表示できません: {e}"))?;
    let mut shown = Status::Waiting;
    // サインイン直後はタスクバーの準備ができておらず、失敗することがある。録画は始めて、表示はあとでやり直す
    let mut outdated = false;
    let prepared = match tray_visible {
        true => show_status(&tray, &shown),
        false => tray
            .set_visible(false)
            .map_err(|e| format!("トレイ表示を更新できません: {e}")),
    };
    if let Err(e) = prepared {
        logger.write(&format!("エラー: {e}"));
        outdated = true;
    }

    let worker = Worker {
        shared: Arc::clone(&shared),
        logger: Logger(logger.0.clone()),
        tail: LogTail::new(log_path),
        in_match: false,
        log_missing_since: None,
        retry: Retry::default(),
        last_error: None,
        notified: false,
        recorder: None,
        recording_dir: PathBuf::new(),
        game_open: false,
        last_game_check: None,
        open_player_next: false,
        app_dir: app_dir.to_owned(),
        analyses: AnalysisQueue::with_player(app_dir.join(PLAYER_EXE)),
        converter: Converter::new(convert::find_ffmpeg().map(Tool::ffmpeg)),
    };
    std::thread::spawn(move || worker.run());
    if let Err(e) = session_end::watch(Arc::clone(&shared)) {
        logger.write(&format!("エラー: {e}"));
    }

    unsafe { SetTimer(None, 0, 500, None) };
    let mut stamp = modified(&config_path);
    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == *quit.id() {
                // 録画中なら確定を待つ。実際の終了は Status::Exited を見て行う
                lock(&shared).quit = true;
            } else if event.id == *watch.id() || event.id == *settings.id() {
                let args: &[&str] = if event.id == *settings.id() {
                    &["--settings"]
                } else {
                    &[]
                };
                if let Err(e) = open_player(app_dir, args) {
                    logger.write(&format!("エラー: {e}"));
                }
            } else if event.id == *open.id() {
                let dir = lock(&shared).config.output_dir.clone();
                let opened = std::fs::create_dir_all(&dir)
                    .and_then(|()| std::process::Command::new("explorer").arg(&dir).spawn());
                if let Err(e) = opened {
                    logger.write(&format!("エラー: 保存先を開けません: {e}"));
                }
            } else {
                // 読み直して変えるので、プレイヤーの設定画面で保存した値は消えない
                let saved = Config::update(&config_path, |c| {
                    c.enabled = enabled.is_checked();
                    c.microphone = microphone.is_checked();
                });
                match saved {
                    Ok(config) => lock(&shared).config = config,
                    Err(e) => logger.write(&format!("エラー: {e}")),
                }
            }
        }
        if message.message == WM_TIMER {
            if resident.quit_requested() {
                lock(&shared).quit = true;
            }
            let now = modified(&config_path);
            if now != stamp {
                stamp = now;
                match Config::load(&config_path) {
                    Ok(config) => {
                        enabled.set_checked(config.enabled);
                        microphone.set_checked(config.microphone);
                        let before = std::mem::replace(&mut lock(&shared).config, config.clone());
                        if before.tray_icon != config.tray_icon {
                            let changed = tray
                                .set_visible(config.tray_icon)
                                .map_err(|e| format!("トレイ表示を更新できません: {e}"))
                                .and_then(|()| match config.tray_icon {
                                    // 隠している間に変わった状態を反映する
                                    true => show_status(&tray, &shown),
                                    false => Ok(()),
                                });
                            if let Err(e) = changed {
                                logger.write(&format!("エラー: {e}"));
                            }
                        }
                        if before != config {
                            logger.write("設定を読み直しました");
                        }
                    }
                    Err(e) => logger.write(&format!("エラー: 前の設定のまま続けます: {e}")),
                }
            }
            let (status, config, notices) = {
                let mut shared = lock(&shared);
                let notices = std::mem::take(&mut shared.notices);
                (shared.status.clone(), shared.config.clone(), notices)
            };
            if status == Status::Exited {
                unsafe { PostQuitMessage(0) };
            } else if status != shown || outdated {
                resident.set_recording(status == Status::Recording);
                // アイコンを隠している間は、更新も通知もできない（どちらも失敗が返る）
                let result = match config.tray_icon {
                    true => show_status(&tray, &status),
                    false => Ok(()),
                };
                if let Err(e) = &result
                    && !outdated
                {
                    logger.write(&format!("エラー: {e}"));
                }
                outdated = result.is_err();
                shown = status;
            }
            if config.tray_icon && config.notify_errors {
                for notice in notices {
                    if let Err(e) = notify(&tray, notice.title, &notice.message) {
                        logger.write(&format!("エラー: {e}"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// 設定ファイルの更新時刻。読めないときは None。
fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// `--test exe名 秒数`: 試合を待たずに録画経路だけを確かめる。
fn test_recording(app_dir: &Path, exe_name: &str, seconds: u64) -> Result<String, String> {
    let config = Config::load(&app_dir.join("config.toml"))?;
    std::fs::create_dir_all(&config.output_dir).map_err(|e| format!("保存先を作れません: {e}"))?;
    let pid = win::find_process(exe_name)?.ok_or("対象のプロセスが見つかりません")?;
    let started = Instant::now();
    let recorder = Recorder::start(&config, pid)?;
    let boot = started.elapsed().as_secs_f32();
    std::thread::sleep(Duration::from_secs(seconds));
    let stopping = Instant::now();
    let summary = recorder.stop()?;
    if let Some(e) = summary.failure {
        return Err(e);
    }
    Ok(format!(
        "試験録画 {} 準備 {boot:.1} 秒, 停止 {:.1} 秒",
        describe(&summary),
        stopping.elapsed().as_secs_f32()
    ))
}

fn show_error(message: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            w!("TFT 自動録画"),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn main() {
    let exe = std::env::current_exe().unwrap_or_default();
    let app_dir = exe.parent().unwrap_or(Path::new(".")).to_owned();
    let logger = Logger(app_dir.join("tft-recorder.log"));
    if !win::acquire_single_instance() {
        // トレイのアイコンを隠していても、もう一度起動すればプレイヤーと設定を開ける
        logger.write("既に起動しているため、プレイヤーを開いて終了します");
        if let Err(e) = open_player(&app_dir, &[]) {
            logger.write(&format!("エラー: {e}"));
        }
        return;
    }
    // 表示倍率が 100% 以外でも、ウィンドウの大きさを実際の画素数で受け取る
    if let Err(e) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        logger.write(&format!("表示倍率の設定に失敗しました: {e}"));
    }
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some("--test") => args
            .get(2)
            .zip(args.get(3).and_then(|s| s.parse().ok()))
            .ok_or_else(|| "--test には exe 名と秒数が必要です".to_owned())
            .and_then(|(exe_name, seconds)| test_recording(&app_dir, exe_name, seconds))
            .map(|message| logger.write(&message)),
        _ => run(&app_dir, &logger),
    };
    if let Err(e) = result {
        logger.write(&format!("エラー: {e}"));
        // exe の隣に書けない場所では記録も残らないので、画面で知らせる
        if args.len() == 1 {
            show_error(&format!("録画アプリを始められません。\n\n{e}"));
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_recording_is_retried_with_growing_waits() {
        let mut retry = Retry::default();
        let mut now = Instant::now();
        let mut waits = Vec::new();
        for _ in 0..5 {
            assert!(retry.ready(now));
            retry.started(now);
            let next = retry.at.unwrap();
            assert!(!retry.ready(next - Duration::from_millis(1)));
            waits.push((next - now).as_secs());
            now = next;
        }
        assert_eq!(waits, [15, 30, 60, 120, 120]);
    }
}
