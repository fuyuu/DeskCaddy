//! 按壁纸和底色混合后的亮度选择文字与磨砂强度。
use crate::model::Theme;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallpaper_native_decode() -> anyhow::Result<()> {
        use windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };
        use windows::core::HSTRING;
        // 安全：测试线程独立初始化 STA，解码后再释放，样例路径在调用中有效。
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let path = HSTRING::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/docs/screenshots/desktop-box.png"
            ));
            let result = decode(PCWSTR(path.as_ptr()));
            CoUninitialize();
            let value = result?;
            assert!(value > 0 && value < 255);
        }
        Ok(())
    }

    #[test]
    fn wallpaper_contrast() {
        assert_eq!(resolve(Theme::Light, 10, Some(0)), (false, 9.));
        assert_eq!(resolve(Theme::Dark, 10, Some(255)), (true, 16.));
        assert!(!resolve(Theme::Dark, 100, Some(255)).0);
        assert!(resolve(Theme::Glass, 100, Some(0)).0);
        assert_eq!(resolve(Theme::Light, 0, None), (true, 12.));
    }
}

use std::cell::Cell;
use windows::Win32::{
    Foundation::GENERIC_READ,
    Graphics::Imaging::*,
    System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    UI::WindowsAndMessaging::{SPI_GETDESKWALLPAPER, SystemParametersInfoW},
};
use windows::core::PCWSTR;

thread_local! {
    // 一次广播可能到达多个盒窗。缓存失败结果，避免每帧解码。
    static LUMA: Cell<Option<Option<u8>>> = const { Cell::new(None) };
}

/// 仅取系统壁纸，不读取屏幕上的其他窗口。跳过网络路径和映射盘。
fn sample() -> Option<u8> {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    let mut path = [0u16; 260];
    // 安全：输出长度按 UTF-16 单元计，路径和盘符均以零结尾。
    unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            path.len() as _,
            Some(path.as_mut_ptr().cast()),
            Default::default(),
        )
        .ok()?;
        if path[1] != 58
            || path[2] != 92
            || !path.contains(&0)
            || GetDriveTypeW(PCWSTR([path[0], 58, 92, 0].as_ptr())) != 3
        {
            return None;
        }
        decode(PCWSTR(path.as_ptr())).ok()
    }
}

/// 在当前 STA 内缩小为 16×16 灰度图，所有解码对象在返回前释放。
unsafe fn decode(path: PCWSTR) -> windows::core::Result<u8> {
    // 安全：调用方保持路径有效，输出为每行 16 字节的单通道图。
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = factory.CreateDecoderFromFilename(
            path,
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )?;
        let scaler = factory.CreateBitmapScaler()?;
        scaler.Initialize(
            &decoder.GetFrame(0)?,
            16,
            16,
            WICBitmapInterpolationModeFant,
        )?;
        let gray = WICConvertBitmapSource(&GUID_WICPixelFormat8bppGray, &scaler)?;
        let mut pixels = [0u8; 256];
        gray.CopyPixels(std::ptr::null(), 16, &mut pixels)?;
        Ok((pixels.into_iter().map(u32::from).sum::<u32>() / 256) as u8)
    }
}

/// 亮壁纸加强散射，暗壁纸保留细节。文字按合成后底色选取。
fn resolve(theme: Theme, opacity: u8, luma: Option<u8>) -> (bool, f32) {
    let Some(y) = luma else {
        return (theme != Theme::Dark, 12.);
    };
    let tint = match theme {
        Theme::Dark => 32,
        Theme::Light => 252,
        Theme::Glass => 237,
    };
    let a = u32::from(opacity.min(100));
    (
        tint * a + u32::from(y) * (100 - a) >= 12600,
        if y < 90 {
            9.
        } else if y > 170 {
            16.
        } else {
            12.
        },
    )
}

pub(crate) fn current(style: &crate::model::Appearance) -> (bool, f32) {
    let y = LUMA.get().unwrap_or_else(|| {
        let value = sample();
        LUMA.set(Some(value));
        value
    });
    resolve(style.theme, style.opacity, y)
}

/// 隔离测试只模拟已有缓存，不修改系统壁纸。
#[cfg(test)]
pub(crate) fn cached_for_test(value: Option<Option<u8>>) -> Option<Option<u8>> {
    LUMA.replace(value)
}

/// 合并同一轮壁纸广播，避免多个盒窗重复读取。
pub(crate) fn invalidate() -> bool {
    use std::time::Instant;
    thread_local! { static LAST: Cell<Option<Instant>> = const { Cell::new(None) }; }
    if LAST.get().is_some_and(|t| t.elapsed().as_millis() < 100) {
        return false;
    }
    LAST.set(Some(Instant::now()));
    LUMA.set(None);
    true
}
