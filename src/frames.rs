//! Media Foundation の SourceReader で、MP4 の任意の時刻の1枚を取り出す。ffmpeg には依存しない。

use std::path::Path;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantToInt64,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Variant::VT_I8;
use windows::core::{GUID, HSTRING};

const SECOND: i64 = 10_000_000;
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// シーク後に読み捨てる枚数の上限。GOP は 2 秒（約 120 枚）なので、その倍まで見る
const MAX_DECODE_AFTER_SEEK: u32 = 240;

/// 上から下へ詰めた BGRA の画像。
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
    /// 実際に取れた時刻（秒）
    pub seconds: f64,
}

pub struct FrameReader {
    reader: IMFSourceReader,
    width: usize,
    height: usize,
    period: i64,
    duration: f64,
    /// 負なら下の行から並んでいる
    stride: i32,
}

/// COM と Media Foundation をこのスレッド・プロセスで使えるようにする。
pub fn init() -> Result<(), String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
        .map_err(|e| format!("COM を初期化できません: {e}"))?;
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
        .map_err(|e| format!("Media Foundation を使えません: {e}"))
}

impl FrameReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let context = |what: &str| {
            // 目印の .json に残るので、フォルダー（利用者の名前を含みうる）は書かない
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let what = what.to_owned();
            move |e: windows::core::Error| format!("{name}: {what}: {e}")
        };
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1).map_err(context("属性を作れません"))?;
            let attributes = attributes.ok_or("属性を作れません")?;
            // RGB への変換と縮尺の調整を SourceReader に任せる
            attributes
                .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(context("属性を設定できません"))?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), &attributes)
                .map_err(context("動画を開けません"))?;
            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .and_then(|()| reader.SetStreamSelection(VIDEO, true))
                .map_err(context("映像を選べません"))?;

            let wanted = MFCreateMediaType().map_err(context("形式を作れません"))?;
            wanted
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|()| wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32))
                .map_err(context("形式を作れません"))?;
            reader
                .SetCurrentMediaType(VIDEO, None, &wanted)
                .map_err(context("RGB へ変換できません"))?;
            let media = reader
                .GetCurrentMediaType(VIDEO)
                .map_err(context("映像の形式を取得できません"))?;
            let size = media
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(context("映像の大きさを取得できません"))?;
            let rate = media.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(60 << 32 | 1);
            let (rate_n, rate_d) = (
                (rate >> 32).max(1) as i64,
                (rate & 0xffff_ffff).max(1) as i64,
            );

            let stride = media.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(0) as i32;
            let duration = reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
                .map_err(context("長さを取得できません"))?;
            let duration = PropVariantToInt64(&duration).map_err(context("長さを読めません"))?;
            Ok(Self {
                reader,
                width: (size >> 32) as usize,
                height: (size & 0xffff_ffff) as usize,
                period: SECOND * rate_d / rate_n,
                duration: duration as f64 / SECOND as f64,
                stride,
            })
        }
    }

    pub fn duration(&self) -> f64 {
        self.duration
    }

    /// 音声のストリームがあるか。
    pub fn has_audio(&self) -> bool {
        unsafe {
            self.reader
                .GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
        }
        .is_ok()
    }

    /// `seconds` 以降で最初に届く1枚。
    pub fn frame_at(&self, seconds: f64) -> Result<Frame, String> {
        let target = (seconds.max(0.0) * SECOND as f64) as i64;
        let position = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_I8,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 { hVal: target },
                }),
            },
        };
        unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &position) }
            .map_err(|e| format!("{seconds:.1} 秒へ移動できません: {e}"))?;
        for _ in 0..MAX_DECODE_AFTER_SEEK {
            let (mut flags, mut time, mut sample) = (0, 0, None);
            unsafe {
                self.reader.ReadSample(
                    VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
            }
            .map_err(|e| format!("{seconds:.1} 秒の映像を読めません: {e}"))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Err(format!("{seconds:.1} 秒は動画の終わりを過ぎています"));
            }
            let Some(sample) = sample else { continue };
            if time + self.period <= target {
                continue;
            }
            return self.copy(&sample, time);
        }
        Err(format!("{seconds:.1} 秒の映像に届きませんでした"))
    }

    fn copy(&self, sample: &IMFSample, time: i64) -> Result<Frame, String> {
        let row = self.width * 4;
        let mut bgra = vec![0u8; row * self.height];
        unsafe {
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| format!("映像のバッファを取得できません: {e}"))?;
            let (mut data, mut length) = (std::ptr::null_mut(), 0);
            buffer
                .Lock(&mut data, None, Some(&mut length))
                .map_err(|e| format!("映像のバッファを開けません: {e}"))?;
            let pitch = if self.stride == 0 {
                row as isize
            } else {
                self.stride as isize
            };
            let rows = self.height as isize;
            let valid = length as usize >= row * self.height;
            if valid {
                for (y, out) in bgra.chunks_exact_mut(row).enumerate() {
                    let line = if pitch < 0 {
                        rows - 1 - y as isize
                    } else {
                        y as isize
                    };
                    let source = data.offset(line * pitch.abs());
                    std::ptr::copy_nonoverlapping(source, out.as_mut_ptr(), row);
                }
            }
            let _ = buffer.Unlock();
            if !valid {
                return Err(format!("映像のバッファが小さすぎます ({length} バイト)"));
            }
        }
        Ok(Frame {
            width: self.width,
            height: self.height,
            bgra,
            seconds: time as f64 / SECOND as f64,
        })
    }
}
