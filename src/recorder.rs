//! ウィンドウを録画して HEVC + AAC の MP4 に書き出す。
//! 映像は GPU 上に置いたまま、縮小・色変換とエンコードまで済ませる。

use crate::audio::{AudioCapture, Source};
use crate::timeline::{CHANNELS, MAX_GAP_SECONDS, RATE, to_pcm};
use crate::win;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, mpsc};
use std::thread::JoinHandle;
use tft_recorder::config::Config;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{GUID, HSTRING, Interface};

const SECOND: i64 = 10_000_000;
/// 音声はこの時間だけ遅らせて書き、録音データの到着を待つ
const AUDIO_DELAY: i64 = SECOND / 4;
const AUDIO_CHUNK: i64 = RATE / 10;
const AUDIO_BYTES_PER_SEC: u32 = 24_000;

#[derive(Debug)]
pub struct Summary {
    pub path: PathBuf,
    pub seconds: f64,
    pub frames: u64,
    /// エンコードが追いつかず捨てた枚数
    pub dropped: u64,
    /// 直前に書いたコマと同じか古い時刻で届き、書かずに除いた枚数
    pub stale: u64,
    /// 途中で止まった理由。そこまでの録画は再生できる
    pub failure: Option<String>,
}

/// 録画は続いているが、知らせておくこと
pub struct Warning {
    pub title: &'static str,
    pub message: String,
}

/// 録っている音の 1 つ
struct Track {
    capture: AudioCapture,
    percent: i32,
    /// 録れなくなったときの通知の題
    lost: &'static str,
}

fn lost(title: &'static str, reason: &str) -> Warning {
    Warning {
        title,
        message: format!("録画は続けています。{reason}"),
    }
}

pub struct Recorder {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Result<Summary, String>>,
    warnings: mpsc::Receiver<Warning>,
}

impl Recorder {
    pub fn start(config: &Config, pid: u32) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (warn, warnings) = mpsc::channel();
        let thread = std::thread::spawn({
            let (config, stop) = (config.clone(), Arc::clone(&stop));
            move || {
                let path = config.output_dir.join(file_name());
                let mut session = Session::open(&config, pid, &path, warn).inspect_err(|_| {
                    // 開始できなかったときの空ファイルを残さない。作成前の失敗なら存在しない
                    let _ = std::fs::remove_file(&path);
                })?;
                let _ = ready_tx.send(());
                let result = session.run(&stop);
                // 途中で失敗しても、そこまでの映像を再生できる形で残す
                let empty = session.frames == 0;
                let summary = session.finish();
                if empty {
                    // 再生できないファイルを、やり直すたびに増やさない
                    let _ = std::fs::remove_file(&path);
                }
                match (result, summary) {
                    (Err(failure), Ok(summary)) => Ok(Summary {
                        failure: Some(failure),
                        ..summary
                    }),
                    (Err(e), Err(_)) => Err(e),
                    (Ok(()), summary) => summary,
                }
            }
        });
        if ready_rx.recv().is_err() {
            return Err(match thread.join() {
                Ok(Err(e)) => e,
                _ => "録画スレッドが異常終了しました".into(),
            });
        }
        Ok(Self {
            stop,
            thread,
            warnings,
        })
    }

    /// 録画は続いているが、知らせておくこと。同じことは 1 回だけ返す
    pub fn warning(&self) -> Option<Warning> {
        self.warnings.try_recv().ok()
    }

    /// 録画スレッドが自分から止まったか（失敗か、PC のスリープ）
    pub fn finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub fn stop(self) -> Result<Summary, String> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread
            .join()
            .map_err(|_| "録画スレッドが異常終了しました".to_owned())?
    }
}

trait Context<T> {
    fn context(self, what: &str) -> Result<T, String>;
}

impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, what: &str) -> Result<T, String> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

