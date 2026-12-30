//! Windows へのサインイン時の自動起動と、スタートメニューへの登録。
//! どちらも Windows 側にある実際の状態だけを正とし、`config.toml` には写さない。

use std::path::{Path, PathBuf};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{HSTRING, Interface};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// タスクマネージャーの「スタートアップ アプリ」で切ったものがここに残る
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const VALUE: &str = "TftRecorder";
const SHORTCUT: &str = r"Microsoft\Windows\Start Menu\Programs\TFT 録画.lnk";

/// 自動起動が効いているか。タスクマネージャーで無効にされていれば false。
pub fn autostart(recorder: &Path) -> bool {
    is_registered(RUN, VALUE, recorder) && !is_disabled(APPROVED, VALUE)
}

pub fn set_autostart(recorder: &Path, on: bool) -> Result<(), String> {
    let result = if on {
        write_text(RUN, VALUE, &quoted(recorder)).and_then(|()| delete(APPROVED, VALUE))
    } else {
        delete(RUN, VALUE)
    };
    result.map_err(|e| format!("自動起動の設定を変えられません: {e}"))
}

fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

fn is_registered(key: &str, value: &str, exe: &Path) -> bool {
    read_text(key, value).is_some_and(|text| text.eq_ignore_ascii_case(&quoted(exe)))
}

fn read_text(key: &str, value: &str) -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut size = size_of_val(&buffer) as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(value),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// 先頭のバイトが奇数なら無効（02 = 有効、03 = 無効）。値が無ければ有効。
fn is_disabled(key: &str, value: &str) -> bool {
    let mut buffer = [0u8; 64];
    let mut size = buffer.len() as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(value),
            RRF_RT_REG_BINARY,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    read.is_ok() && size > 0 && buffer[0] & 1 == 1
}

fn write_text(key: &str, value: &str, text: &str) -> windows::core::Result<()> {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(value),
            REG_SZ.0,
            Some(wide.as_ptr().cast()),
            size_of_val(&wide[..]) as u32,
        )
    }
    .ok()
}

fn delete(key: &str, value: &str) -> windows::core::Result<()> {
    let result = unsafe {
        RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(value),
        )
    };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    result.ok()
}

fn shortcut_path() -> Result<PathBuf, String> {
    let roaming = std::env::var_os("APPDATA").ok_or("APPDATA が未設定です")?;
    Ok(PathBuf::from(roaming).join(SHORTCUT))
}

pub fn in_start_menu() -> bool {
    shortcut_path().is_ok_and(|path| path.is_file())
}

/// 専用のスレッドから呼ぶこと（COM を初期化する）。
pub fn set_start_menu(player: &Path, on: bool) -> Result<(), String> {
    let path = shortcut_path()?;
    let result = if on {
        create_shortcut(player, &path).map_err(|e| e.to_string())
    } else if path.is_file() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())
    } else {
        Ok(())
    };
    result.map_err(|e| format!("スタートメニューの登録を変えられません: {e}"))
}

fn create_shortcut(target: &Path, path: &Path) -> windows::core::Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target))?;
        link.SetWorkingDirectory(&HSTRING::from(target.parent().unwrap_or(target)))?;
        link.SetDescription(&HSTRING::from("TFT の録画を見る"))?;
        link.cast::<IPersistFile>()?
            .Save(&HSTRING::from(path), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::RegDeleteKeyW;

    /// 実際の自動起動には触れず、試験用のキーで確かめる。
    #[test]
    fn registry_round_trip_uses_only_the_test_key() {
        let key = format!(r"Software\tft-recorder-test-{}", std::process::id());
        let exe = Path::new(r"C:\Some Folder\tft-recorder.exe");
        assert!(!is_registered(&key, "x", exe));
        write_text(&key, "x", &quoted(exe)).unwrap();
        assert_eq!(
            read_text(&key, "x").unwrap(),
            r#""C:\Some Folder\tft-recorder.exe""#
        );
        assert!(is_registered(&key, "x", exe));
        let other = Path::new(r"C:\Other\tft-recorder.exe");
        assert!(!is_registered(&key, "x", other));
        assert!(!is_disabled(&key, "x"));
        delete(&key, "x").unwrap();
        delete(&key, "x").unwrap();
        assert!(!is_registered(&key, "x", exe));
        unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(&key)) }
            .ok()
            .unwrap();
    }

    #[test]
    fn shortcut_points_to_the_target() {
        let path = std::env::temp_dir().join(format!("tft-{}.lnk", std::process::id()));
        let target = std::env::current_exe().unwrap();
        std::thread::scope(|s| s.spawn(|| create_shortcut(&target, &path)).join())
            .unwrap()
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let name: Vec<u8> = target
            .file_name()
            .unwrap()
            .to_string_lossy()
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(bytes.windows(name.len()).any(|w| w == name));
    }
}
