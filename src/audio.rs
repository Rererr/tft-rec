//! WASAPI で「対象プロセスの音だけ」またはマイクを録音する。

use crate::timeline::{CHANNELS, RATE, Timeline};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HSTRING, Interface, Ref, Result, implement};

pub enum Source {
    Process(u32),
    /// マイクの ID。空、または見つからないときは既定のマイク
    Microphone(String),
}

pub struct AudioCapture {
    pub timeline: Arc<Mutex<Timeline>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl AudioCapture {
    /// `epoch` は録画開始の時刻（QPC、100ns 単位）。
    pub fn start(source: Source, epoch: i64) -> std::result::Result<Self, String> {
        let timeline = Arc::new(Mutex::new(Timeline::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let name = match source {
            Source::Process(_) => "ゲーム音声",
            Source::Microphone(_) => "マイク",
        };
        let thread = std::thread::spawn({
            let (timeline, stop) = (Arc::clone(&timeline), Arc::clone(&stop));
            move || unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                let opened = open(&source);
                let _ = ready_tx.send(opened.as_ref().map(|_| ()).map_err(Clone::clone));
                let (client, event) = opened?;
                let result = capture(&client, event, epoch, &timeline, &stop);
                let _ = CloseHandle(event);
                result
            }
        });
        ready_rx
            .recv()
            .map_err(|_| format!("{name}の録音を準備できません"))?
            .map_err(|e| format!("{name}の録音を開始できません: {e}"))?;
        Ok(Self {
            timeline,
            stop,
            thread: Some(thread),
        })
    }

    /// 録音スレッドが途中で止まっていれば、その理由を返す。
    pub fn failure(&mut self) -> Option<String> {
        let thread = self.thread.take_if(|t| t.is_finished())?;
        match thread.join() {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(_) => Some("録音スレッドが異常終了しました".into()),
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(HANDLE);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        unsafe { SetEvent(self.0) }
    }
}

unsafe fn activate_process_loopback(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // blob はスタック上の params を指すので、PROPVARIANT の Drop に解放させない
        let variant = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: size_of_val(&params) as u32,
                            pBlobData: (&raw mut params).cast(),
                        },
                    },
                }),
            },
        });
        let done = CreateEventW(None, false, false, None)?;
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )?;
        WaitForSingleObject(done, 5000);
        let mut status = E_FAIL;
        let mut client = None;
        operation.GetActivateResult(&mut status, &mut client)?;
        CloseHandle(done)?;
        status.ok()?;
        client
            .ok_or_else(|| windows::core::Error::from(E_FAIL))?
            .cast()
    }
}

unsafe fn open(source: &Source) -> Result<(IAudioClient, HANDLE)> {
    unsafe {
        let (client, loopback): (IAudioClient, u32) = match source {
            Source::Process(pid) => (
                activate_process_loopback(*pid)?,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
            ),
            Source::Microphone(id) => {
                let devices: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let chosen = (!id.is_empty())
                    .then(|| devices.GetDevice(&HSTRING::from(id)).ok())
                    .flatten()
                    .filter(|d| d.GetState().is_ok_and(|s| s == DEVICE_STATE_ACTIVE));
                let device = match chosen {
                    Some(device) => device,
                    None => devices.GetDefaultAudioEndpoint(eCapture, eConsole)?,
                };
                (device.Activate(CLSCTX_ALL, None)?, 0)
            }
        };
        let align = (CHANNELS * size_of::<i16>()) as u16;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * u32::from(align),
            nBlockAlign: align,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = loopback
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        Ok((client, event))
    }
}

unsafe fn capture(
    client: &IAudioClient,
    event: HANDLE,
    epoch: i64,
    timeline: &Mutex<Timeline>,
    stop: &AtomicBool,
) -> Result<()> {
    unsafe {
        let reader: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        while !stop.load(Ordering::Relaxed) {
            WaitForSingleObject(event, 100);
            while reader.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
                reader.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let silence;
                let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    silence = vec![0i16; frames as usize * CHANNELS];
                    &silence[..]
                } else {
                    std::slice::from_raw_parts(data.cast(), frames as usize * CHANNELS)
                };
                let position = (qpc as i64 - epoch) * RATE / 10_000_000;
                timeline
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(position, samples);
                reader.ReleaseBuffer(frames)?;
            }
        }
        client.Stop()
    }
}
