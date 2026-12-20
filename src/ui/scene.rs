//! 共享渲染器和每个收纳盒的独立合成场景。
//!
//! 每个窗口一个 `Scene`：根视觉用圆角几何裁剪，背景由独立的调色层与
//! `BackdropBrush` 组成，前景用 D2D 和 DirectWrite 画到合成表面，
//! 因此背景完全透明时前景依然清晰。窗口区域与圆角裁剪使用同一轮廓。

use anyhow::{Context, Result, bail};
use windows::Foundation::Size;
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::UI::Color;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{
    CompositionColorBrush, CompositionDrawingSurface, CompositionGeometricClip,
    CompositionRoundedRectangleGeometry, CompositionSurfaceBrush, CompositionTarget,
    ContainerVisual, SpriteVisual,
};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, ID2D1DeviceContext,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, IDWriteFactory, IDWriteFontCollection,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_USE_HOSTBACKDROPBRUSH, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};
use windows::Win32::System::WinRT::Composition::{
    ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop,
};
use windows::core::{Interface, w};
use windows_numerics::Vector2;

use super::device::Device;
use crate::model::Appearance;

/// 用系统 Direct2D 高斯模糊描述合成效果，只处理背景采样，不涉及标题和图标。
mod blur {
    use windows::Foundation::{IPropertyValue, PropertyValue};
    use windows::Graphics::Effects::{
        IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl,
    };
    use windows::UI::Composition::{CompositionEffectSourceParameter, SpriteVisual};
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
    use windows::Win32::Graphics::Direct2D::CLSID_D2D1GaussianBlur;
    use windows::Win32::System::WinRT::Graphics::Direct2D::{
        GRAPHICS_EFFECT_PROPERTY_MAPPING, IGraphicsEffectD2D1Interop,
        IGraphicsEffectD2D1Interop_Impl,
    };
    use windows::core::{GUID, HSTRING, Interface, PCWSTR, Result, implement};

    #[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
    struct Gaussian {
        source: IGraphicsEffectSource,
        radius: f32,
    }

    impl IGraphicsEffectSource_Impl for Gaussian_Impl {}

    // 固定效果不公开可动画的命名属性。
    impl IGraphicsEffect_Impl for Gaussian_Impl {
        fn Name(&self) -> Result<HSTRING> {
            Ok("DeskCaddyBlur".into())
        }
        fn SetName(&self, _: &HSTRING) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
    }

    impl IGraphicsEffectD2D1Interop_Impl for Gaussian_Impl {
        fn GetEffectId(&self) -> Result<GUID> {
            Ok(CLSID_D2D1GaussianBlur)
        }
        fn GetNamedPropertyMapping(
            &self,
            _: &PCWSTR,
            _: *mut u32,
            _: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
        ) -> Result<()> {
            Err(E_INVALIDARG.into())
        }
        fn GetPropertyCount(&self) -> Result<u32> {
            Ok(3)
        }
        // D2D 属性依次为标准差、均衡优化及硬边界，防止边缘采样到透明黑。
        fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
            match index {
                0 => PropertyValue::CreateSingle(self.radius)?,
                1 | 2 => PropertyValue::CreateUInt32(1)?,
                _ => return Err(E_INVALIDARG.into()),
            }
            .cast()
        }
        fn GetSourceCount(&self) -> Result<u32> {
            Ok(1)
        }
        fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
            if index != 0 {
                return Err(E_INVALIDARG.into());
            }
            Ok(self.source.clone())
        }
    }

    /// 首次切换到磨砂才创建画刷，之后仅切换这一层的可见性。
    pub(super) fn attach(visual: &SpriteVisual, radius: f32) -> Result<()> {
        let compositor = visual.Compositor()?;
        let name = HSTRING::from("Backdrop");
        let source = CompositionEffectSourceParameter::Create(&name)?.cast()?;
        let effect: IGraphicsEffect = Gaussian { source, radius }.into();
        let brush = compositor.CreateEffectFactory(&effect)?.CreateBrush()?;
        // 取合成树中当前层后方的像素。在系统透明效果关闭时，HostBackdropBrush
        // 即使创建成功也可能只输出黑色。前景图标位于该层上方，不参与模糊。
        brush.SetSourceParameter(&name, &compositor.CreateBackdropBrush()?)?;
        visual.SetBrush(&brush)
    }
}

