use std::{
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use windows::{
    Win32::{
        Foundation::{E_FAIL, GENERIC_ALL, S_OK, WAIT_ABANDONED, WAIT_TIMEOUT},
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_SHARED,
                D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                ID3D11Device, ID3D11Device1, ID3D11Device5, ID3D11DeviceContext,
                ID3D11DeviceContext4, ID3D11Fence, ID3D11ShaderResourceView, ID3D11Texture2D,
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
const ACQUIRE_TIMEOUT_MS: u32 = 250;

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

    pub fn device(&self) -> &ID3D11Device {
        &self.0
    }

    pub fn adapter(&self) -> Result<IDXGIAdapter> {
        unsafe { self.0.cast::<IDXGIDevice>()?.GetAdapter() }
    }
}

struct FenceSync {
    producer_ready: ID3D11Fence,
    consumer_ready: ID3D11Fence,
    consumer_release: ID3D11Fence,
    producer_release: ID3D11Fence,
    ready_seq: AtomicU64,
    release_seq: AtomicU64,
}

enum SlotSync {
    Fence(FenceSync),
    KeyedMutex {
        producer: IDXGIKeyedMutex,
        consumer: IDXGIKeyedMutex,
    },
}

pub struct Slot {
    pub ten_bit: bool,
    size: [u32; 2],
    shared: ID3D11Texture2D,
    consumer_texture: ID3D11Texture2D,
    consumer_srv: ID3D11ShaderResourceView,
    sync: SlotSync,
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
        if let Ok(slot) = Self::new_fenced(device, target, size, ten_bit) {
            return Ok(slot);
        }
        Self::new_keyed_mutex(device, target, size, ten_bit)
    }

    fn new_fenced(
        device: &ID3D11Device,
        target: &Target,
        size: [u32; 2],
        ten_bit: bool,
    ) -> Result<Self> {
        let producer5 = device.cast::<ID3D11Device5>()?;
        let consumer5 = target.0.cast::<ID3D11Device5>()?;
        let _ = unsafe { device.GetImmediateContext()? }.cast::<ID3D11DeviceContext4>()?;
        let _ = unsafe { target.0.GetImmediateContext()? }.cast::<ID3D11DeviceContext4>()?;
        let (producer_ready, consumer_ready) = create_shared_fence_pair(&producer5, &consumer5)?;
        let (consumer_release, producer_release) =
            create_shared_fence_pair(&consumer5, &producer5)?;

        let mut desc = texture_desc_with_bit_depth(size, ten_bit);
        desc.MiscFlags = (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32;
        let shared = create_texture(device, &desc)?;
        let (consumer_texture, consumer_srv) = open_shared_srv(&shared, &target.0)?;

        Ok(Self {
            ten_bit,
            size,
            shared,
            consumer_texture,
            consumer_srv,
            sync: SlotSync::Fence(FenceSync {
                producer_ready,
                consumer_ready,
                consumer_release,
                producer_release,
                ready_seq: AtomicU64::new(0),
                release_seq: AtomicU64::new(0),
            }),
        })
    }

    fn new_keyed_mutex(
        device: &ID3D11Device,
        target: &Target,
        size: [u32; 2],
        ten_bit: bool,
    ) -> Result<Self> {
        let mut desc = texture_desc_with_bit_depth(size, ten_bit);
        desc.MiscFlags =
            (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX).0 as u32;
        let shared = create_texture(device, &desc)?;
        let (consumer_texture, consumer_srv) = open_shared_srv(&shared, &target.0)?;

        Ok(Self {
            ten_bit,
            size,
            sync: SlotSync::KeyedMutex {
                producer: shared.cast()?,
                consumer: consumer_texture.cast()?,
            },
            shared,
            consumer_texture,
            consumer_srv,
        })
    }

    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    pub fn uses_fence(&self) -> bool {
        matches!(self.sync, SlotSync::Fence(_))
    }

    pub fn render_into<E>(
        self: &Arc<Self>,
        context: &ID3D11DeviceContext,
        feedback: Arc<ImportFeedback>,
        presentation: Presentation,
        mirrored: bool,
        draw: impl FnOnce(&ID3D11Texture2D) -> std::result::Result<(), E>,
    ) -> Result<std::result::Result<Frame, E>> {
        match &self.sync {
            SlotSync::Fence(fence) => {
                let ctx4 = context.cast::<ID3D11DeviceContext4>()?;
                let wait_release = fence.release_seq.load(Ordering::Acquire);
                if wait_release > 0 {
                    unsafe { ctx4.Wait(&fence.producer_release, wait_release)? };
                }
                if let Err(error) = draw(&self.shared) {
                    return Ok(Err(error));
                }
                let ready_value = fence.ready_seq.load(Ordering::Relaxed) + 1;
                unsafe {
                    ctx4.Signal(&fence.producer_ready, ready_value)?;
                    context.Flush();
                    self.shared.GetDevice()?.GetDeviceRemovedReason()?;
                }
                fence.ready_seq.store(ready_value, Ordering::Release);
                Ok(Ok(Frame {
                    presentation,
                    mirrored,
                    slot: self.clone(),
                    feedback,
                    ready_value,
                    ready_waited: AtomicBool::new(false),
                }))
            }
            SlotSync::KeyedMutex { producer, .. } => {
                acquire(producer)?;
                let draw_result = draw(&self.shared);
                unsafe {
                    context.Flush();
                    let release = producer.ReleaseSync(FRAME_KEY);
                    self.shared.GetDevice()?.GetDeviceRemovedReason()?;
                    release?;
                }
                match draw_result {
                    Ok(()) => Ok(Ok(Frame {
                        presentation,
                        mirrored,
                        slot: self.clone(),
                        feedback,
                        ready_value: 0,
                        ready_waited: AtomicBool::new(true),
                    })),
                    Err(error) => Ok(Err(error)),
                }
            }
        }
    }
}

pub struct Frame {
    pub presentation: Presentation,
    pub mirrored: bool,
    slot: Arc<Slot>,
    feedback: Arc<ImportFeedback>,
    ready_value: u64,
    ready_waited: AtomicBool,
}

impl Frame {
    pub fn size(&self) -> [u32; 2] {
        self.slot.size()
    }

    pub fn uses_fence(&self) -> bool {
        self.slot.uses_fence()
    }

    pub fn reject_import(&self, reason: impl FnOnce() -> String) {
        self.feedback.reject(reason);
    }

    pub fn with_producer_texture<T, E>(
        &self,
        producer: &ID3D11Device,
        context: &ID3D11DeviceContext,
        read: impl FnOnce(&ID3D11Texture2D) -> std::result::Result<T, E>,
    ) -> Result<std::result::Result<T, E>> {
        if unsafe { self.slot.shared.GetDevice()? } != *producer {
            return Err(Error::new(E_FAIL, "视频帧来自旧的 D3D11 解码设备"));
        }
        match &self.slot.sync {
            SlotSync::Fence(_) => Ok(read(&self.slot.shared)),
            SlotSync::KeyedMutex { producer: mutex, .. } => {
                acquire(mutex)?;
                let result = read(&self.slot.shared);
                unsafe {
                    context.Flush();
                    let release = mutex.ReleaseSync(FRAME_KEY);
                    producer.GetDeviceRemovedReason()?;
                    release?;
                }
                Ok(result)
            }
        }
    }

    pub fn draw_with_srv<T, E>(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        draw: impl FnOnce(&ID3D11ShaderResourceView) -> std::result::Result<T, E>,
    ) -> Result<std::result::Result<T, E>> {
        if unsafe { self.slot.consumer_texture.GetDevice()? } != *device {
            return Err(Error::new(E_FAIL, "视频帧与当前 D3D11 渲染设备不匹配"));
        }
        match &self.slot.sync {
            SlotSync::Fence(fence) => {
                let ctx4 = context.cast::<ID3D11DeviceContext4>()?;
                if self.ready_value > 0 && !self.ready_waited.load(Ordering::Acquire) {
                    unsafe { ctx4.Wait(&fence.consumer_ready, self.ready_value)? };
                    self.ready_waited.store(true, Ordering::Release);
                }
                let result = draw(&self.slot.consumer_srv);
                if result.is_ok() {
                    let next_release = fence.release_seq.load(Ordering::Relaxed) + 1;
                    unsafe { ctx4.Signal(&fence.consumer_release, next_release)? };
                    fence.release_seq.store(next_release, Ordering::Release);
                }
                Ok(result)
            }
            SlotSync::KeyedMutex { consumer, .. } => {
                acquire(consumer)?;
                let result = draw(&self.slot.consumer_srv);
                unsafe {
                    context.Flush();
                    let release = consumer.ReleaseSync(FRAME_KEY);
                    device.GetDeviceRemovedReason()?;
                    release?;
                }
                Ok(result)
            }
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

fn create_shared_fence_pair(
    creator: &ID3D11Device5,
    opener: &ID3D11Device5,
) -> Result<(ID3D11Fence, ID3D11Fence)> {
    let mut local: Option<ID3D11Fence> = None;
    unsafe { creator.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut local)? };
    let local = local.ok_or_else(|| Error::new(E_FAIL, "D3D11 未返回共享 Fence"))?;
    let mut remote: Option<ID3D11Fence> = None;
    unsafe {
        let handle = local.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())?;
        let _handle = OwnedHandle::from_raw_handle(handle.0);
        opener.OpenSharedFence(handle, &mut remote)?;
    }
    let remote = remote.ok_or_else(|| Error::new(E_FAIL, "D3D11 未能打开共享 Fence"))?;
    Ok((local, remote))
}

fn open_shared_srv(
    shared: &ID3D11Texture2D,
    consumer_device: &ID3D11Device,
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
    let resource = shared.cast::<IDXGIResource1>()?;
    let consumer1 = consumer_device.cast::<ID3D11Device1>()?;
    let consumer_texture: ID3D11Texture2D = unsafe {
        let handle = resource.CreateSharedHandle(
            None,
            (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
            PCWSTR::null(),
        )?;
        let _handle = OwnedHandle::from_raw_handle(handle.0);
        consumer1.OpenSharedResource1(handle)?
    };
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    unsafe { consumer_device.CreateShaderResourceView(&consumer_texture, None, Some(&mut srv))? };
    let srv = srv.ok_or_else(|| Error::new(E_FAIL, "D3D11 未返回共享视频纹理视图"))?;
    Ok((consumer_texture, srv))
}

fn acquire(mutex: &IDXGIKeyedMutex) -> Result<()> {
    let status = unsafe {
        (Interface::vtable(mutex).AcquireSync)(
            Interface::as_raw(mutex),
            FRAME_KEY,
            ACQUIRE_TIMEOUT_MS,
        )
    };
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
