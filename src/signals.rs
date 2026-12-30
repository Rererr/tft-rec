//! 常駐側（tft-recorder）とプレイヤーのあいだの合図。名前付きのイベントとウィンドウメッセージだけを使う。

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, OpenEventW, ResetEvent, SYNCHRONIZATION_SYNCHRONIZE,
    SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW;
use windows::core::{PCWSTR, w};

/// 常駐側が動いている間だけ存在する。セットされたら、録画を保存して終了する
const QUIT: PCWSTR = w!("Local\\tft-recorder-quit");
/// 録画中だけセットされている
const RECORDING: PCWSTR = w!("Local\\tft-recorder-recording");

/// 開いているプレイヤーに、設定画面へ切り替えるよう頼むウィンドウメッセージ。
pub fn show_settings_message() -> u32 {
    unsafe { RegisterWindowMessageW(w!("tft-player-show-settings")) }
}

/// 常駐側が持つ合図。
pub struct Resident {
    quit: HANDLE,
    recording: HANDLE,
}

impl Resident {
    pub fn new() -> Result<Self, String> {
        let create = |name| unsafe { CreateEventW(None, true, false, name) };
        let events = || {
            Ok(Self {
                quit: create(QUIT)?,
                recording: create(RECORDING)?,
            })
        };
        events()
            .map_err(|e: windows::core::Error| format!("プレイヤーとの合図を用意できません: {e}"))
    }

    pub fn quit_requested(&self) -> bool {
        unsafe { WaitForSingleObject(self.quit, 0) == WAIT_OBJECT_0 }
    }

    pub fn set_recording(&self, on: bool) {
        // 自分で作ったイベントなので失敗しない
        let _ = unsafe {
            if on {
                SetEvent(self.recording)
            } else {
                ResetEvent(self.recording)
            }
        };
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.quit);
            let _ = CloseHandle(self.recording);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidentState {
    Stopped,
    Waiting,
    Recording,
}

/// プレイヤーから見た常駐側の状態。
pub fn resident_state() -> ResidentState {
    let Ok(event) = (unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, RECORDING) }) else {
        return ResidentState::Stopped;
    };
    let recording = unsafe { WaitForSingleObject(event, 0) == WAIT_OBJECT_0 };
    let _ = unsafe { CloseHandle(event) };
    if recording {
        ResidentState::Recording
    } else {
        ResidentState::Waiting
    }
}

/// 常駐側に終了を頼む。録画中なら、録画を保存してから終わる。
pub fn request_quit() -> Result<(), String> {
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, false, QUIT)
            .map_err(|_| "録画アプリは動いていません".to_owned())?;
        let result = SetEvent(event).map_err(|e| format!("録画アプリを終了できません: {e}"));
        let _ = CloseHandle(event);
        result
    }
}
