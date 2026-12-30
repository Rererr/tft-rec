//! 録画の再生と目印の確認をする画面。常駐側（tft-recorder）を軽く保つため、別の実行ファイルにしている。
//! `--analyze <mp4>` は画面を出さずに解析だけをする。

#![windows_subsystem = "windows"]

mod clips;
mod jobs;
mod server;
mod settings;
mod shots;
mod trash;

use serde::Deserialize;
use server::{OnSaved, Server, is_valid_name};
use settings::Settings;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tao::dpi::{LogicalSize, PhysicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::{
    EventLoopBuilderExtWindows, IconExtWindows, WindowBuilderExtWindows, WindowExtWindows,
};
use tao::window::{Fullscreen, Icon, WindowBuilder};
use tft_recorder::analyze::{Environment, analyze};
use tft_recorder::marks::{self, Loaded, Status};
use tft_recorder::signals;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, IDLE_PRIORITY_CLASS, SetPriorityClass,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetSystemMetrics, IsIconic, MB_ICONERROR, MB_OK, MSG, MessageBoxW, PostMessageW,
    SM_CXICON, SM_CXSMICON, SW_RESTORE, SYSTEM_METRICS_INDEX, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, w};
use wry::WebViewBuilderExtWindows;
use wry::{WebContext, WebViewBuilder};

const TITLE: &str = "TFT 録画";
/// 開いている窓を探すための名前。題名で探すと、エクスプローラーが持つ同じ題名の隠し窓に当たる
const WINDOW_CLASS: &str = "TftPlayerWindow";
/// 再生中の動画を、別のプロセスが置き換えたり消したりできないように開いておくときの共有指定（読み取りだけ許す）
const SHARE_READ: u32 = 1;
const HOST: &str = "http://tft.localhost/";

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Command {
    Analyze { name: String },
    AnalyzeAll,
    Reveal { name: Option<String> },
    RevealClip { name: Option<String> },
    Skip { name: String, value: bool },
    Hold { name: String },
    Release,
    Fullscreen { on: bool },
}

enum UserEvent {
    Fullscreen(bool),
    /// タスクバーに出すか
    Taskbar(bool),
    ShowSettings,
}

/// build.rs で埋め込んだアイコン。`metric` は Windows が使う大きさ
fn icon(metric: SYSTEM_METRICS_INDEX) -> Option<Icon> {
    let size = unsafe { GetSystemMetrics(metric) } as u32;
    Icon::from_resource(1, Some(PhysicalSize::new(size, size))).ok()
}

