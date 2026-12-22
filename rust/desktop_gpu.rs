//! Window-only WGC, with one capture buffer and one reusable CPU readback texture.
//! All COM objects live and die on the cache thread.
use super::{Duration, Frame, HWND, Instant, RECT};
use windows::{
    Foundation::TimeSpan,
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIDevice},
        },
        System::{
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            WinRT::{Direct3D11::*, Graphics::Capture::IGraphicsCaptureItemInterop, *},
        },
    },
    core::{Interface, factory},
};
trait Setup<T> {
    #[track_caller]
    fn setup(self) -> Option<T>;
}
impl<T> Setup<T> for windows::core::Result<T> {
    #[track_caller]
    fn setup(self) -> Option<T> {
        #[cfg(test)]
        if let Err(e) = &self {
            eprintln!(
                "WGC initialization failed at {}: {:?}",
                std::panic::Location::caller(),
                e.code()
            );
        }
        self.ok()
    }
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}
pub(super) struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    area: RECT,
    visible: RECT,
    hz: i64,
    _apartment: Apartment,
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
impl Capture {
    pub(super) fn open(hwnd: HWND, area: RECT) -> Option<Self> {
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        if !(1..=1280).contains(&w) || !(1..=800).contains(&h) {
            return None;
        }
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED).setup()?;
            let apartment = Apartment;
            if !GraphicsCaptureSession::IsSupported().setup()? {
                return None;
            }
            let mut hz = 0;
            QueryPerformanceFrequency(&mut hz).setup()?;
            if hz <= 0 {
                return None;
            }
            let item: GraphicsCaptureItem =
                factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .setup()?
                    .CreateForWindow(hwnd)
                    .setup()?;
            let size = item.Size().setup()?;
            #[cfg(test)]
            eprintln!(
                "WGC window {}x{}, capture item {}x{}",
                w, h, size.Width, size.Height
            );
            let mut visible = area;
            if size.Width != w || size.Height != h {
                use windows::Win32::Graphics::Dwm::*;
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    (&mut visible as *mut RECT).cast(),
                    size_of::<RECT>() as u32,
                )
                .setup()?;
                if visible.left < area.left
                    || visible.top < area.top
                    || visible.right > area.right
                    || visible.bottom > area.bottom
                    || size.Width <= 0
                    || size.Height <= 0
                    || visible.right - visible.left != size.Width
                    || visible.bottom - visible.top != size.Height
                {
                    return None;
                }
            }
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .setup()?;
            let device = device?;
            let context = context?;
            let dxgi: IDXGIDevice = device.cast().setup()?;
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .setup()?
                .cast()
                .setup()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                1,
                size,
            )
            .setup()?;
            let session = pool.CreateCaptureSession(&item).setup()?;
            session.SetIsCursorCaptureEnabled(false).setup()?;
            // Refuse an unrestricted stream on hosts that cannot throttle WGC.
            session
                .SetMinUpdateInterval(TimeSpan {
                    Duration: 1_000_000,
                })
                .setup()?;
            let mut staging = None;
            device
                .CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: size.Width as u32,
                        Height: size.Height as u32,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut staging),
                )
                .setup()?;
            let texture = staging?;
            session.StartCapture().setup()?;
            Some(Self {
                session,
                pool,
                context,
                texture,
                area,
                visible,
                hz,
                _apartment: apartment,
            })
        }
    }
    pub(super) fn set_period(&self, d: Duration) {
        let _ = self.session.SetMinUpdateInterval(TimeSpan {
            Duration: d.as_micros() as i64 * 10,
        });
    }
    pub(super) fn read(&self, area: RECT) -> Option<(Instant, Frame)> {
        if area != self.area {
            return None;
        }
        let frame = self.pool.TryGetNextFrame().ok()?;
        let result = self.convert(&frame);
        let _ = frame.Close();
        result
    }
    fn convert(&self, frame: &Direct3D11CaptureFrame) -> Option<(Instant, Frame)> {
        let area = self.area;
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        let v = self.visible;
        let (w, h) = (v.right - v.left, v.bottom - v.top);
        let size = frame.ContentSize().ok()?;
        if size.Width != w || size.Height != h {
            return None;
        }
        let timestamp = frame.SystemRelativeTime().ok()?.Duration;
        let mut qpc = 0;
        let now = Instant::now();
        unsafe { QueryPerformanceCounter(&mut qpc).ok()? }
        let ticks = (qpc as i128 * 10_000_000 / self.hz as i128) - timestamp as i128;
        if !(0..=1_500_000).contains(&ticks) {
            return None;
        }
        let at = now.checked_sub(Duration::from_nanos(ticks as u64 * 100))?;
        let surface: IDirect3DDxgiInterfaceAccess = frame.Surface().ok()?.cast().ok()?;
        unsafe {
            let src: ID3D11Texture2D = surface.GetInterface().ok()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            src.GetDesc(&mut desc);
            if desc.Width != w as u32
                || desc.Height != h as u32
                || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                || desc.SampleDesc.Count != 1
                || desc.MipLevels != 1
                || desc.ArraySize != 1
            {
                return None;
            }
            self.context.CopyResource(&self.texture, &src);
            self.context.Flush();
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            let mut tries = 0;
            while self
                .context
                .Map(
                    &self.texture,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut map),
                )
                .is_err()
            {
                if tries >= 4 {
                    return None;
                }
                tries += 1;
                std::thread::sleep(Duration::from_millis(1))
            }
            if map.pData.is_null() || map.RowPitch < w as u32 * 4 {
                self.context.Unmap(&self.texture, 0);
                return None;
            }
            // Preserve GetWindowRect coordinates without reading pixels outside the window.
            let mut rgb = vec![0u8; (width * height * 3) as usize];
            let origin = ((v.top - area.top) * width + v.left - area.left) as usize * 3;
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts(
                    map.pData.cast::<u8>().add(y * map.RowPitch as usize),
                    w as usize * 4,
                );
                let stride = w as usize * 3;
                let offset = origin + y * width as usize * 3;
                super::super::bgra_to_rgb(row, &mut rgb[offset..offset + stride]);
            }
            self.context.Unmap(&self.texture, 0);
            Some((
                at,
                Frame {
                    compositor: true,
                    width,
                    height,
                    rgb,
                    area,
                },
            ))
        }
    }
}