struct Session {
    window: HWND,
    epoch: i64,
    path: PathBuf,
    // 以下は宣言順に破棄される。キャプチャを止めてから他を片付ける
    capture: Capture,
    tracks: Vec<Track>,
    warn: mpsc::Sender<Warning>,
    converter: Converter,
    writer: Writer,
    period: i64,
    next_frame: i64,
    audio_written: i64,
    frames: u64,
    dropped: u64,
    /// 最後に書いたコマの時刻。まだ書いていなければ -1
    last_written: i64,
    stale: u64,
}

impl Session {
    fn open(
        config: &Config,
        pid: u32,
        path: &Path,
        warn: mpsc::Sender<Warning>,
    ) -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
            .context("COM を初期化できません")?;
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .context("Media Foundation を使えません")?;
        let window = win::main_window(pid).ok_or("録画するウィンドウが見つかりません")?;
        let area = win::client_area(window).context("ウィンドウの大きさを取得できません")?;
        // HEVC (4:2:0) は偶数の大きさだけを受け付ける
        let width = (area.right - area.left) as u32 & !1;
        let height = (area.bottom - area.top) as u32 & !1;
        if width < 128 || height < 128 {
            return Err(format!(
                "ウィンドウが小さすぎます ({width}x{height})。最小化しているときは、元に戻すと録画を始めます"
            ));
        }
        let (width, height) = limit_height(width, height, config.max_height);
        let device = create_device().context("GPU を初期化できません")?;
        let writer = Writer::new(&device, config, path, width, height)?;
        let converter = Converter::new(&device, &writer.manager, width, height, config.fps)
            .context("映像の変換を準備できません")?;
        let epoch = win::now_100ns();
        let mut sources = vec![(Source::Process(pid), 100, "ゲームの音は入りません")];
        if config.microphone {
            sources.push((
                Source::Microphone(config.mic_device.clone()),
                config.mic_volume as i32,
                "マイクの音は入りません",
            ));
        }
        // 音を録れなくても、映像は残す
        let mut tracks = Vec::new();
        for (source, percent, title) in sources {
            match AudioCapture::start(source, epoch) {
                Ok(capture) => tracks.push(Track {
                    capture,
                    percent,
                    lost: title,
                }),
                Err(e) => {
                    let _ = warn.send(lost(title, &e));
                }
            }
        }
        let capture = Capture::new(&device, window, config.capture_cursor)
            .context("画面のキャプチャを開始できません")?;
        Ok(Self {
            window,
            epoch,
            path: path.to_owned(),
            capture,
            tracks,
            warn,
            converter,
            writer,
            period: SECOND / i64::from(config.fps),
            next_frame: 0,
            audio_written: 0,
            frames: 0,
            dropped: 0,
            last_written: -1,
            stale: 0,
        })
    }

    fn run(&mut self, stop: &AtomicBool) -> Result<(), String> {
        while !stop.load(Ordering::Relaxed) {
            unsafe { WaitForSingleObject(self.capture.arrived, 50) };
            let now = win::now_100ns() - self.epoch;
            if self.slept(now) {
                return Ok(());
            }
            if let Some(frame) = self.capture.latest() {
                self.write_frame(&frame).context("映像を書き込めません")?;
            }
            self.write_audio(now - AUDIO_DELAY, AUDIO_CHUNK)?;
            // 途中でマイクを抜かれても、映像と残りの音は録り続ける
            let warn = &self.warn;
            self.tracks.retain_mut(|track| {
                let failure = track.capture.failure();
                if let Some(e) = &failure {
                    let _ = warn.send(lost(track.lost, e));
                }
                failure.is_none()
            });
        }
        Ok(())
    }

    /// 書き終えた音の終わりの時刻。
    fn written(&self) -> i64 {
        self.audio_written * SECOND / RATE
    }

    /// 音は休まず書いているので、長く空いたのは PC がスリープしていたとき。録画はそこで終える。
    fn slept(&self, now: i64) -> bool {
        now - self.written() > MAX_GAP_SECONDS * SECOND
    }

    fn write_frame(&mut self, frame: &Direct3D11CaptureFrame) -> windows::core::Result<()> {
        let time = (frame.SystemRelativeTime()?.Duration - self.epoch).max(0);
        // 画面の更新が fps の設定より速いときに間引く。半周期の余裕で時刻の揺れを吸収する
        if time + self.period / 2 < self.next_frame {
            return Ok(());
        }
        // 直前と同じか古い時刻のコマは、MP4 の書き出し側が成功を返したまま 1 枚捨てる。
        // 間引きの目安（next_frame）は進めず、次のコマはそのまま受け付ける
        if is_stale(time, self.last_written) {
            self.stale += 1;
            return Ok(());
        }
        let size = frame.ContentSize()?;
        // 最小化中などで位置を取れないときは画像全体を使う
        let area = win::client_area(self.window)
            .ok()
            .map(|a| RECT {
                left: a.left.clamp(0, size.Width),
                top: a.top.clamp(0, size.Height),
                right: a.right.clamp(0, size.Width),
                bottom: a.bottom.clamp(0, size.Height),
            })
            .filter(|a| a.right > a.left && a.bottom > a.top)
            .unwrap_or(RECT {
                left: 0,
                top: 0,
                right: size.Width,
                bottom: size.Height,
            });
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        match self.converter.convert(&texture, area) {
            Ok(sample) => unsafe {
                sample.SetSampleTime(time)?;
                sample.SetSampleDuration(self.period)?;
                self.writer.sink.WriteSample(self.writer.video, &sample)?;
                self.last_written = time;
                self.frames += 1;
            },
            Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => self.dropped += 1,
            Err(e) => return Err(e),
        }
        self.next_frame = (self.next_frame + self.period).max(time);
        self.capture.resize_if_needed(size)
    }

    /// 録画開始から `until` までの音声を書く。溜まった量が `minimum` 未満なら次回に回す。
    fn write_audio(&mut self, until: i64, minimum: i64) -> Result<(), String> {
        let frames = until * RATE / SECOND - self.audio_written;
        if frames < minimum.max(1) {
            return Ok(());
        }
        let mut mix = vec![0; frames as usize * CHANNELS];
        for track in &self.tracks {
            track
                .capture
                .timeline
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .mix_into(&mut mix, track.percent);
        }
        self.writer
            .write_audio(&to_pcm(&mix), self.audio_written)
            .context("音声を書き込めません")?;
        self.audio_written += frames;
        Ok(())
    }

    fn finish(mut self) -> Result<Summary, String> {
        let now = win::now_100ns() - self.epoch;
        let end = match self.slept(now) {
            true => self.written(),
            false => now,
        };
        // 最後の音が届くのを待ってから締める
        std::thread::sleep(std::time::Duration::from_nanos(AUDIO_DELAY as u64 * 100));
        let audio = self.write_audio(end, 0);
        unsafe { self.writer.sink.Finalize() }.context("録画ファイルを確定できません")?;
        audio?;
        if self.frames == 0 {
            return Err(format!(
                "映像が1枚も届きませんでした ({})",
                self.path.display()
            ));
        }
        Ok(Summary {
            path: self.path.clone(),
            seconds: end as f64 / SECOND as f64,
            frames: self.frames,
            dropped: self.dropped,
            stale: self.stale,
            failure: None,
        })
    }
}