/// 前景文字颜色（RGBA，0..1）。透明度固定为 1，不随背景淡出。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

/// 前景色：图标与标题始终完全不透明。
pub const TEXT: Rgba = Rgba {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
};

/// 默认圆角（DIP）。
pub const DEFAULT_RADIUS_DIP: f32 = 18.0;
/// 默认背景不透明度（百分比）。
pub const DEFAULT_OPACITY: u8 = 55;

/// 背景模式：纯透明调色或磨砂玻璃。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backdrop {
    /// 纯透明：只显示调色层，不采样窗口后方。
    Clear,
    /// 磨砂：以 BackdropBrush 采样后方并叠加调色。
    Frosted,
}

/// 圆角半径（物理像素）。
///
/// 把 DIP 半径按 DPI 换算为物理像素，并限制在短边一半以内，
/// 避免圆角超过窗口尺寸导致几何退化。
pub fn clip_radius(width_px: i32, height_px: i32, dpi: u32, radius_dip: f32) -> i32 {
    let scale = dpi.max(1) as f32 / 96.0;
    let limit = width_px.min(height_px).max(0) / 2;
    let wanted = (radius_dip.max(0.0) * scale).round() as i32;
    wanted.min(limit)
}

/// 背景色：不透明度百分比 0–100 映射到 0–255，色相与前景独立。
pub fn background(percent: u8) -> Color {
    let p = percent.min(100) as u32;
    let a = ((p * 255 + 50) / 100) as u8;
    Color {
        A: a,
        R: 32,
        G: 32,
        B: 36,
    }
}

/// 前景绘制回调：拿到 D2D 上下文、DIP 尺寸与 DirectWrite 工厂。
///
/// 回调在 `BeginDraw` 与 `EndDraw` 之间执行，画错不影响成对调用。
pub type Painter<'a> = &'a dyn Fn(&ID2D1DeviceContext, f32, f32, &IDWriteFactory) -> Result<()>;

/// 一个收纳盒窗口的合成场景。所有字段只在 UI 线程访问。
pub struct Scene {
    // 以下字段只为保持合成对象存活，不直接读取。
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    _clip: CompositionGeometricClip,
    _geometry: CompositionRoundedRectangleGeometry,
    /// 保留原始偏好，折叠后展开可恢复完整半径。
    radius_dip: f32,
    hwnd: HWND,
    blur_ready: bool,
    blur_radius: f32,
    _tint: SpriteVisual,
    _tint_brush: CompositionColorBrush,
    _foreground: SpriteVisual,
    _surface: CompositionDrawingSurface,
    _fg_brush: CompositionSurfaceBrush,
    _graphics: windows::UI::Composition::CompositionGraphicsDevice,
    /// 表面尺寸（物理像素），重绘时复用。
    width_px: i32,
    /// 表面高度（物理像素），重绘时复用。
    height_px: i32,
    /// 窗口 DPI，重绘时复用。
    dpi: u32,
    backdrop: SpriteVisual,
    mode: Backdrop,
}

