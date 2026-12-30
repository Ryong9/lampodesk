//! Direct3D 11 device and display enumeration.

use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, DXGI_ERROR_NOT_FOUND, DXGI_OUTPUT_DESC,
};

use crate::video::DisplayRect;

/// A monitor attached to the desktop, together with the adapter that drives it. Desktop
/// Duplication only works with a device created on that same adapter.
pub struct Display {
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput1,
    pub rect: DisplayRect,
    pub adapter_name: String,
    /// Which adapter it is, as the system numbers them while it runs: two displays with the same
    /// one are driven by the same adapter, and one device reaches both.
    pub adapter_id: (u32, i32),
    /// The system's name for the monitor (`\\.\DISPLAY1`), NUL-terminated: what GDI knows it by.
    pub device_name: [u16; 32],
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

fn rect_of(desc: &DXGI_OUTPUT_DESC) -> DisplayRect {
    let r = desc.DesktopCoordinates;
    DisplayRect { left: r.left, top: r.top, width: r.right - r.left, height: r.bottom - r.top }
}

/// Lists attached displays, primary first (the primary display is the one at the desktop origin).
pub fn enumerate_displays() -> Result<Vec<Display>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1")?;
    let mut displays = Vec::new();
    for adapter_index in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e).context("EnumAdapters1"),
        };
        let described = unsafe { adapter.GetDesc1() }.ok();
        let adapter_name = described.as_ref().map(|d| wide_to_string(&d.Description)).unwrap_or_default();
        // One that does not say which it is stands apart from every other, by its place in the list.
        let adapter_id = described
            .map(|d| (d.AdapterLuid.LowPart, d.AdapterLuid.HighPart))
            .unwrap_or((u32::MAX - adapter_index, i32::MIN));
        for output_index in 0.. {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("EnumOutputs"),
            };
            let desc = unsafe { output.GetDesc() }.context("IDXGIOutput::GetDesc")?;
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            displays.push(Display {
                adapter: adapter.clone(),
                output: output.cast().context("IDXGIOutput1")?,
                rect: rect_of(&desc),
                adapter_name: adapter_name.clone(),
                adapter_id,
                device_name: desc.DeviceName,
            });
        }
    }
    displays.sort_by_key(|d| (d.rect.left != 0 || d.rect.top != 0, d.rect.left, d.rect.top));
    if displays.is_empty() {
        return Err(anyhow!("no display is attached to the desktop"));
    }
    Ok(displays)
}

pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

/// Creates a hardware device on `adapter` with video support, usable from several threads (the
/// encoder MFT calls into it from its own worker threads).
pub fn create_device(adapter: &IDXGIAdapter1) -> Result<Device> {
    let levels: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .context("D3D11CreateDevice")?;
    let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned no device"))?;
    let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned no context"))?;
    let multithread: ID3D11Multithread = context.cast().context("ID3D11Multithread")?;
    unsafe {
        let _ = multithread.SetMultithreadProtected(true);
    }
    Ok(Device { device, context })
}