/// 高さが上限を超えるときだけ、縦横比を保って縮める。0 は上限なし。HEVC (4:2:0) のため偶数に揃える。
fn limit_height(width: u32, height: u32, max: u32) -> (u32, u32) {
    if max == 0 || height <= max {
        return (width, height);
    }
    let scaled = u64::from(width) * u64::from(max) / u64::from(height);
    (scaled as u32 & !1, max & !1)
}

fn file_name() -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "TFT {:04}-{:02}-{:02} {:02}-{:02}-{:02}.mp4",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

fn create_device() -> windows::core::Result<ID3D11Device> {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    let device: ID3D11Device = device.ok_or(windows::core::Error::empty())?;
    // エンコーダーが別スレッドから同じデバイスを使う
    let _ = unsafe {
        device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true)
    };
    Ok(device)
}

struct Capture {
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    arrived: HANDLE,
}

impl Capture {
    const BUFFERS: i32 = 3;
    const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

    fn new(device: &ID3D11Device, window: HWND, cursor: bool) -> windows::core::Result<Self> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(window)? };
        let dxgi: IDXGIDevice = device.cast()?;
        let device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            Self::FORMAT,
            Self::BUFFERS,
            size,
        )?;
        let arrived = unsafe { CreateEventW(None, false, false, None)? };
        let raw = arrived.0 as isize;
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| unsafe {
            SetEvent(HANDLE(raw as *mut _))
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(cursor)?;
        // 録画中を示す黄色い枠を消す。Windows 10 には無い設定なので失敗しても続ける
        let _ = session.SetIsBorderRequired(false);
        // 既定の間隔は 1/60 秒で、75Hz の画面では 2 回に 1 回しか届かず 37.5fps になる。
        // fps への間引きは write_frame で行う。Windows 11 24H2 より前には無い設定
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        session.StartCapture()?;
        Ok(Self {
            device,
            pool,
            session,
            size,
            arrived,
        })
    }

    fn latest(&self) -> Option<Direct3D11CaptureFrame> {
        std::iter::from_fn(|| self.pool.TryGetNextFrame().ok()).last()
    }

    fn resize_if_needed(&mut self, size: SizeInt32) -> windows::core::Result<()> {
        if size == self.size || size.Width <= 0 || size.Height <= 0 {
            return Ok(());
        }
        self.pool
            .Recreate(&self.device, Self::FORMAT, Self::BUFFERS, size)?;
        self.size = size;
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        let _ = unsafe { CloseHandle(self.arrived) };
    }
}

