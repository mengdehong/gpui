use std::{
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use windows::{
    Win32::{
        Foundation::{E_FAIL, S_OK, WAIT_ABANDONED, WAIT_TIMEOUT},
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Device1,
                ID3D11DeviceContext, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter, IDXGIDevice,
                IDXGIKeyedMutex, IDXGIResource1,
            },
        },
    },
    core::{Error, Interface, PCWSTR, Result},
};

use crate::{ImportFeedback, Presentation};

const FRAME_KEY: u64 = 0;

#[derive(Clone)]
pub struct Target(ID3D11Device, Arc<AtomicBool>);

impl Target {
    pub fn new(device: ID3D11Device) -> Self {
        Self::with_hdr_support(device, Arc::default())
    }

    pub fn with_hdr_support(device: ID3D11Device, hdr: Arc<AtomicBool>) -> Self {
        Self(device, hdr)
    }

    pub fn supports_hdr(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }

    pub fn adapter(&self) -> Result<IDXGIAdapter> {
        unsafe { self.0.cast::<IDXGIDevice>()?.GetAdapter() }
    }
}

pub struct Slot {
    pub ten_bit: bool,
    size: [u32; 2],
    local: ID3D11Texture2D,
    shared: ID3D11Texture2D,
    producer_mutex: IDXGIKeyedMutex,
    consumer_view: ID3D11Texture2D,
    consumer_mutex: IDXGIKeyedMutex,
}

impl Slot {
    pub fn new(device: &ID3D11Device, target: &Target, size: [u32; 2]) -> Result<Self> {
        Self::with_bit_depth(device, target, size, false)
    }

    pub fn with_bit_depth(
        device: &ID3D11Device,
        target: &Target,
        size: [u32; 2],
        ten_bit: bool,
    ) -> Result<Self> {
        let mut desc = texture_desc_with_bit_depth(size, ten_bit);
        let local = create_texture(device, &desc)?;
        desc.MiscFlags =
            (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX).0 as u32;
        let shared = create_texture(device, &desc)?;
        let resource = shared.cast::<IDXGIResource1>()?;
        let consumer = target.0.cast::<ID3D11Device1>()?;
        let consumer_view: ID3D11Texture2D = unsafe {
            let handle = resource.CreateSharedHandle(
                None,
                (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
                PCWSTR::null(),
            )?;
            let _handle = OwnedHandle::from_raw_handle(handle.0);
            consumer.OpenSharedResource1(handle)?
        };
        Ok(Self {
            ten_bit,
            size,
            local,
            producer_mutex: shared.cast()?,
            consumer_mutex: consumer_view.cast()?,
            shared,
            consumer_view,
        })
    }

    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    pub fn render_target(&mut self) -> &ID3D11Texture2D {
        &self.local
    }

    pub fn publish(
        self: &Arc<Self>,
        context: &ID3D11DeviceContext,
        feedback: Arc<ImportFeedback>,
    ) -> Result<Frame> {
        self.publish_with_presentation(context, feedback, Presentation::default())
    }

    pub fn publish_with_presentation(
        self: &Arc<Self>,
        context: &ID3D11DeviceContext,
        feedback: Arc<ImportFeedback>,
        presentation: Presentation,
    ) -> Result<Frame> {
        acquire(&self.producer_mutex)?;
        unsafe {
            context.CopyResource(&self.shared, &self.local);
            context.Flush();
            let release = self.producer_mutex.ReleaseSync(FRAME_KEY);
            self.local.GetDevice()?.GetDeviceRemovedReason()?;
            release?;
        }
        Ok(Frame {
            slot: self.clone(),
            feedback,
            presentation,
        })
    }
}

pub struct Frame {
    pub presentation: Presentation,
    slot: Arc<Slot>,
    feedback: Arc<ImportFeedback>,
}

impl Frame {
    pub fn size(&self) -> [u32; 2] {
        self.slot.size()
    }

    pub fn reject_import(&self, reason: impl FnOnce() -> String) {
        self.feedback.reject(reason);
    }

    pub fn producer_texture(&self, producer: &ID3D11Device) -> Result<&ID3D11Texture2D> {
        if unsafe { self.slot.local.GetDevice()? } != *producer {
            return Err(Error::new(E_FAIL, "视频帧来自旧的 D3D11 解码设备"));
        }
        Ok(&self.slot.local)
    }

    pub fn copy_into(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        [x, y]: [u32; 2],
    ) -> Result<()> {
        if unsafe { self.slot.consumer_view.GetDevice()? } != *device {
            return Err(Error::new(E_FAIL, "视频帧与当前 D3D11 渲染设备不匹配"));
        }
        acquire(&self.slot.consumer_mutex)?;
        unsafe {
            context.CopySubresourceRegion(texture, 0, x, y, 0, &self.slot.consumer_view, 0, None);
            context.Flush();
            self.slot.consumer_mutex.ReleaseSync(FRAME_KEY)?;
            device.GetDeviceRemovedReason()
        }
    }
}

pub fn texture_desc(size: [u32; 2]) -> D3D11_TEXTURE2D_DESC {
    texture_desc_with_bit_depth(size, false)
}

pub fn texture_desc_with_bit_depth(
    [width, height]: [u32; 2],
    ten_bit: bool,
) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: if ten_bit {
            windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R10G10B10A2_UNORM
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        ..Default::default()
    }
}

pub fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    unsafe { device.CreateTexture2D(desc, None, Some(&mut texture))? };
    texture.ok_or_else(|| Error::new(E_FAIL, "D3D11 未返回纹理"))
}

fn acquire(mutex: &IDXGIKeyedMutex) -> Result<()> {
    let status =
        unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), FRAME_KEY, 0) };
    match status {
        S_OK => Ok(()),
        status if status.0 == WAIT_TIMEOUT.0 as i32 => {
            Err(Error::new(E_FAIL, "D3D11 共享视频纹理仍在使用"))
        }
        status if status.0 == WAIT_ABANDONED.0 as i32 => {
            Err(Error::new(E_FAIL, "D3D11 共享视频纹理失效"))
        }
        status => Err(Error::from_hresult(status)),
    }
}