impl Scene {
    /// 全局预览只更新调色、背景和轮廓，前景绘制表面及其透明度保持不变。
    pub(crate) fn apply_style(&mut self, style: &Appearance, effects: bool) -> Result<bool> {
        let radius = clip_radius(self.width_px, self.height_px, self.dpi, style.radius_dip);
        if self.radius_dip != style.radius_dip {
            self._geometry.SetCornerRadius(Vector2 {
                X: radius as f32,
                Y: radius as f32,
            })?;
            apply_region(self.hwnd, self.width_px, self.height_px, radius)?;
            self.radius_dip = style.radius_dip;
        }
        // 三种底色共用透明度滑块，透明度为零时不额外覆盖底色。
        use crate::model::Theme;
        let mut tint = background(style.opacity);
        match style.theme {
            Theme::Dark => {}
            Theme::Light => {
                tint.R = 251;
                tint.G = 252;
                tint.B = 255;
            }
            Theme::Glass => {
                // 中性冷白玻璃让桌面颜色透出，避免旧版深蓝色遮罩。
                tint.R = 230;
                tint.G = 238;
                tint.B = 248;
            }
        }
        self._tint_brush.SetColor(tint)?;
        // 透明和不透明两个端点无需采样，滑回中间值时复用高斯画刷。
        let mode = if style.frosted && effects && (1..100).contains(&style.opacity) {
            Backdrop::Frosted
        } else {
            Backdrop::Clear
        };
        // 仅在壁纸亮度跨档时重建高斯画刷，仍遵守磨砂开关和降级策略。
        let radius = crate::ui::wallpaper::current(style).1;
        if self.blur_radius != radius {
            self.blur_radius = radius;
            self.blur_ready = false;
        }
        if let Err(err) = self.set_mode(mode) {
            if mode == Backdrop::Clear {
                return Err(err);
            }
            eprintln!("磨砂效果不可用，回退到透明背景：{err:#}");
            self.set_mode(Backdrop::Clear)?;
        }
        self._root.Compositor()?.RequestCommitAsync()?;
        // 仅测量进程向采样脚本公开实际合成状态。

        if std::env::var_os("DESKCADDY_MEASURE").is_some() {
            let active = style.opacity > 0
                && self.blur_ready
                && self.mode == Backdrop::Frosted
                && self.backdrop.IsVisible()?;
            // 安全：本线程持有盒窗，属性保存整数标记而非可解引用的指针，1 表示透明，2 表示磨砂。
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetPropW(
                    self.hwnd,
                    w!("DeskCaddy.Measure.Mode"),
                    Some(windows::Win32::Foundation::HANDLE(
                        (1 + usize::from(active)) as _,
                    )),
                )?;
            }
        }
        Ok(!style.frosted || self.mode == Backdrop::Frosted)
    }

    /// 测试直接读取合成对象，避免只验证配置字段而遗漏实际视觉树。
    #[cfg(test)]
    pub(crate) fn style_snapshot(&self) -> (u8, i32, f32) {
        (
            self._tint_brush.Color().unwrap().A,
            self._geometry.CornerRadius().unwrap().X as i32,
            self._root.Opacity().unwrap() * self._foreground.Opacity().unwrap(),
        )
    }

    /// 单独验证效果工厂和采样源绑定，不改变系统透明度或实际可见窗口。
    #[cfg(test)]
    pub(crate) fn test_blur_brush(device: &Device) -> Result<()> {
        let visual = device.compositor().CreateSpriteVisual()?;
        blur::attach(&visual, 12.)?;
        Ok(())
    }

    /// 跨屏时保留已有合成目标，按同一物理尺寸更新绘制表面、裁剪和命中区域。
    pub(crate) fn resize(&mut self, hwnd: HWND, width: i32, height: i32, dpi: u32) -> Result<bool> {
        if (width, height, dpi) == (self.width_px, self.height_px, self.dpi) {
            return Ok(false);
        }
        let size = Vector2 {
            X: width as f32,
            Y: height as f32,
        };
        let radius = clip_radius(width, height, dpi, self.radius_dip);
        self._surface.Resize(windows::Graphics::SizeInt32 {
            Width: width,
            Height: height,
        })?;
        self._root.SetSize(size)?;
        self._geometry.SetSize(size)?;
        self._geometry.SetCornerRadius(Vector2 {
            X: radius as f32,
            Y: radius as f32,
        })?;
        self.backdrop.SetSize(size)?;
        self._tint.SetSize(size)?;
        self._foreground.SetSize(size)?;
        apply_region(hwnd, width, height, radius)?;
        (self.width_px, self.height_px, self.dpi) = (width, height, dpi);
        Ok(true)
    }

    /// 为一个已创建的窗口建立合成场景，前景只画标题文字。
    ///
    /// `width_px`/`height_px` 是物理像素；`radius_dip` 按 `dpi` 换算并限制在短边一半内。
    pub fn new(
        device: &Device,
        hwnd: HWND,
        width_px: i32,
        height_px: i32,
        dpi: u32,
        radius_dip: f32,
        title: &str,
    ) -> Result<Self> {
        Self::new_with(
            device,
            hwnd,
            width_px,
            height_px,
            dpi,
            radius_dip,
            &|ctx, w, h, dwrite| paint_title(ctx, w, h, dwrite, title),
        )
    }

    /// 用自定义绘制回调建立合成场景。
    pub fn new_with(
        device: &Device,
        hwnd: HWND,
        width_px: i32,
        height_px: i32,
        dpi: u32,
        radius_dip: f32,
        painter: Painter<'_>,
    ) -> Result<Self> {
        if width_px <= 0 || height_px <= 0 {
            bail!("窗口尺寸必须为正：{width_px}x{height_px}");
        }
        let compositor = device.compositor();
        // DesktopWindowTarget 的视觉坐标按物理像素计算（实测 125% 缩放下
        // 传 256 只覆盖 256 物理像素），因此这里直接使用物理像素尺寸；
        // DIP 换算只发生在 D2D 绘制前景时（通过 SetDpi）。
        let size = Vector2 {
            X: width_px as f32,
            Y: height_px as f32,
        };
        let radius_px = clip_radius(width_px, height_px, dpi, radius_dip);
        let radius = radius_px as f32;

        // 1. 每个窗口一个 DesktopWindowTarget，把根视觉挂到该窗口上。
        let desktop: ICompositorDesktopInterop = compositor
            .cast()
            .context("获取 ICompositorDesktopInterop 失败")?;
        // SAFETY: hwnd 由宿主刚创建且仍有效，调用发生在创建它的 UI 线程。
        let target = unsafe { desktop.CreateDesktopWindowTarget(hwnd, false) }
            .context("创建 DesktopWindowTarget 失败")?;

        // 2. 根视觉：圆角几何裁剪，轮廓与稍后的窗口区域一致。
        let root = compositor
            .CreateContainerVisual()
            .context("创建根视觉失败")?;
        root.SetSize(size)?;
        let geometry = compositor
            .CreateRoundedRectangleGeometry()
            .context("创建圆角几何失败")?;
        geometry.SetSize(size)?;
        geometry.SetCornerRadius(Vector2 {
            X: radius,
            Y: radius,
        })?;
        let clip = compositor
            .CreateGeometricClipWithGeometry(&geometry)
            .context("创建几何裁剪失败")?;
        root.SetClip(&clip)?;

        // 3. 背景采样层：BackdropBrush 采样窗口后方，纯透明模式下隐藏。
        let backdrop = compositor
            .CreateSpriteVisual()
            .context("创建背景视觉失败")?;
        backdrop.SetSize(size)?;
        backdrop.SetIsVisible(false)?;

        // 4. 调色层：背景色独立于前景，透明度由 background() 决定。
        let tint_brush = compositor
            .CreateColorBrushWithColor(background(DEFAULT_OPACITY))
            .context("创建调色画刷失败")?;
        let tint = compositor
            .CreateSpriteVisual()
            .context("创建调色视觉失败")?;
        tint.SetSize(size)?;
        tint.SetBrush(&tint_brush)?;

        // 5. 前景层：D2D + DirectWrite 画到合成表面，始终完全不透明。
        // 实测：多个场景共用同一个合成图形设备时，只有第一个绘制表面会显示，
        // 第二个表面空白，重绘第一个也会丢内容；每个场景各建一个合成图形设备
        // （共用同一个 Compositor 与 D2D 设备）后全部正常。
        let graphics = device.create_graphics_device()?;
        let surface = graphics
            .CreateDrawingSurface(
                Size {
                    Width: width_px as f32,
                    Height: height_px as f32,
                },
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DirectXAlphaMode::Premultiplied,
            )
            .context("创建绘制表面失败")?;
        let fg_brush = compositor
            .CreateSurfaceBrushWithSurface(&surface)
            .context("创建前景画刷失败")?;
        let foreground = compositor
            .CreateSpriteVisual()
            .context("创建前景视觉失败")?;
        foreground.SetSize(size)?;
        foreground.SetBrush(&fg_brush)?;

        // 6. 挂到根视觉：背景 → 调色 → 前景，后插入的在上层。
        let children = root.Children().context("获取子视觉集合失败")?;
        children.InsertAtTop(&backdrop)?;
        children.InsertAtTop(&tint)?;
        children.InsertAtTop(&foreground)?;

        // 7. 根视觉设为窗口目标，并应用同轮廓的窗口区域与 DWM 属性。
        let target_base: CompositionTarget =
            target.cast().context("转换 CompositionTarget 失败")?;
        target_base.SetRoot(&root)?;
        // 先把视觉树挂到窗口，再绘制前景表面，确保表面更新落在已提交的视觉树上。
        paint_foreground(device, &surface, width_px, height_px, dpi, painter)?;
        // 表面像素要等下一次视觉树提交才会上屏，这里显式请求一次提交。
        let _ = compositor.RequestCommitAsync();
        apply_region(hwnd, width_px, height_px, radius_px)?;
        // 普通透明不依赖系统的背景采样能力，失败后允许按需重试。
        let _ = enable_host_backdrop(hwnd);

        Ok(Self {
            _target: target,
            _root: root,
            _clip: clip,
            _geometry: geometry,
            radius_dip,
            hwnd,
            blur_ready: false,
            blur_radius: 12.,
            _tint: tint,
            _tint_brush: tint_brush,
            _foreground: foreground,
            _surface: surface,
            _fg_brush: fg_brush,
            _graphics: graphics,
            width_px,
            height_px,
            dpi,
            backdrop,
            mode: Backdrop::Clear,
        })
    }

    /// 重新绘制前景并请求提交，用于改名或条目数量变化。
    pub fn repaint(&self, device: &Device, painter: Painter<'_>) -> Result<()> {
        paint_foreground(
            device,
            &self._surface,
            self.width_px,
            self.height_px,
            self.dpi,
            painter,
        )?;
        // 表面像素要等下一次视觉树提交才会上屏。
        let _ = device.compositor().RequestCommitAsync();
        Ok(())
    }

    /// 当前背景模式。
    pub fn mode(&self) -> Backdrop {
        self.mode
    }

    /// 切换纯透明与磨砂两种背景，返回切换后的模式。
    pub fn toggle(&mut self) -> Result<Backdrop> {
        let next = match self.mode {
            Backdrop::Clear => Backdrop::Frosted,
            Backdrop::Frosted => Backdrop::Clear,
        };
        self.set_mode(next)?;
        Ok(next)
    }

    /// 设置背景模式：磨砂时显示 BackdropBrush 采样层，纯透明时隐藏。
    pub fn set_mode(&mut self, mode: Backdrop) -> Result<()> {
        if mode == Backdrop::Frosted && !self.blur_ready {
            enable_host_backdrop(self.hwnd)?;
            blur::attach(&self.backdrop, self.blur_radius)?;
            self.blur_ready = true;
        }
        self.backdrop
            .SetIsVisible(mode == Backdrop::Frosted)
            .context("切换背景采样层失败")?;
        self.mode = mode;
        Ok(())
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        if std::env::var_os("DESKCADDY_MEASURE").is_some() {
            // 安全：释放场景时撤销本窗口的测量标记，设备重建期间不沿用旧值。
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::RemovePropW(
                    self.hwnd,
                    w!("DeskCaddy.Measure.Mode"),
                );
            }
        }
    }
}

