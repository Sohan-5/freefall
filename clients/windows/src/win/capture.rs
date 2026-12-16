//! Windows.Graphics.Capture. Full screen (the default): one capture item for
//! the chosen monitor. Private mode (opt-in): one item per top-level window of
//! the bound app instance, composited on black; no window means no frame,
//! and a failed window capture means no frame (never a fallback to the
//! monitor). D3D11 staging readback, then JPEG through WIC.
//!
//! Capture sessions stay open between frames, so Windows keeps its yellow
//! capture border around what is being shared for the whole run: the
//! system's own live indicator, next to the client's disclosure line.
//!
//! Fallback (opt-in, public #1266): where Windows.Graphics.Capture is not
//! supported, full screen can use DXGI Desktop Duplication of the monitor's
//! output instead, with its own device on that output's adapter. Windows
//! draws no border around it, so the user opts in and the disclosure line
//! says so ([`crate::capture_mode`]). Private mode never uses it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Capture, Frame};
use freefall_client_core::privacy::{CapturePlan, TargetBinding, WindowInfo};
use freefall_client_core::protocol::DisplayInfo;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter,
    IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{BOOL, Interface};

use super::jpeg::Jpeg;
use super::probe;
use crate::capture_mode::{self, CaptureMode};
use crate::frame::{self, Bgra, Layer};
use crate::winlist;

/// Whether this Windows reports Windows.Graphics.Capture as supported. A
/// failed check counts as unsupported, as before.
pub fn wgc_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("capture: {what}: {e}")
}

struct D3d {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// The WinRT wrapper the capture frame pools need; None for Desktop
    /// Duplication, which never touches WinRT.
    winrt: Option<IDirect3DDevice>,
}

impl D3d {
    /// The device for Windows.Graphics.Capture: the default adapter, wrapped for WinRT.
    fn new() -> Result<D3d, String> {
        Self::create(None, true)
    }

    /// A device on `adapter` (Desktop Duplication needs the output's own
    /// adapter) or on the default hardware adapter.
    fn create(adapter: Option<&IDXGIAdapter>, winrt: bool) -> Result<D3d, String> {
        let driver: D3D_DRIVER_TYPE = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // SAFETY: out pointers are valid for the call.
        unsafe {
            D3D11CreateDevice(
                adapter,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(err("D3D11 device"))?;
        let device = device.ok_or("capture: no D3D11 device")?;
        let context = context.ok_or("capture: no D3D11 context")?;
        // The frame pools are free-threaded: Windows uses this device from its
        // capture thread while ours copies and maps on the immediate context.
        // The immediate context is not thread-safe on its own.
        let guard: ID3D11Multithread = context.cast().map_err(err("D3D11 multithread"))?;
        // SAFETY: a valid context; the call only sets a flag.
        let _ = unsafe { guard.SetMultithreadProtected(true) };
        let winrt = if winrt {
            let dxgi: IDXGIDevice = device.cast().map_err(err("DXGI device"))?;
            // SAFETY: a valid DXGI device.
            let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
                .and_then(|i| i.cast())
                .map_err(err("WinRT device"))?;
            Some(winrt)
        } else {
            None
        };
        Ok(D3d { device, context, winrt })
    }

    fn winrt(&self) -> Result<&IDirect3DDevice, String> {
        self.winrt
            .as_ref()
            .ok_or_else(|| "capture: no WinRT device for Windows.Graphics.Capture".into())
    }

    fn read(&self, texture: &ID3D11Texture2D, size: SizeInt32) -> Result<Bgra, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid out pointer; the staging texture is created, copied,
        // mapped and unmapped on this thread, and read only while mapped.
        unsafe {
            texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut staging: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(err("staging texture"))?;
            let staging = staging.ok_or("capture: no staging texture")?;
            self.context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(err("map"))?;
            let w = (size.Width.max(1) as u32).min(desc.Width);
            let h = (size.Height.max(1) as u32).min(desc.Height);
            let pitch = mapped.RowPitch as usize;
            let row = w as usize * 4;
            // D3D11 guarantees `pitch` bytes per row except the last, which
            // may end right after its pixels: never claim more than that.
            let img = if mapped.pData.is_null() || h == 0 || row == 0 || pitch < row {
                Err("capture: short texture readback".into())
            } else {
                let len = pitch * (h as usize - 1) + row;
                let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, len);
                Bgra::from_rows(w, h, pitch, bytes)
            };
            self.context.Unmap(&staging, 0);
            img
        }
    }
}

