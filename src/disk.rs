//! ディスクの空き容量。

use std::path::Path;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::HSTRING;

pub fn free_bytes(dir: &Path) -> Result<u64, String> {
    let mut free = 0;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir), Some(&mut free), None, None) }
        .map_err(|e| format!("{} の空き容量を取得できません: {e}", dir.display()))?;
    Ok(free)
}