/// BGRA の画面を、録画サイズの NV12 に GPU の動画処理機能で変換する。
struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    allocator: IMFVideoSampleAllocatorEx,
    width: i32,
    height: i32,
}

impl Converter {
    fn new(
        device: &ID3D11Device,
        manager: &IMFDXGIDeviceManager,
        width: u32,
        height: u32,
        fps: u32,
    ) -> windows::core::Result<Self> {
        unsafe {
            let video: ID3D11VideoDevice = device.cast()?;
            let context: ID3D11VideoContext1 = device.GetImmediateContext()?.cast()?;
            let rate = DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            };
            let enumerator =
                video.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: width,
                    InputHeight: height,
                    OutputFrameRate: rate,
                    OutputWidth: width,
                    OutputHeight: height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                })?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            context.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            // ドライバーによる自動の画質補正は負荷と色ずれの元になる
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let mut allocator: Option<IMFVideoSampleAllocatorEx> = None;
            MFCreateVideoSampleAllocatorEx(
                &IMFVideoSampleAllocatorEx::IID,
                (&raw mut allocator).cast(),
            )?;
            let allocator = allocator.ok_or(windows::core::Error::empty())?;
            allocator.SetDirectXManager(manager)?;
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.ok_or(windows::core::Error::empty())?;
            attributes.SetUINT32(
                &MF_SA_D3D11_BINDFLAGS,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
            )?;
            allocator.InitializeSampleAllocatorEx(
                4,
                16,
                &attributes,
                &video_type(&MFVideoFormat_NV12, width, height, fps)?,
            )?;
            Ok(Self {
                device: video,
                context,
                enumerator,
                processor,
                allocator,
                width: width as i32,
                height: height as i32,
            })
        }
    }

    fn convert(&self, input: &ID3D11Texture2D, area: RECT) -> windows::core::Result<IMFSample> {
        unsafe {
            let sample = self.allocator.AllocateSample()?;
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut output: Option<ID3D11Texture2D> = None;
            buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut output).cast())?;
            let output = output.ok_or(windows::core::Error::empty())?;

            let mut output_view = None;
            self.device.CreateVideoProcessorOutputView(
                &output,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                            MipSlice: 0,
                            FirstArraySlice: buffer.GetSubresourceIndex()?,
                            ArraySize: 1,
                        },
                    },
                },
                Some(&mut output_view),
            )?;
            let mut input_view = None;
            self.device.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV::default(),
                    },
                },
                Some(&mut input_view),
            )?;

            let target = fit(area, self.width, self.height);
            self.context
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&area));
            self.context
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&target));
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(input_view),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                output_view.as_ref().ok_or(windows::core::Error::empty())?,
                0,
                std::slice::from_ref(&stream),
            );
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            // エンコーダーは実データ長が 0 のバッファを受け付けない
            let buffer = sample.GetBufferByIndex(0)?;
            buffer.SetCurrentLength(buffer.GetMaxLength()?)?;
            Ok(sample)
        }
    }
}