/// One open capture: an item (monitor or window), its frame pool and session,
/// and the last frame (Windows only sends a frame when something changed).
struct Stream {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    last: Option<Bgra>,
}

impl Stream {
    fn open(d3d: &D3d, item: GraphicsCaptureItem) -> Result<Stream, String> {
        let size = item.Size().map_err(err("item size"))?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(d3d.winrt()?, FORMAT, 2, size).map_err(err("frame pool"))?;
        let session = pool.CreateCaptureSession(&item).map_err(err("session"))?;
        session.StartCapture().map_err(err("start"))?;
        Ok(Stream {
            pool,
            session,
            size,
            last: None,
        })
    }

    /// The newest frame: drain what Windows queued, keep the last, read it
    /// back. Waits for the first frame; later, an unchanged screen reuses the
    /// previous one.
    fn latest(&mut self, d3d: &D3d) -> Result<&Bgra, String> {
        let deadline = Instant::now()
            + if self.last.is_none() {
                FIRST_FRAME_WAIT
            } else {
                Duration::ZERO
            };
        loop {
            let mut newest = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                if let Some(old) = newest.replace(f) {
                    let _ = old.Close();
                }
            }
            if let Some(f) = newest {
                let content = f.ContentSize().map_err(err("content size"))?;
                if !frame::has_pixels(content.Width, content.Height) {
                    // A minimized or mid-resize window sends an empty frame:
                    // skip it (Recreate would fail with E_INVALIDARG) and keep
                    // the last frame, as for an unchanged screen.
                    let _ = f.Close();
                } else {
                    let surface = f.Surface().map_err(err("surface"))?;
                    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(err("surface access"))?;
                    // SAFETY: the surface wraps a D3D11 texture on our device.
                    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(err("texture"))?;
                    let img = d3d.read(&texture, content);
                    let _ = f.Close();
                    if content.Width != self.size.Width || content.Height != self.size.Height {
                        // The window or monitor changed size: new buffers for the next frames.
                        self.pool
                            .Recreate(d3d.winrt()?, FORMAT, 2, content)
                            .map_err(err("recreate"))?;
                        self.size = content;
                    }
                    self.last = Some(img?);
                }
            }
            if self.last.is_some() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.last
            .as_ref()
            .ok_or_else(|| "capture: Windows.Graphics.Capture sent no frame".into())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// One duplicated monitor (the fallback): a device on the output's own
/// adapter, the duplication, the output's rotation, and the last image
/// (Windows only hands one over when the screen changed).
struct Dup {
    d3d: D3d,
    dup: IDXGIOutputDuplication,
    turns: u32,
    last: Option<Bgra>,
}

impl Dup {
    /// Find the DXGI output showing `monitor` and duplicate it.
    fn open(monitor: HMONITOR) -> Result<Dup, String> {
        // SAFETY: plain factory creation.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(err("DXGI factory"))?;
        for a in 0.. {
            // SAFETY: index enumeration on a valid factory; NOT_FOUND ends it.
            let adapter = match unsafe { factory.EnumAdapters1(a) } {
                Ok(adapter) => adapter,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(err("DXGI adapter")(e)),
            };
            for o in 0.. {
                // SAFETY: as above, on a valid adapter.
                let output = match unsafe { adapter.EnumOutputs(o) } {
                    Ok(output) => output,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(err("DXGI output")(e)),
                };
                // SAFETY: a valid output.
                let desc = unsafe { output.GetDesc() }.map_err(err("DXGI output desc"))?;
                if desc.Monitor != monitor {
                    continue;
                }
                let adapter: IDXGIAdapter = adapter.cast().map_err(err("DXGI adapter"))?;
                let d3d = D3d::create(Some(&adapter), false)?;
                let output: IDXGIOutput1 = output.cast().map_err(err("DXGI output 1.1"))?;
                // SAFETY: a device created on this output's adapter.
                let dup = unsafe { output.DuplicateOutput(&d3d.device) }.map_err(err("Desktop Duplication"))?;
                return Ok(Dup {
                    d3d,
                    dup,
                    turns: capture_mode::quarter_turns(desc.Rotation.0),
                    last: None,
                });
            }
        }
        Err("capture: no DXGI output shows this monitor".into())
    }

    /// Take the newest image, if the screen changed. Waits for the first one;
    /// later, an unchanged screen keeps the previous image. Any error (the
    /// duplication is lost on a mode change, a full-screen app or the secure
    /// desktop) is returned, and the caller opens a new duplication next time.
    fn refresh(&mut self) -> Result<(), String> {
        let wait = if self.last.is_none() {
            FIRST_FRAME_WAIT.as_millis() as u32
        } else {
            0
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: valid out pointers; every acquired frame is released below.
        match unsafe { self.dup.AcquireNextFrame(wait, &mut info, &mut resource) } {
            Ok(()) => {
                // LastPresentTime 0: only the pointer moved; the image is unchanged.
                let image = if info.LastPresentTime == 0 && self.last.is_some() {
                    Ok(None)
                } else {
                    self.read(resource).map(Some)
                };
                // SAFETY: the frame acquired above, released once.
                let _ = unsafe { self.dup.ReleaseFrame() };
                if let Some(img) = image? {
                    self.last = Some(img);
                }
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
            Err(e) => return Err(err("Desktop Duplication frame")(e)),
        }
        match self.last {
            Some(_) => Ok(()),
            None => Err("capture: Desktop Duplication sent no frame".into()),
        }
    }

    fn read(&self, resource: Option<IDXGIResource>) -> Result<Bgra, String> {
        let texture: ID3D11Texture2D = resource
            .ok_or("capture: no desktop image")?
            .cast()
            .map_err(err("desktop texture"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a valid texture and out pointer.
        unsafe { texture.GetDesc(&mut desc) };
        let size = SizeInt32 {
            Width: desc.Width as i32,
            Height: desc.Height as i32,
        };
        Ok(frame::rotate_cw(self.d3d.read(&texture, size)?, self.turns))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Monitor {
    handle: HMONITOR,
    /// `[left, top, right, bottom]`, physical pixels.
    rect: [i32; 4],
}

unsafe extern "system" fn collect_monitor(m: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the &mut Vec<(HMONITOR, bool, RECT)> passed below.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, bool, RECT)>) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid monitor handle from the enumeration and a sized struct.
    if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
        out.push((m, info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcMonitor));
    }
    BOOL(1)
}

/// Monitors, the primary first: display 1 is the primary monitor.
fn monitors() -> Vec<Monitor> {
    let mut found: Vec<(HMONITOR, bool, RECT)> = Vec::new();
    // SAFETY: the callback only pushes into `found`, which outlives the call.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(collect_monitor), LPARAM(&mut found as *mut _ as isize)) };
    found.sort_by_key(|(_, primary, r)| (!primary, r.left, r.top));
    found
        .into_iter()
        .map(|(handle, _, r)| Monitor {
            handle,
            rect: [r.left, r.top, r.right, r.bottom],
        })
        .collect()
}

pub struct WinCapture {
    /// The Windows.Graphics.Capture device; None in the Desktop Duplication fallback.
    d3d: Option<D3d>,
    jpeg: Jpeg,
    monitors: Vec<Monitor>,
    /// Open streams: monitors keyed by -(display id), windows by HWND.
    streams: HashMap<isize, Stream>,
    /// The fallback's duplicated monitors, keyed by -(display id) like streams.
    dups: HashMap<isize, Dup>,
    /// Private mode: the bound app instance. None: full screen only.
    target: Option<TargetBinding>,
}

impl WinCapture {
    /// `mode` comes from [`capture_mode::choose`], which never picks Desktop
    /// Duplication for Private mode; checked again here.
    pub fn new(target: Option<TargetBinding>, mode: CaptureMode) -> Result<WinCapture, String> {
        capture_mode::choose(
            mode == CaptureMode::Wgc && wgc_supported(),
            target.is_some(),
            mode == CaptureMode::Duplication,
        )?;
        let monitors = monitors();
        if monitors.is_empty() {
            return Err("capture: no monitor".into());
        }
        Ok(WinCapture {
            d3d: match mode {
                CaptureMode::Wgc => Some(D3d::new()?),
                CaptureMode::Duplication => None,
            },
            jpeg: Jpeg::new()?,
            monitors,
            streams: HashMap::new(),
            dups: HashMap::new(),
            target,
        })
    }

    fn interop() -> Result<IGraphicsCaptureItemInterop, String> {
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(err("interop"))
    }

    /// Re-enumerate monitors and drop streams whose layout moved (#748).
    /// The session calls this at the top of every capture cycle, so
    /// bounds, the display list and the frame crop can never disagree
    /// with live window/input coordinates. Cheap (EnumDisplayMonitors
    /// only); a failed enumeration keeps the last known layout.
    fn refresh_layout(&mut self) {
        let fresh = monitors();
        if fresh.is_empty() {
            return;
        }
        let old_pairs: Vec<(isize, [i32; 4])> = self.monitors.iter().map(|m| (m.handle.0 as isize, m.rect)).collect();
        let new_pairs: Vec<(isize, [i32; 4])> = fresh.iter().map(|m| (m.handle.0 as isize, m.rect)).collect();
        for key in winlist::stale_monitor_keys(&old_pairs, &new_pairs) {
            self.streams.remove(&key);
            self.dups.remove(&key);
        }
        self.monitors = fresh;
    }

    fn monitor_stream(&mut self, display: u32) -> Result<(&Bgra, [i32; 4]), String> {
        self.refresh_layout();
        let m = *self
            .monitors
            .get(display.wrapping_sub(1) as usize)
            .ok_or("capture: unknown display")?;
        let key = -(display as isize);
        let Some(d3d) = &self.d3d else {
            return Ok((self.duplicated(key, m)?, m.rect));
        };
        let stream = match self.streams.entry(key) {
            Entry::Occupied(open) => open.into_mut(),
            Entry::Vacant(slot) => {
                // SAFETY: a monitor handle from EnumDisplayMonitors.
                let item: GraphicsCaptureItem =
                    unsafe { Self::interop()?.CreateForMonitor(m.handle) }.map_err(err("monitor item"))?;
                slot.insert(Stream::open(d3d, item)?)
            }
        };
        Ok((stream.latest(d3d)?, m.rect))
    }

    /// The fallback's newest image of monitor `m`. A failed duplication is
    /// dropped and opened again on the next frame. The image must match the
    /// monitor's size, so the crop to the plan's region stays exact.
    fn duplicated(&mut self, key: isize, m: Monitor) -> Result<&Bgra, String> {
        let dup = match self.dups.entry(key) {
            Entry::Occupied(open) => open.into_mut(),
            Entry::Vacant(slot) => slot.insert(Dup::open(m.handle)?),
        };
        if let Err(e) = dup.refresh() {
            self.dups.remove(&key);
            return Err(e);
        }
        let got = self.dups[&key].last.as_ref().map(|img| (img.width, img.height));
        let want = ((m.rect[2] - m.rect[0]) as u32, (m.rect[3] - m.rect[1]) as u32);
        if got != Some(want) {
            self.dups.remove(&key);
            return Err(format!(
                "capture: Desktop Duplication image is {got:?}, the monitor {}x{}",
                want.0, want.1
            ));
        }
        self.dups[&key]
            .last
            .as_ref()
            .ok_or_else(|| "capture: Desktop Duplication sent no frame".into())
    }

    fn window_image(&mut self, hwnd: isize) -> Result<&Bgra, String> {
        // Private mode never runs without Windows.Graphics.Capture (checked in new()).
        let d3d = self
            .d3d
            .as_ref()
            .ok_or("capture: Private mode needs Windows.Graphics.Capture")?;
        let stream = match self.streams.entry(hwnd) {
            Entry::Occupied(open) => open.into_mut(),
            Entry::Vacant(slot) => {
                // SAFETY: a top-level window handle of the bound target, checked by the caller.
                let item: GraphicsCaptureItem =
                    unsafe { Self::interop()?.CreateForWindow(probe::hwnd(hwnd)) }.map_err(err("window item"))?;
                slot.insert(Stream::open(d3d, item)?)
            }
        };
        stream.latest(d3d)
    }

    fn encode(&self, img: Bgra, owner: Option<TargetBinding>) -> Result<Frame, String> {
        let img = frame::downscale(img, frame::MAX_WIDTH);
        Ok(Frame {
            jpeg: self.jpeg.encode(&img)?,
            width: img.width,
            height: img.height,
            owner,
        })
    }
}

fn intersect(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = (a[0] + a[2]).min(b[0] + b[2]);
    let y2 = (a[1] + a[3]).min(b[1] + b[3]);
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2 - x1, y2 - y1])
}

impl Capture for WinCapture {
    fn refresh(&mut self) {
        self.refresh_layout();
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        // Per-monitor DPI aware: points are physical pixels on Windows.
        self.monitors
            .iter()
            .enumerate()
            .map(|(i, m)| DisplayInfo {
                id: i as u32 + 1,
                width_pt: (m.rect[2] - m.rect[0]) as f64,
                height_pt: (m.rect[3] - m.rect[1]) as f64,
                scale: 1.0,
                origin: [m.rect[0] as f64, m.rect[1] as f64],
            })
            .collect()
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        // Layout is refreshed by the session (refresh()) before this read
        // each capture cycle; never the startup layout (#748).
        let m = self.monitors.get(display.checked_sub(1)? as usize)?;
        Some([
            m.rect[0] as f64,
            m.rect[1] as f64,
            (m.rect[2] - m.rect[0]) as f64,
            (m.rect[3] - m.rect[1]) as f64,
        ])
    }

    fn windows(&self) -> Vec<WindowInfo> {
        probe::windows().into_iter().map(|(_, w)| w).collect()
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let Some(keep) = &plan.keep else {
            // Full screen: the monitor, cropped to the plan's region.
            let (img, rect) = self.monitor_stream(display)?;
            let img = frame::crop(img, [rect[0] as f64, rect[1] as f64], plan.region)?;
            return self.encode(img, None);
        };
        // Private mode: only the bound instance's own windows, each from its
        // own capture item. Anything missing fails closed.
        let target = self.target.ok_or("capture: Private mode without a bound target")?;
        let windows = probe::windows();
        let order = winlist::paint_order(&windows, target);
        let mut wanted: Vec<(isize, [f64; 4], [f64; 4])> = Vec::new();
        for (hwnd, rect) in order {
            // The app the window belongs to (a Store app frame: the app, not the frame host).
            let (pid, _) = probe::owner_of(probe::hwnd(hwnd));
            if pid != target.pid || probe::start_time(pid) != Some(target.start_time) {
                return Err("capture: a window changed owner".into());
            }
            for k in keep {
                if let Some(part) = intersect(rect, *k) {
                    wanted.push((hwnd, rect, part));
                }
            }
        }
        if wanted.is_empty() {
            return Err("capture: no window of the target app on screen".into());
        }
        // Close streams of windows that are gone; the monitor streams stay.
        let live: Vec<isize> = wanted.iter().map(|(h, _, _)| *h).collect();
        self.streams.retain(|k, _| *k < 0 || live.contains(k));
        let mut images: Vec<(Bgra, [f64; 4], [f64; 4])> = Vec::new();
        for (hwnd, rect, part) in wanted {
            let img = self.window_image(hwnd)?.clone();
            // Checked again after the read: a Store frame can be handed to
            // another app between the check above and the capture. Its pixels
            // are dropped, never composited.
            let (pid, _) = probe::owner_of(probe::hwnd(hwnd));
            if pid != target.pid || probe::start_time(pid) != Some(target.start_time) {
                self.streams.remove(&hwnd);
                continue;
            }
            images.push((img, rect, part));
        }
        if images.is_empty() {
            return Err("capture: no window of the target app on screen".into());
        }
        let layers: Vec<Layer> = images
            .iter()
            .map(|(image, rect, part)| Layer {
                image,
                origin: [rect[0], rect[1]],
                keep: *part,
            })
            .collect();
        let img = frame::composite(plan.region, &layers);
        self.encode(img, Some(target))
    }
}
