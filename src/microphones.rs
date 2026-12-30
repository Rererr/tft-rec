//! 使えるマイクの一覧。

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};

#[derive(Debug)]
pub struct Microphone {
    pub id: String,
    pub name: String,
}

/// 専用のスレッドから呼ぶこと（COM を初期化する）。
pub fn list() -> Result<Vec<Microphone>, String> {
    let read = || -> windows::core::Result<Vec<Microphone>> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let found = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            (0..found.GetCount()?)
                .map(|i| {
                    let device = found.Item(i)?;
                    let raw = device.GetId()?;
                    let id = String::from_utf16_lossy(raw.as_wide());
                    CoTaskMemFree(Some(raw.0.cast()));
                    let name = device
                        .OpenPropertyStore(STGM_READ)?
                        .GetValue(&PKEY_Device_FriendlyName)?
                        .to_string();
                    Ok(Microphone { id, name })
                })
                .collect()
        }
    };
    read().map_err(|e| format!("マイクの一覧を取得できません: {e}"))
}