/// 用 D2D + DirectWrite 把前景画到合成表面。
///
/// 先把表面清成完全透明，再交给回调画不透明的前景内容，
/// 因此背景调色不影响前景清晰度。
fn paint_foreground(
    device: &Device,
    surface: &CompositionDrawingSurface,
    width_px: i32,
    height_px: i32,
    dpi: u32,
    painter: Painter<'_>,
) -> Result<()> {
    let interop: ICompositionDrawingSurfaceInterop =
        surface.cast().context("获取绘制表面互操作失败")?;
    let mut offset = POINT::default();
    // SAFETY: 表面由同一 UI 线程的合成设备创建，BeginDraw/EndDraw 必须成对调用。
    let ctx: ID2D1DeviceContext =
        unsafe { interop.BeginDraw(None, &mut offset) }.context("BeginDraw 失败")?;
    let scale = dpi.max(1) as f32 / 96.0;
    let w = width_px as f32 / scale;
    let h = height_px as f32 / scale;
    // SAFETY: ctx 在 EndDraw 之前有效。
    unsafe {
        ctx.SetDpi(dpi as f32, dpi as f32);
        // 合成器每次 BeginDraw 都可能返回不同的纹理原点，按实际 DPI 换算后重新设置。
        ctx.SetTransform(&windows_numerics::Matrix3x2 {
            M11: 1.,
            M22: 1.,
            M31: offset.x as f32 / scale,
            M32: offset.y as f32 / scale,
            ..Default::default()
        });
        ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        // 清成完全透明：前景与背景解耦，背景全透明时前景仍清晰。
        let clear = D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };
        ctx.Clear(Some(&clear as *const D2D1_COLOR_F));
    }
    // 回调自己负责内容；即使画错也要先结束绘制，再把错误交还调用方。
    let painted = painter(&ctx, w, h, device.dwrite());
    // SAFETY: 与上面的 BeginDraw 成对调用。
    unsafe { interop.EndDraw() }.context("EndDraw 失败")?;
    painted
}

