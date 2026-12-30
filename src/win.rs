//! Win32 API の薄いラッパー。

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, POINT, RECT,
};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetWindowThreadProcessId, IsWindowVisible,
};
use windows::core::{BOOL, w};

/// 多重起動なら false。ハンドルはプロセス終了まで保持する。
pub fn acquire_single_instance() -> bool {
    unsafe {
        let mutex = CreateMutexW(None, false, w!("Local\\tft-recorder"));
        mutex.is_ok() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

/// プロセス一覧だけを見る。対象プロセスのハンドルは開かない。
pub fn find_process(exe_name: &str) -> Result<Option<u32>, String> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|e| format!("プロセス一覧を取得できません: {e}"))?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        let mut next = Process32FirstW(snapshot, &mut entry);
        while next.is_ok() && found.is_none() {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            if String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case(exe_name) {
                found = Some(entry.th32ProcessID);
            }
            next = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
        Ok(found)
    }
}

struct Search {
    pid: u32,
    best: Option<(i32, HWND)>,
}

unsafe extern "system" fn visit_window(hwnd: HWND, param: LPARAM) -> BOOL {
    unsafe {
        let search = &mut *(param.0 as *mut Search);
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut rect = RECT::default();
        if pid == search.pid
            && IsWindowVisible(hwnd).as_bool()
            && GetClientRect(hwnd, &mut rect).is_ok()
        {
            let area = rect.right * rect.bottom;
            if area > search.best.map_or(0, |(a, _)| a) {
                search.best = Some((area, hwnd));
            }
        }
    }
    true.into()
}

/// プロセスが持つ最大の可視ウィンドウ。
pub fn main_window(pid: u32) -> Option<HWND> {
    let mut search = Search { pid, best: None };
    unsafe { EnumWindows(Some(visit_window), LPARAM(&raw mut search as isize)) }.ok()?;
    search.best.map(|(_, hwnd)| hwnd)
}

/// キャプチャ画像の中で、枠やタイトルバーを除いた描画領域が占める範囲。
pub fn client_area(hwnd: HWND) -> windows::core::Result<RECT> {
    unsafe {
        let mut frame = RECT::default();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut frame).cast(),
            size_of::<RECT>() as u32,
        )?;
        GetClientRect(hwnd, &mut client)?;
        ClientToScreen(hwnd, &mut origin).ok()?;
        let (left, top) = (origin.x - frame.left, origin.y - frame.top);
        Ok(RECT {
            left,
            top,
            right: left + client.right,
            bottom: top + client.bottom,
        })
    }
}

/// 映像と音声に付く時刻と同じ基準（QPC）の現在時刻。100ns 単位。
pub fn now_100ns() -> i64 {
    let (mut counter, mut frequency) = (0, 1);
    unsafe {
        // Windows XP 以降では失敗しない
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(counter) * 10_000_000 / i128::from(frequency)) as i64
}
