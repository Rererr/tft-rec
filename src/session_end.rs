//! シャットダウンやサインアウトの知らせを受けて、録画中のファイルを閉じる。
//! 閉じないまま終わらされると、MP4 は再生できない。

use crate::{Shared, Status, lock};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::ShutdownBlockReasonCreate;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassW, WINDOW_EX_STYLE, WM_ENDSESSION,
    WM_QUERYENDSESSION, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::w;

/// これより長くかかるときは、Windows の終了を優先する
const LONGEST: Duration = Duration::from_secs(15);

static SHARED: OnceLock<Arc<Mutex<Shared>>> = OnceLock::new();

/// 知らせを受ける、見えない窓を作る。メッセージを回しているスレッドから 1 回だけ呼ぶ。
pub fn watch(shared: Arc<Mutex<Shared>>) -> Result<HWND, String> {
    let _ = SHARED.set(shared);
    let create = || -> windows::core::Result<HWND> {
        unsafe {
            let module = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(handle),
                hInstance: module,
                lpszClassName: w!("tft-recorder-session"),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(windows::core::Error::from_win32());
            }
            // メッセージ専用の窓には、終了の知らせが届かない
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("TFT 自動録画"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module),
                None,
            )
        }
    };
    create().map_err(|e| format!("Windows の終了を受け取れません: {e}"))
}

unsafe extern "system" fn handle(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match (message, SHARED.get()) {
        (WM_QUERYENDSESSION, Some(shared)) => {
            if lock(shared).status == Status::Recording {
                // 理由を出しておくと、Windows は閉じ終わるまで待つ
                let _ = unsafe {
                    ShutdownBlockReasonCreate(window, w!("録画を保存しています"))
                };
            }
            LRESULT(1)
        }
        (WM_ENDSESSION, Some(shared)) if wparam.0 != 0 => {
            lock(shared).quit = true;
            let started = Instant::now();
            while lock(shared).status != Status::Exited && started.elapsed() < LONGEST {
                std::thread::sleep(Duration::from_millis(50));
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tft_recorder::config::Config;
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    #[test]
    fn shutdown_waits_until_the_recording_is_closed() {
        let shared = Arc::new(Mutex::new(Shared {
            config: Config::default(),
            notices: Vec::new(),
            status: Status::Recording,
            quit: false,
        }));
        let window = watch(Arc::clone(&shared)).unwrap();
        let send = |message, wparam| unsafe {
            SendMessageW(window, message, Some(WPARAM(wparam)), Some(LPARAM(0)))
        };
        assert_eq!(send(WM_QUERYENDSESSION, 0).0, 1);
        // ほかのアプリが終了を断ったときは、録画を続ける
        send(WM_ENDSESSION, 0);
        assert!(!lock(&shared).quit);

        let worker = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                while !lock(&shared).quit {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(200));
                lock(&shared).status = Status::Exited;
            }
        });
        send(WM_ENDSESSION, 1);
        assert_eq!(lock(&shared).status, Status::Exited);
        worker.join().unwrap();
    }
}