/// 默认前景：只画一行标题文字。
pub fn paint_title(
    ctx: &ID2D1DeviceContext,
    w: f32,
    h: f32,
    dwrite: &IDWriteFactory,
    title: &str,
) -> Result<()> {
    // SAFETY: ctx 在 EndDraw 之前有效，下面所有指针都指向本函数栈上存活的数据。
    unsafe {
        let color = D2D1_COLOR_F {
            r: TEXT.r,
            g: TEXT.g,
            b: TEXT.b,
            a: TEXT.a,
        };
        let brush = ctx
            .CreateSolidColorBrush(&color, None)
            .context("创建文字画刷失败")?;
        let format = dwrite
            .CreateTextFormat(
                w!("Segoe UI"),
                None::<&IDWriteFontCollection>,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                16.0,
                w!("zh-CN"),
            )
            .context("创建文字格式失败")?;
        let text: Vec<u16> = title.encode_utf16().collect();
        let rect = D2D_RECT_F {
            left: 16.0,
            top: 12.0,
            right: (w - 16.0).max(16.0),
            bottom: (h - 12.0).max(12.0),
        };
        ctx.DrawText(
            &text,
            &format,
            &rect,
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    Ok(())
}

/// 用与圆角裁剪相同的轮廓设置窗口区域，角外区域不参与命中与绘制。
fn apply_region(hwnd: HWND, width_px: i32, height_px: i32, radius_px: i32) -> Result<()> {
    // CreateRoundRectRgn 的宽高参数是椭圆直径，因此传两倍半径。
    // SAFETY: 纯数值参数，返回新的区域句柄。
    let rgn = unsafe {
        CreateRoundRectRgn(
            0,
            0,
            width_px + 1,
            height_px + 1,
            radius_px * 2,
            radius_px * 2,
        )
    };
    if rgn.is_invalid() {
        bail!("创建圆角窗口区域失败");
    }
    // SAFETY: rgn 有效；成功后区域归系统所有，不能再释放，失败时仍需释放。
    let ok = unsafe { SetWindowRgn(hwnd, Some(rgn), true) };
    if ok == 0 {
        // SAFETY: 设置失败时区域仍归调用方，释放避免泄漏。
        unsafe {
            let _ = DeleteObject(rgn.into());
        }
        bail!("设置窗口区域失败");
    }
    Ok(())
}

/// 启用 DWMWA_USE_HOSTBACKDROPBRUSH 并关闭 DWM 自带圆角，轮廓完全由窗口区域决定。
fn enable_host_backdrop(hwnd: HWND) -> Result<()> {
    let on: i32 = 1;
    // SAFETY: 属性值指针指向本栈上的 i32，长度与属性类型一致。
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            &on as *const i32 as *const core::ffi::c_void,
            size_of::<i32>() as u32,
        )
    }
    .context("启用 DWMWA_USE_HOSTBACKDROPBRUSH 失败")?;
    let pref = DWMWCP_DONOTROUND;
    // SAFETY: 同上，属性值是栈上的枚举包装，长度 4 字节。
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const core::ffi::c_void,
            size_of::<i32>() as u32,
        )
    };
    Ok(())
}