/// 書き出し側は、直前に書いたコマと同じか古い時刻のコマを黙って捨てるので、送る前に除く。
fn is_stale(time: i64, last_written: i64) -> bool {
    time <= last_written
}

/// 録画途中で縦横比が変わったら、伸ばさずに余白を付けて収める。
fn fit(area: RECT, width: i32, height: i32) -> RECT {
    let (w, h) = (
        i64::from(area.right - area.left),
        i64::from(area.bottom - area.top),
    );
    let (width, height) = (i64::from(width), i64::from(height));
    let (tw, th) = if w * height > h * width {
        (width, h * width / w)
    } else {
        (w * height / h, height)
    };
    let (left, top) = ((width - tw) / 2, (height - th) / 2);
    RECT {
        left: left as i32,
        top: top as i32,
        right: (left + tw) as i32,
        bottom: (top + th) as i32,
    }
}

struct Writer {
    sink: IMFSinkWriter,
    manager: IMFDXGIDeviceManager,
    video: u32,
    audio: u32,
}

impl Writer {
    fn new(
        device: &ID3D11Device,
        config: &Config,
        path: &Path,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        unsafe {
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .context("GPU の共有を準備できません")?;
            let manager = manager.ok_or("GPU の共有を準備できません")?;
            manager
                .ResetDevice(device, token)
                .context("GPU の共有を準備できません")?;
            let sink = create_sink(path, &manager).context("録画ファイルを作れません")?;
            let video = add_video(&sink, config, width, height)?;
            let audio = add_audio(&sink).context("AAC エンコーダーを使えません")?;
            sink.BeginWriting().context("書き込みを開始できません")?;
            Ok(Self {
                sink,
                manager,
                video,
                audio,
            })
        }
    }

    fn write_audio(&self, pcm: &[i16], position: i64) -> windows::core::Result<()> {
        let bytes = size_of_val(pcm);
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr().cast(), data, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(position * SECOND / RATE)?;
            sample.SetSampleDuration((pcm.len() / CHANNELS) as i64 * SECOND / RATE)?;
            self.sink.WriteSample(self.audio, &sample)
        }
    }
}

unsafe fn create_sink(
    path: &Path,
    manager: &IMFDXGIDeviceManager,
) -> windows::core::Result<IMFSinkWriter> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 4)?;
        let attributes = attributes.ok_or(windows::core::Error::empty())?;
        attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        attributes.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, manager)?;
        attributes.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attributes)
    }
}

fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

unsafe fn video_type(
    format: &GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, format)?;
        media.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
        media.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        Ok(media)
    }
}

unsafe fn add_video(
    sink: &IMFSinkWriter,
    config: &Config,
    width: u32,
    height: u32,
) -> Result<u32, String> {
    unsafe {
        let bitrate = config.video_mbps * 1_000_000;
        let types = || {
            let output = video_type(&MFVideoFormat_HEVC, width, height, config.fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32)?;
            let input = video_type(&MFVideoFormat_NV12, width, height, config.fps)?;
            windows::core::Result::Ok((output, input))
        };
        let (output, input) = types().context("映像形式を作れません")?;
        let stream = sink
            .AddStream(&output)
            .context("HEVC の映像を追加できません")?;
        sink.SetInputMediaType(stream, &input, None)
            .context("GPU の HEVC エンコーダーを使えません")?;

        let mut codec: Option<ICodecAPI> = None;
        sink.GetServiceForStream(
            stream,
            &GUID::zeroed(),
            &ICodecAPI::IID,
            (&raw mut codec).cast(),
        )
        .context("エンコーダーの設定を開けません")?;
        let codec = codec.ok_or("エンコーダーの設定を開けません")?;
        for (name, key, value) in [
            (
                "制御方式",
                CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
            ),
            ("平均レート", CODECAPI_AVEncCommonMeanBitRate, bitrate),
            ("最大レート", CODECAPI_AVEncCommonMaxBitRate, bitrate * 2),
            ("GOP", CODECAPI_AVEncMPVGOPSize, config.fps * 2),
        ] {
            codec
                .SetValue(&key, &VARIANT::from(value))
                .context(&format!("エンコーダーの{name}を設定できません"))?;
        }
        Ok(stream)
    }
}

