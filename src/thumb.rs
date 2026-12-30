//! 一覧に出すサムネイル（JPEG）を WIC で書く。

use crate::frames::Frame;
use std::path::Path;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::HSTRING;

pub const THUMB_WIDTH: usize = 320;

/// 面積平均で縮めた BGR（行は詰める）。高さは縦横比から決める。
fn shrink(frame: &Frame, width: usize) -> (usize, usize, Vec<u8>) {
    let width = width.min(frame.width);
    let height = (frame.height * width / frame.width).max(1);
    let mut bgr = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        let (y0, y1) = (
            y * frame.height / height,
            ((y + 1) * frame.height / height).max(y * frame.height / height + 1),
        );
        for x in 0..width {
            let (x0, x1) = (
                x * frame.width / width,
                ((x + 1) * frame.width / width).max(x * frame.width / width + 1),
            );
            let mut sum = [0u32; 3];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let i = (sy * frame.width + sx) * 4;
                    sum[0] += u32::from(frame.bgra[i]);
                    sum[1] += u32::from(frame.bgra[i + 1]);
                    sum[2] += u32::from(frame.bgra[i + 2]);
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            bgr.extend(sum.map(|s| (s / n) as u8));
        }
    }
    (width, height, bgr)
}

pub fn write_jpeg(frame: &Frame, path: &Path) -> Result<(), String> {
    let (width, height, bgr) = shrink(frame, THUMB_WIDTH);
    let fail = |what: &str| {
        let what = what.to_owned();
        move |e: windows::core::Error| format!("サムネイル: {what}: {e}")
    };
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(fail("WIC を使えません"))?;
        let encoder = factory
            .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
            .map_err(fail("エンコーダーを作れません"))?;
        let stream = factory
            .CreateStream()
            .map_err(fail("ファイルを作れません"))?;
        stream
            .InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)
            .map_err(fail("ファイルを開けません"))?;
        encoder
            .Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(fail("書き込みを始められません"))?;
        let (mut image, mut options) = (None, None);
        encoder
            .CreateNewFrame(&mut image, &mut options)
            .map_err(fail("画像を作れません"))?;
        let image = image.ok_or("サムネイル: 画像を作れません")?;
        image
            .Initialize(options.as_ref())
            .and_then(|()| image.SetSize(width as u32, height as u32))
            .map_err(fail("画像を設定できません"))?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        image
            .SetPixelFormat(&mut format)
            .map_err(fail("画素の形式を設定できません"))?;
        image
            .WritePixels(height as u32, (width * 3) as u32, &bgr)
            .and_then(|()| image.Commit())
            .and_then(|()| encoder.Commit())
            .map_err(fail("書き込めません"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrink_keeps_aspect_and_averages() {
        let frame = Frame {
            width: 8,
            height: 4,
            bgra: [[10u8, 20, 30, 255]; 32].concat(),
            seconds: 0.0,
        };
        let (w, h, bgr) = shrink(&frame, 4);
        assert_eq!((w, h, bgr.len()), (4, 2, 24));
        assert_eq!(&bgr[..3], &[10, 20, 30]);
    }
}