/// 固定标题栏下方绘制网格。位图随当前绘制上下文释放，设备重建后不复用旧设备资源。
pub(crate) fn paint_grid(
    ctx: &ID2D1DeviceContext,
    font: &IDWriteFactory,
    grid: &super::grid::Grid,
    items: &[crate::model::Item],
    mut icons: Option<&mut crate::win::icons::Icons>,
    pointer: &super::grid::GridState,
    light: bool,
    tile_opacity: u8,
) -> Result<()> {
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_PROPERTIES1, D2D1_DRAW_TEXT_OPTIONS_CLIP,
        D2D1_INTERPOLATION_MODE_LINEAR,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
        DWRITE_WORD_WRAPPING_NO_WRAP,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    if grid.visible().is_empty() {
        return Ok(());
    }
    let rect = |left, top, right, bottom| D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    };
    let size = grid.icon_size();
    // 安全：本函数在合成表面的 BeginDraw 和 EndDraw 之间执行，所有画刷和文本均在本线程持有。
    unsafe {
        // 文件名使用较小的常规字重，仍按显示器 DPI 缩放。
        let text = font.CreateTextFormat(
            w!("Segoe UI"),
            None::<&IDWriteFontCollection>,
            windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            10.,
            w!("zh-CN"),
        )?;
        text.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        text.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let ellipsis = font.CreateEllipsisTrimmingSign(&text)?;
        text.SetTrimming(
            &DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                ..Default::default()
            },
            &ellipsis,
        )?;
        // 亮色底使用石墨色标签和柔和浅色投影。
        let ink = if light { 0.1 } else { 1. };
        let white = ctx.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: ink,
                g: ink,
                b: ink,
                a: 1.,
            },
            None,
        )?;
        let shade = ctx.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 1. - ink,
                g: 1. - ink,
                b: 1. - ink,
                a: 0.68,
            },
            None,
        )?;
        let translucent = |a| {
            ctx.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 1.,
                    g: 1.,
                    b: 1.,
                    a,
                },
                None,
            )
        };
        let alpha = tile_opacity as f32 / 100.;
        let tile_fill = translucent(alpha)?;
        let edge = translucent((alpha * 1.45).min(1.))?;
        let hover = ctx.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: ink,
                g: ink,
                b: ink,
                a: if light { 0.09 } else { 0.16 },
            },
            None,
        )?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.,
            dpiY: 96.,
            ..Default::default()
        };
        ctx.PushAxisAlignedClip(
            &rect(0., grid.header_height, grid.width, grid.height),
            D2D1_ANTIALIAS_MODE_ALIASED,
        );
        // 位图创建失败也必须弹出裁剪区域，随后由宿主重建设备。
        let result = (|| -> Result<()> {
            let now = std::time::Instant::now();
            for index in grid.visible() {
                let (x, y) = grid.item_origin(index);
                if y + grid.cell_h <= grid.header_height || y >= grid.height {
                    continue;
                }
                let item = &items[index];
                // 小尺寸采用紧凑的半透明圆角底框，悬停加深并由系统显示完整名称。
                let compact = !grid.labels;
                let left = x + (grid.cell_w - grid.icon) * 0.5;
                let top = y + if compact { 8. } else { 5. };
                let dest = rect(left, top, left + grid.icon, top + grid.icon);
                let tile = windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT {
                    rect: rect(left - 5., top - 5., dest.right + 5., dest.bottom + 5.),
                    radiusX: 7.,
                    radiusY: 7.,
                };
                if tile_opacity > 0 {
                    ctx.FillRoundedRectangle(&tile, &tile_fill);
                    ctx.DrawRoundedRectangle(&tile, &edge, 0.8, None);
                }
                if pointer.hovered == Some(index) {
                    ctx.FillRoundedRectangle(&tile, &hover);
                }
                // 以图标中心放大至 108%，单边最多 3 DIP，保持底框和文字原位。
                let extra = (grid.icon * 0.04).min(3.) * pointer.zoom.amount(index, now);
                let dest = rect(
                    left - extra,
                    top - extra,
                    dest.right + extra,
                    dest.bottom + extra,
                );
                if let Some(pixels) = icons.as_deref_mut().and_then(|c| c.pixels(item, size)) {
                    // 安全：缓存只接纳 size×size 的预乘 BGRA，CreateBitmap 同步复制像素。
                    let bitmap = ctx.CreateBitmap(
                        D2D_SIZE_U {
                            width: size,
                            height: size,
                        },
                        Some(pixels.as_ptr().cast()),
                        size * 4,
                        &props,
                    )?;
                    ctx.DrawBitmap(
                        &bitmap,
                        Some(&dest),
                        1.,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                } else {
                    // 缺失或尚未读回时固定占位，避免上一项的图标残留。
                    ctx.FillRectangle(&dest, &hover);
                    ctx.DrawRectangle(&dest, &white, 1., None);
                    ctx.DrawText(
                        &[b'?' as u16],
                        &text,
                        &dest,
                        &white,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                if compact {
                    continue;
                }
                let label = std::path::Path::new(&item.name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&item.name);
                let wide: Vec<_> = label.encode_utf16().collect();
                // 透明背景下使用一像素暗色投影，长名称省略，悬停由系统提示显示完整文件名。
                for (dy, brush) in [(1., &shade), (0., &white)] {
                    ctx.DrawText(
                        &wide,
                        &text,
                        &rect(
                            x + 2.,
                            dest.bottom + 4. + dy,
                            x + grid.cell_w - 2.,
                            dest.bottom + 25. + dy,
                        ),
                        brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            }
            Ok(())
        })();
        ctx.PopAxisAlignedClip();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p03_clip() {
        assert_eq!(clip_radius(300, 36, 96, 40.0), 18);
        assert_eq!(clip_radius(300, 360, 144, 18.0), 27);
        assert_eq!(clip_radius(42, 360, 144, 40.0), 21);
        assert_eq!(clip_radius(300, 360, 144, -1.0), 0);
        assert_eq!(background(0).A, 0);
        assert_eq!(background(100).A, 255);
        assert_eq!(TEXT.a, 1.0);
    }
}

/// 在底色上方绘制倾斜的柔光与玻璃边沿，不改变图标、文字及点击区域。
pub(crate) fn glass_finish(
    ctx: &ID2D1DeviceContext,
    w: f32,
    h: f32,
    radius: f32,
    style: &Appearance,
) -> Result<()> {
    use windows::Win32::Graphics::Direct2D::{
        Common::D2D1_GRADIENT_STOP, D2D1_EXTEND_MODE_CLAMP, D2D1_GAMMA_2_2,
        D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT, ID2D1RenderTarget,
    };
    if w < 3. || h < 3. {
        return Ok(());
    }
    let strength = style.opacity as f32 / 100.;
    let stop = |position, r, g, b, a| D2D1_GRADIENT_STOP {
        position,
        color: D2D1_COLOR_F {
            r,
            g,
            b,
            a: a * strength,
        },
    };
    let rect = D2D_RECT_F {
        left: 0.7,
        top: 0.7,
        right: w - 0.7,
        bottom: h - 0.7,
    };
    let rad = (radius.min(w.min(h) * 0.5) - 0.7).max(0.);
    // 安全：渐变、画刷与上下文只在本次绘制期间使用，由窗口已有轮廓裁剪。
    unsafe {
        let target: &ID2D1RenderTarget = ctx;
        let stops = target.CreateGradientStopCollection(
            &[
                stop(0., 1., 1., 1., 0.34),
                stop(0.46, 0.88, 0.95, 1., 0.02),
                stop(1., 0.96, 0.98, 1., 0.12),
            ],
            D2D1_GAMMA_2_2,
            D2D1_EXTEND_MODE_CLAMP,
        )?;
        let shine = target.CreateLinearGradientBrush(
            &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: Vector2::default(),
                endPoint: Vector2 { X: w, Y: h },
            },
            None,
            &stops,
        )?;
        if style.theme == crate::model::Theme::Glass {
            ctx.FillRectangle(&rect, &shine);
        }
        let rim = ctx.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 0.85,
                g: 0.95,
                b: 1.,
                a: style.border_opacity as f32 / 100.,
            },
            None,
        )?;
        ctx.DrawRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect,
                radiusX: rad,
                radiusY: rad,
            },
            &rim,
            1.,
            None,
        );
    }
    Ok(())
}