unsafe fn add_audio(sink: &IMFSinkWriter) -> windows::core::Result<u32> {
    unsafe {
        let audio_type = |format: &GUID| {
            let media = MFCreateMediaType()?;
            media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            media.SetGUID(&MF_MT_SUBTYPE, format)?;
            media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
            media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            windows::core::Result::Ok(media)
        };
        let output = audio_type(&MFAudioFormat_AAC)?;
        output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_BYTES_PER_SEC)?;
        let stream = sink.AddStream(&output)?;
        let input = audio_type(&MFAudioFormat_PCM)?;
        let align = (CHANNELS * size_of::<i16>()) as u32;
        input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, align)?;
        input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, align * RATE as u32)?;
        sink.SetInputMediaType(stream, &input, None)?;
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_or_older_frame_time_is_rejected_and_the_next_one_accepted() {
        assert!(!is_stale(0, -1));
        assert!(is_stale(100, 100));
        assert!(is_stale(90, 100));
        assert!(!is_stale(101, 100));
    }

    #[test]
    fn only_screens_above_the_limit_are_scaled_down() {
        assert_eq!(limit_height(2560, 1440, 0), (2560, 1440));
        assert_eq!(limit_height(1920, 1080, 1080), (1920, 1080));
        assert_eq!(limit_height(2560, 1440, 1080), (1920, 1080));
        assert_eq!(limit_height(3440, 1440, 1080), (2580, 1080));
        assert_eq!(limit_height(1365, 767, 720), (1280, 720));
    }

    #[test]
    fn fit_keeps_aspect_ratio() {
        let area = |right, bottom| RECT {
            left: 0,
            top: 0,
            right,
            bottom,
        };
        assert_eq!(fit(area(1280, 720), 2560, 1440), area(2560, 1440));
        let narrow = fit(area(1440, 1440), 2560, 1440);
        assert_eq!((narrow.left, narrow.right), (560, 2000));
    }

    /// 実際のウィンドウを、既定の設定と、縮小・カーソルなしの設定で録る。できた mp4 は一時フォルダーに残す。
    #[test]
    #[ignore = "TFT_TEST_EXE（窓を出しているプログラムの exe 名）が必要"]
    fn a_window_is_recorded_as_is_and_scaled_down() {
        let exe = std::env::var("TFT_TEST_EXE").unwrap();
        let pid = win::find_process(&exe).unwrap().unwrap();
        for (name, max_height, capture_cursor, fps) in
            [("as-is", 0, true, 60), ("small", 480, false, 30)]
        {
            let output_dir = std::env::temp_dir().join("tft-rec-test").join(name);
            std::fs::create_dir_all(&output_dir).unwrap();
            let config = Config {
                output_dir,
                max_height,
                capture_cursor,
                fps,
                ..Config::default()
            };
            let recorder = Recorder::start(&config, pid).unwrap();
            std::thread::sleep(std::time::Duration::from_secs(3));
            let summary = recorder.stop().unwrap();
            println!("{summary:?}");
            assert!(summary.frames > 0);
        }
    }

    #[test]
    #[ignore = "マイクが必要。音は保存しない"]
    fn each_microphone_and_an_unknown_id_can_be_opened() {
        let found = std::thread::spawn(tft_recorder::microphones::list)
            .join()
            .unwrap()
            .unwrap();
        assert!(!found.is_empty());
        for id in found.into_iter().map(|m| m.id).chain(["none".into()]) {
            AudioCapture::start(Source::Microphone(id), win::now_100ns()).unwrap();
        }
    }
}
