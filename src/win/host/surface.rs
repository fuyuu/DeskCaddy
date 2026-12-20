//! 分层窗口共用预乘 Alpha 位图。桌面组件与辅助线均不需要抓取桌面内容。
use windows::Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*};

/// 同步完成 GDI 绘制后才建立独占像素切片，避免系统写入时同时借用内存。
pub(super) struct Buffer {
    data: *mut u32,
    len: usize,
}
impl Buffer {
    pub(super) fn pixels(&mut self) -> &mut [u32] {
        // 安全：仅 present 在当前同步回调期间持有已分配的 32 位 DIB。
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.data, self.len)
        }
    }
}

/// 回调内的 DC 与像素仅在当次提交前可用。打印请求直接复制到调用方的 DC。
pub(super) fn present(
    h: HWND,
    width: i32,
    height: i32,
    print: Option<HDC>,
    draw: impl FnOnce(HDC, &mut Buffer),
) -> anyhow::Result<()> {
    anyhow::ensure!(
        width > 0 && height > 0 && i64::from(width) * i64::from(height) <= 16_777_216,
        "无效的桌面绘制尺寸"
    );
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut data = std::ptr::null_mut();
    // 安全：32 位自顶向下 DIB 每行无填充，位图退出 DC 后才释放。所有系统调用同步使用栈内参数。
    unsafe {
        let bmp = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut data, None, 0)?;
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            let _ = DeleteObject(bmp.into());
            anyhow::bail!("无法创建绘制上下文")
        }
        let old = SelectObject(dc, bmp.into());
        draw(
            dc,
            &mut Buffer {
                data: data.cast(),
                len: (width * height) as usize,
            },
        );
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            BlendFlags: 0,
        };
        let result = if let Some(dst) = print {
            BitBlt(dst, 0, 0, width, height, Some(dc), 0, 0, SRCCOPY)
        } else {
            UpdateLayeredWindow(
                h,
                None,
                None,
                Some(&size),
                Some(dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bmp.into());
        result?;
    }
    Ok(())
}
