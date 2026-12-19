//! UI 线程共享的图形设备：Compositor、D3D11 与 D2D。
//!
//! 一个 UI 线程只创建一套设备，所有收纳盒窗口共用。
//! 设备只在创建它的线程使用，因此不涉及跨线程共享。

use anyhow::{Context, Result};
use windows::UI::Composition::{CompositionGraphicsDevice, Compositor};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct2D::{
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1CreateFactory, ID2D1Device, ID2D1Factory1,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::System::WinRT::Composition::ICompositorInterop;
use windows::core::Interface;

/// UI 线程共享的设备集合。字段按依赖顺序声明，释放时后创建的先释放。
pub struct Device {
    compositor: Compositor,
    dwrite: IDWriteFactory,
    _d2d: ID2D1Device,
    _d2d_factory: ID2D1Factory1,
    _d3d: ID3D11Device,
    _d3d_context: ID3D11DeviceContext,
    _dxgi: IDXGIDevice,
}

impl Device {
    /// 创建共享设备。调用前 UI 线程必须已初始化 OLE 并创建 DispatcherQueue。
    pub fn new() -> Result<Self> {
        // 1. D3D11 硬件设备，BGRA 支持用于和 D2D 互操作。
        let mut d3d: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // SAFETY: 输出指针指向本函数栈上的 Option，调用期间有效。
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                Some(&mut context),
            )
        }
        .context("创建 D3D11 设备失败")?;
        let d3d = d3d.context("D3D11 设备为空")?;
        let context = context.context("D3D11 上下文为空")?;

        // 2. 取出 DXGI 设备，D2D 与合成设备都要用它。
        let dxgi: IDXGIDevice = d3d.cast().context("获取 IDXGIDevice 失败")?;

        // 3. D2D 工厂与设备。
        // SAFETY: 单线程工厂，选项指针为空表示默认配置。
        let factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .context("创建 D2D 工厂失败")?;
        // SAFETY: dxgi 由本函数创建并持有。
        let d2d: ID2D1Device =
            unsafe { factory.CreateDevice(&dxgi) }.context("创建 D2D 设备失败")?;

        // 4. DirectWrite 工厂，用于前景文字。
        // SAFETY: 共享工厂无额外参数。
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .context("创建 DirectWrite 工厂失败")?;

        // 5. 合成器。合成图形设备由每个场景各自创建（见 create_graphics_device）。
        let compositor = Compositor::new().context("创建 Compositor 失败")?;

        Ok(Self {
            compositor,
            dwrite,
            _d2d: d2d,
            _d2d_factory: factory,
            _d3d: d3d,
            _d3d_context: context,
            _dxgi: dxgi,
        })
    }

    /// 共享合成器。
    pub fn compositor(&self) -> &Compositor {
        &self.compositor
    }

    /// 为一个场景新建合成图形设备，共用同一个 D2D 设备。
    ///
    /// 实测：多个场景共用同一个合成图形设备时，只有第一个绘制表面会显示，
    /// 其余表面空白，重绘第一个也会丢内容；每个场景各自持有一个合成图形设备
    /// （仍然共用同一个 Compositor 与 D2D 设备）后全部正常。
    pub fn create_graphics_device(&self) -> Result<CompositionGraphicsDevice> {
        let interop: ICompositorInterop = self
            .compositor
            .cast()
            .context("获取 ICompositorInterop 失败")?;
        // SAFETY: d2d 由本结构创建并持有，当前线程已有 DispatcherQueue。
        unsafe { interop.CreateGraphicsDevice(&self._d2d) }.context("创建合成图形设备失败")
    }

    /// DirectWrite 工厂。
    pub fn dwrite(&self) -> &IDWriteFactory {
        &self.dwrite
    }
}