fn fail_dialog(message: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            &HSTRING::from(TITLE),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// 解析済みの録画の数を数えず、未解析のものだけを返す。
fn unanalyzed(dir: &Path) -> Vec<String> {
    tft_recorder::library::list(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| !matches!(&e.analysis, tft_recorder::library::Analysis::Done(m) if m.status == Status::Done))
        .map(|e| e.name)
        .collect()
}

fn reveal(dir: &Path, name: Option<&str>) -> Result<(), String> {
    let mut command = std::process::Command::new("explorer");
    match name {
        Some(name) => {
            command.raw_arg(format!("/select,\"{}\"", dir.join(name).display()));
        }
        None => {
            command.arg(dir);
        }
    }
    command
        .spawn()
        .map(drop)
        .map_err(|e| format!("エクスプローラーを開けません: {e}"))
}

fn set_skip(dir: &Path, name: &str, value: bool) -> Result<(), String> {
    let video = dir.join(name);
    let Loaded::Ok(mut found) = marks::load(&video) else {
        return Err(format!(
            "{name} は解析が済んでいないので、変換しない印を付けられません"
        ));
    };
    found.conversion.skip = value;
    marks::save(&video, &found)
}

struct App {
    server: Server,
    /// 再生中の動画。開いている間は他のプロセスが置き換えられない
    held: Mutex<Option<std::fs::File>>,
}

impl App {
    fn command(&self, command: Command, proxy: &EventLoopProxy<UserEvent>) -> Result<(), String> {
        let dir = &self.server.dir();
        let named = |name: &str| {
            if is_valid_name(name) {
                Ok(())
            } else {
                Err(format!("録画の名前が正しくありません: {name}"))
            }
        };
        match command {
            Command::Analyze { name } => {
                named(&name)?;
                self.server.jobs.enqueue(dir.join(name));
            }
            Command::AnalyzeAll => unanalyzed(dir)
                .iter()
                .for_each(|n| self.server.jobs.enqueue(dir.join(n))),
            Command::Reveal { name } => {
                if let Some(name) = &name {
                    named(name)?;
                }
                reveal(dir, name.as_deref())?;
            }
            Command::RevealClip { name } => {
                if let Some(name) = name.as_deref().filter(|n| !clips::is_clip_name(n)) {
                    return Err(format!("クリップの名前が正しくありません: {name}"));
                }
                reveal(&clips::folder(dir), name.as_deref())?;
            }
            Command::Skip { name, value } => {
                named(&name)?;
                set_skip(dir, &name, value)?;
            }
            Command::Hold { name } => {
                named(&name)?;
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(SHARE_READ)
                    .open(dir.join(&name))
                    .map_err(|e| format!("{name} を開けません: {e}"))?;
                *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some(file);
            }
            Command::Release => *self.held.lock().unwrap_or_else(PoisonError::into_inner) = None,
            Command::Fullscreen { on } => {
                let _ = proxy.send_event(UserEvent::Fullscreen(on));
            }
        }
        Ok(())
    }
}

/// ERROR_INVALID_STATE。同じデータフォルダーを別の起動設定で開いている WebView2 が残っているときに返る。
const HRESULT_INVALID_STATE: u32 = 0x8007_139F;

/// 画面を作れなかった理由を、ランタイムが無い場合とそれ以外で書き分ける。
fn describe_webview_error(error: &wry::Error) -> String {
    let version = match wry::webview_version() {
        Ok(version) => version,
        Err(e) => return format!("WebView2 ランタイムが見つかりません: {e}"),
    };
    let hint = match error {
        wry::Error::WebView2Error(webview2_com::Error::WindowsError(e))
            if e.code().0 as u32 == HRESULT_INVALID_STATE =>
        {
            "\n同じデータフォルダーを別の設定で開いている WebView2 が動いています。\
             それを使っているプログラムを閉じてから開き直してください。"
        }
        _ => "",
    };
    format!("画面を作れません（WebView2 {version}）: {error}{hint}")
}

fn run_gui(app_dir: &Path, show_settings: bool) -> Result<(), String> {
    let settings = Settings::new(app_dir.to_owned());
    let config = settings.load()?;

    let mut builder = EventLoopBuilder::<UserEvent>::with_user_event();
    let message_proxy = Arc::new(OnceLock::<EventLoopProxy<UserEvent>>::new());
    let show_message = signals::show_settings_message();
    builder.with_msg_hook({
        let proxy = Arc::clone(&message_proxy);
        move |message| {
            let message = unsafe { &*message.cast::<MSG>() };
            let ours = message.message == show_message;
            if ours && let Some(proxy) = proxy.get() {
                let _ = proxy.send_event(UserEvent::ShowSettings);
            }
            ours
        }
    });
    let event_loop = builder.build();
    let proxy = event_loop.create_proxy();
    let _ = message_proxy.set(proxy.clone());

    let on_saved: OnSaved = {
        let proxy = proxy.clone();
        Arc::new(move |config| {
            let _ = proxy.send_event(UserEvent::Taskbar(config.taskbar));
        })
    };
    let server = Server::new(config.output_dir, settings, on_saved);
    let clips = server.clips.clone();
    let app = Arc::new(App {
        server: server.clone(),
        held: Mutex::new(None),
    });

    let window = WindowBuilder::new()
        .with_title(TITLE)
        .with_inner_size(LogicalSize::new(1360.0, 860.0))
        .with_window_classname(WINDOW_CLASS)
        .with_window_icon(icon(SM_CXSMICON))
        .with_taskbar_icon(icon(SM_CXICON))
        .with_skip_taskbar(!config.taskbar)
        .build(&event_loop)
        .map_err(|e| format!("ウィンドウを作れません: {e}"))?;
    let _ = server.window.set(window.hwnd());
    let data = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA が未設定です")?)
        .join("tft-recorder/webview2");
    let mut context = WebContext::new(Some(data));
    let handler = Arc::clone(&app);
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_asynchronous_custom_protocol("tft".into(), move |_, request, responder| {
            let server = server.clone();
            // 動画の読み出しで画面の処理を止めないよう、要求ごとに別スレッドで答える
            std::thread::spawn(move || {
                let response = server.handle(&request);
                responder.respond(response);
            });
        })
        .with_ipc_handler(move |request| {
            let body = request.into_body();
            let result = serde_json::from_str::<Command>(&body)
                .map_err(|e| format!("画面からの指示を読めません: {e}"))
                .and_then(|command| handler.command(command, &proxy));
            if let Err(e) = result {
                fail_dialog(&e);
            }
        })
        // 再読み込みされると、開いている録画や未保存の設定が失われる
        .with_browser_accelerator_keys(false)
        .with_default_context_menus(false)
        .with_navigation_handler(|url| url.starts_with(HOST))
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_url(if show_settings {
            format!("{HOST}#settings")
        } else {
            HOST.to_owned()
        })
        .build(&window)
        .map_err(|e| describe_webview_error(&e))?;

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // 作りかけのクリップの ffmpeg を残さない
                clips.cancel();
                *flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::Fullscreen(on)) => {
                window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
            }
            Event::UserEvent(UserEvent::Taskbar(on)) => {
                if let Err(e) = window.set_skip_taskbar(!on) {
                    fail_dialog(&format!("タスクバーの表示を変えられません: {e}"));
                }
            }
            Event::UserEvent(UserEvent::ShowSettings) => {
                if let Err(e) = webview.evaluate_script("openSettings()") {
                    fail_dialog(&format!("設定画面を開けません: {e}"));
                }
            }
            _ => {}
        }
    });
}

/// `--analyze <mp4>`。結果は標準出力にも出す。失敗の目印が書かれたときも終了コードは 1。
fn run_analyze(path: &Path) -> Result<(), String> {
    // 順番を待つ間に消された録画。解析すると、失敗の目印だけが残ってしまう
    if !path.exists() {
        println!("{} は消されています", path.display());
        return Ok(());
    }
    // この解析は急がない。録画や他のアプリを邪魔しないよう、最低の優先度で動かす
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), IDLE_PRIORITY_CLASS) };
    let env = Environment::from_system()?;
    let marks = analyze(path, &env, &mut |_, _| {})?;
    if marks.status == Status::Failed {
        return Err(format!(
            "{} の解析に失敗しました: {}",
            path.display(),
            marks.note.unwrap_or_default()
        ));
    }
    println!(
        "{}: ラウンド {}、オーグメント {}、敗北 {}、順位 {}",
        path.display(),
        marks.rounds.len(),
        marks.augments.len(),
        marks.defeats(),
        marks.rank.map_or("不明".to_owned(), |r| r.to_string())
    );
    if let Some(note) = marks.note {
        println!("注意: {note}");
    }
    Ok(())
}

fn focus_existing(show_settings: bool) {
    unsafe {
        if let Ok(window) = FindWindowW(&HSTRING::from(WINDOW_CLASS), None)
            && !window.is_invalid()
        {
            // 最大化している窓を元の大きさに戻さないよう、最小化のときだけ戻す
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            let _ = SetForegroundWindow(window);
            if show_settings {
                let _ = PostMessageW(
                    Some(window),
                    signals::show_settings_message(),
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

fn main() {
    let exe = std::env::current_exe().unwrap_or_default();
    let app_dir = exe.parent().unwrap_or(Path::new(".")).to_owned();
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--analyze") {
        // 端末から起動されたときだけ、標準出力が端末に出る
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        let result = args
            .get(2)
            .ok_or_else(|| "--analyze には動画のパスが必要です".to_owned())
            .and_then(|path| run_analyze(Path::new(path)));
        if let Err(e) = result {
            eprintln!("エラー: {e}");
            std::process::exit(1);
        }
        return;
    }

    let show_settings = args.iter().any(|a| a == "--settings");
    let already = unsafe {
        let _ = CreateMutexW(None, false, w!("Local\\tft-player"));
        GetLastError() == ERROR_ALREADY_EXISTS
    };
    if already {
        focus_existing(show_settings);
        return;
    }
    if let Err(e) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        eprintln!("表示倍率の設定に失敗しました: {e}");
    }
    if let Err(e) = run_gui(&app_dir, show_settings) {
        fail_dialog(&e);
        std::process::exit(1);
    }
}
