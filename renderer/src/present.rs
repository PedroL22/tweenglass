// SPDX-License-Identifier: GPL-3.0-or-later
//! Click-through fullscreen overlay: a wlr-layer-shell surface (layer OVERLAY,
//! empty input region, no keyboard) presented with Vulkan on the chosen GPU, so
//! the user's lsfg-vk implicit layer hooks our swapchain and interpolates
//! between the frames we present.
//!
//! Frame path. The capture thread uploads each new frame into a device-local
//! slot image and only then returns the PipeWire buffer:
//! * dma-buf (zero copy on the CPU): KWin's linear buffer is imported as a
//!   VkBuffer and copied on the GPU (~1 ms), so we never pin one of KWin's few
//!   buffers while it is on screen (that starved the cast in phase 0);
//! * shared memory: memcpy into a HOST_COHERENT staging buffer (coherent by
//!   Vulkan's guarantee — a raw dma-buf of system memory is not, see
//!   overlay.py's cache_flusher), then a GPU copy.
//! The presenter thread blits the newest slot, letterboxed, into the swapchain
//! and presents only when a new frame arrives (or on resize): every present is
//! a base frame for lsfg-vk.

use crate::filter::{self, FilterChain};
use crate::hud::Hud;
use anyhow::{anyhow, bail, Context, Result};
use ash::vk;
use std::ffi::{c_void, CStr};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_compositor, wl_region, wl_registry, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const SLOTS: usize = 4;
const SRC_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
/// Imported dma-bufs kept alive for reuse (KWin cycles through a handful).
const IMPORT_CACHE: usize = 8;
/// 4-byte samples the GPU copies out of each dma-buf frame for duplicate
/// detection. Reading the dma-buf on the CPU needs DMA_BUF_IOCTL_SYNC, which
/// costs ~9 ms per 1440p frame; this costs nothing measurable.
const DEDUPE_SAMPLES: usize = 4096;

// ---------------------------------------------------------------------------
// GPU context shared by both threads

pub struct Gpu {
    entry: ash::Entry,
    instance: ash::Instance,
    pdev: vk::PhysicalDevice,
    pub name: String,
    device: ash::Device,
    queue: vk::Queue,
    /// vkQueueSubmit/vkQueuePresentKHR need external synchronisation: the
    /// capture thread uploads while the presenter presents.
    queue_lock: Mutex<()>,
    queue_family: u32,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    ext_fd: Option<ash::khr::external_memory_fd::Device>,
}

impl Gpu {
    fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Result<u32> {
        (0..self.mem_props.memory_type_count)
            .find(|&i| bits & (1 << i) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(want))
            .ok_or_else(|| anyhow!("no memory type with {want:?} in {bits:#b}"))
    }

    pub fn dmabuf_import(&self) -> bool {
        self.ext_fd.is_some()
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn barrier(
    gpu: &Gpu,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    from: vk::ImageLayout,
    to: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) {
    let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
    let b = vk::ImageMemoryBarrier::default()
        .old_layout(from)
        .new_layout(to)
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(range);
    unsafe {
        gpu.device.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[b],
        );
    }
}

// ---------------------------------------------------------------------------
// Slot images and the upload side (capture thread)

/// Device-local copy of one captured frame.
struct SlotImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
    initialized: bool,
}

impl SlotImage {
    fn new(gpu: &Gpu, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let image = gpu.device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(SRC_FORMAT)
                    .extent(vk::Extent3D { width, height, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let req = gpu.device.get_image_memory_requirements(image);
            let ty = gpu.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            let memory = gpu
                .device
                .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)?;
            gpu.device.bind_image_memory(image, memory, 0)?;
            let view = filter::view(&gpu.device, image, SRC_FORMAT)?;
            Ok(Self { image, memory, view, width, height, initialized: false })
        }
    }

    fn destroy(self, gpu: &Gpu) {
        unsafe {
            gpu.device.destroy_image_view(self.view, None);
            gpu.device.destroy_image(self.image, None);
            gpu.device.free_memory(self.memory, None);
        }
    }
}

/// A persistently mapped HOST_COHERENT transfer-source buffer.
struct Staging {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: usize,
}

impl Staging {
    fn new(gpu: &Gpu, size: usize, usage: vk::BufferUsageFlags) -> Result<Self> {
        unsafe {
            let buffer = gpu.device.create_buffer(&vk::BufferCreateInfo::default().size(size as u64).usage(usage), None)?;
            let req = gpu.device.get_buffer_memory_requirements(buffer);
            let ty = gpu.memory_type(
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            let memory = gpu
                .device
                .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)?;
            gpu.device.bind_buffer_memory(buffer, memory, 0)?;
            let ptr = gpu.device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8;
            Ok(Self { buffer, memory, ptr, size })
        }
    }

    fn destroy(self, gpu: &Gpu) {
        unsafe {
            gpu.device.unmap_memory(self.memory);
            gpu.device.destroy_buffer(self.buffer, None);
            gpu.device.free_memory(self.memory, None);
        }
    }
}

/// A dma-buf imported as a VkBuffer (linear layout), keyed by its inode.
struct Import {
    key: (u64, u64),
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
}

impl Import {
    fn new(gpu: &Gpu, fd: RawFd, key: (u64, u64)) -> Result<Self> {
        let ext = gpu.ext_fd.as_ref().ok_or_else(|| anyhow!("dma-buf import not supported by {}", gpu.name))?;
        let size = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
        if size <= 0 {
            bail!("can't size the dma-buf");
        }
        let size = size as u64;
        unsafe {
            let mut ext_info =
                vk::ExternalMemoryBufferCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let buffer = gpu.device.create_buffer(
                &vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::TRANSFER_SRC).push_next(&mut ext_info),
                None,
            )?;
            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            ext.get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, fd, &mut fd_props)
                .context("vkGetMemoryFdPropertiesKHR")?;
            let req = gpu.device.get_buffer_memory_requirements(buffer);
            let bits = req.memory_type_bits & fd_props.memory_type_bits;
            let ty = gpu.memory_type(bits, vk::MemoryPropertyFlags::empty())?;
            // Vulkan takes ownership of the fd on success: give it a duplicate.
            let dup = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0);
            if dup < 0 {
                gpu.device.destroy_buffer(buffer, None);
                bail!("dup dma-buf fd");
            }
            let mut import =
                vk::ImportMemoryFdInfoKHR::default().handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT).fd(dup);
            let memory = match gpu.device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(size.max(req.size)).memory_type_index(ty).push_next(&mut import),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    libc::close(dup);
                    gpu.device.destroy_buffer(buffer, None);
                    return Err(anyhow!("import dma-buf: {e}"));
                }
            };
            gpu.device.bind_buffer_memory(buffer, memory, 0)?;
            Ok(Self { key, buffer, memory, size })
        }
    }

    fn destroy(self, gpu: &Gpu) {
        unsafe {
            gpu.device.destroy_buffer(self.buffer, None);
            gpu.device.free_memory(self.memory, None);
        }
    }
}

struct Uploader {
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    staging: Option<Staging>,
    readback: Staging, // DEDUPE_SAMPLES x 4 bytes copied out of dma-buf frames
    imports: Vec<Import>, // most recently used last
    last_dmabuf_hash: Option<u64>,
}

// The raw pointers inside (mapped staging) are only touched by the thread that
// holds the Uploader's mutex.
unsafe impl Send for Uploader {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SlotState {
    Free,
    Writing,
    Ready,
    /// Being drawn by the presenter right now.
    InFlight,
    /// On screen: kept to redraw after a resize, freed when a newer frame is shown.
    Shown,
}

struct Slot {
    image: Option<SlotImage>,
    state: SlotState,
    seq: u64,
    arrived: Option<Instant>, // when the capture received this frame
}

pub enum Source<'a> {
    Shm { bytes: &'a [u8], stride: u32 },
    DmaBuf { fd: RawFd, offset: u32, stride: u32 },
}

/// Hand-off between the capture thread (writer) and the presenter (reader).
pub struct FrameSlots {
    gpu: Arc<Gpu>,
    slots: Mutex<Vec<Slot>>,
    ready: Condvar,
    uploader: Mutex<Uploader>,
    seq: AtomicU64,
    pub replaced: AtomicU64,
    pub dropped: AtomicU64,
    pub upload_us: AtomicU64,
    pub sync_us: AtomicU64,
    quit: AtomicBool,
}

impl FrameSlots {
    fn new(gpu: Arc<Gpu>) -> Result<Self> {
        let uploader = unsafe {
            let pool = gpu.device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmd = gpu
                .device
                .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))?[0];
            let fence = gpu.device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let readback = Staging::new(&gpu, DEDUPE_SAMPLES * 4, vk::BufferUsageFlags::TRANSFER_DST)?;
            Uploader { pool, cmd, fence, staging: None, readback, imports: Vec::new(), last_dmabuf_hash: None }
        };
        Ok(Self {
            slots: Mutex::new((0..SLOTS).map(|_| Slot { image: None, state: SlotState::Free, seq: 0, arrived: None }).collect()),
            ready: Condvar::new(),
            uploader: Mutex::new(uploader),
            seq: AtomicU64::new(0),
            replaced: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            upload_us: AtomicU64::new(0),
            sync_us: AtomicU64::new(0),
            quit: AtomicBool::new(false),
            gpu,
        })
    }

    pub fn dmabuf_import(&self) -> bool {
        self.gpu.dmabuf_import()
    }

    /// Upload one BGRx/BGRA frame into a free slot and mark it ready (newest
    /// wins). Returns once the GPU copy has finished, so the caller may hand the
    /// source buffer back to PipeWire right away. Returns false when a dma-buf
    /// frame turned out to repeat the previous one (the caller already dedupes
    /// shared-memory frames on the CPU, where reading is cheap).
    pub fn upload(&self, width: u32, height: u32, src: Source, arrived: Instant) -> Result<bool> {
        let t0 = Instant::now();
        let idx = {
            let mut slots = self.slots.lock().unwrap();
            let pick = slots
                .iter()
                .position(|s| s.state == SlotState::Free)
                .or_else(|| slots.iter().position(|s| s.state == SlotState::Ready));
            let Some(i) = pick else {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return Ok(true); // every slot busy: the presenter is behind, skip this frame
            };
            if slots[i].state == SlotState::Ready {
                self.replaced.fetch_add(1, Ordering::Relaxed);
            }
            slots[i].state = SlotState::Writing;
            i
        };
        let mut image = self.slots.lock().unwrap()[idx].image.take();
        let result = self.upload_into(&mut image, width, height, src);
        let mut slots = self.slots.lock().unwrap();
        slots[idx].image = image;
        let fresh = match result {
            Ok(fresh) => fresh,
            Err(e) => {
                slots[idx].state = SlotState::Free;
                return Err(e);
            }
        };
        if !fresh {
            slots[idx].state = SlotState::Free; // same content as the last frame
            return Ok(false);
        }
        for s in slots.iter_mut().filter(|s| s.state == SlotState::Ready) {
            s.state = SlotState::Free; // an older frame nobody presented yet
            self.replaced.fetch_add(1, Ordering::Relaxed);
        }
        slots[idx].state = SlotState::Ready;
        slots[idx].arrived = Some(arrived);
        slots[idx].seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        drop(slots);
        self.ready.notify_one();
        self.upload_us.store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        Ok(true)
    }

    fn upload_into(&self, image: &mut Option<SlotImage>, width: u32, height: u32, src: Source) -> Result<bool> {
        let is_dmabuf = matches!(src, Source::DmaBuf { .. });
        let gpu = &*self.gpu;
        if image.as_ref().map_or(true, |i| (i.width, i.height) != (width, height)) {
            if let Some(old) = image.take() {
                old.destroy(gpu); // slot is Writing: nothing else uses it
            }
            *image = Some(SlotImage::new(gpu, width, height)?);
        }
        let img = image.as_mut().unwrap();
        let mut up = self.uploader.lock().unwrap();
        let (buffer, offset, stride) = match src {
            Source::Shm { bytes, stride } => {
                let need = stride as usize * height as usize;
                if bytes.len() < need {
                    bail!("short frame: {} < {need}", bytes.len());
                }
                if up.staging.as_ref().map_or(true, |s| s.size < need) {
                    if let Some(old) = up.staging.take() {
                        old.destroy(gpu);
                    }
                    up.staging = Some(Staging::new(gpu, need, vk::BufferUsageFlags::TRANSFER_SRC)?);
                }
                let st = up.staging.as_ref().unwrap();
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), st.ptr, need) };
                (st.buffer, 0u64, stride)
            }
            Source::DmaBuf { fd, offset, stride } => {
                // KWin hands the buffer over as soon as its render is *queued*
                // on the iGPU; completion is an implicit fence in the dma-buf,
                // which a Vulkan import on another GPU does not wait for (we
                // copied half-rendered frames: torn images, false "new" frames).
                // POLLIN on a dma-buf waits for its pending writes.
                let t_sync = Instant::now();
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                if unsafe { libc::poll(&mut pfd, 1, 100) } == 0 {
                    eprintln!("[renderer] dma-buf still busy after 100 ms; copying anyway");
                }
                self.sync_us.store(t_sync.elapsed().as_micros() as u64, Ordering::Relaxed);
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(fd, &mut stat) } != 0 {
                    bail!("fstat dma-buf");
                }
                let key = (stat.st_dev, stat.st_ino);
                let pos = up.imports.iter().position(|i| i.key == key);
                let import = match pos {
                    Some(p) => up.imports.remove(p),
                    None => Import::new(gpu, fd, key)?,
                };
                if (offset as u64 + stride as u64 * height as u64) > import.size {
                    let size = import.size;
                    import.destroy(gpu);
                    bail!("dma-buf too small ({size} bytes) for {width}x{height} stride {stride}");
                }
                let buffer = import.buffer;
                up.imports.push(import);
                if up.imports.len() > IMPORT_CACHE {
                    let old = up.imports.remove(0);
                    old.destroy(gpu);
                }
                (buffer, offset as u64, stride)
            }
        };
        unsafe {
            let d = &gpu.device;
            d.reset_command_buffer(up.cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(up.cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            let from = if img.initialized { vk::ImageLayout::TRANSFER_SRC_OPTIMAL } else { vk::ImageLayout::UNDEFINED };
            barrier(gpu, up.cmd, img.image, from, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::TRANSFER_WRITE);
            let region = vk::BufferImageCopy::default()
                .buffer_offset(offset)
                .buffer_row_length(stride / 4)
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_extent(vk::Extent3D { width, height, depth: 1 });
            d.cmd_copy_buffer_to_image(up.cmd, buffer, img.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
            if is_dmabuf {
                // Sample the frame for duplicate detection while we're at it.
                let len = stride as u64 * height as u64;
                let step = (len / DEDUPE_SAMPLES as u64) & !3;
                let regions: Vec<vk::BufferCopy> = (0..DEDUPE_SAMPLES as u64)
                    .map(|k| vk::BufferCopy { src_offset: offset + k * step, dst_offset: k * 4, size: 4 })
                    .collect();
                d.cmd_copy_buffer(up.cmd, buffer, up.readback.buffer, &regions);
            }
            barrier(gpu, up.cmd, img.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ);
            d.end_command_buffer(up.cmd)?;
            let cmds = [up.cmd];
            {
                let _q = gpu.queue_lock.lock().unwrap();
                d.queue_submit(gpu.queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], up.fence)?;
            }
            d.wait_for_fences(&[up.fence], true, u64::MAX)?;
            d.reset_fences(&[up.fence])?;
        }
        img.initialized = true;
        if !is_dmabuf {
            return Ok(true);
        }
        // The fence wait made the GPU's writes to the HOST_COHERENT readback visible.
        let samples = unsafe { std::slice::from_raw_parts(up.readback.ptr, DEDUPE_SAMPLES * 4) };
        let h = samples.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3));
        let fresh = up.last_dmabuf_hash != Some(h);
        up.last_dmabuf_hash = Some(h);
        Ok(fresh)
    }

    /// Drop cached dma-buf imports (the stream renegotiated: new buffers).
    pub fn forget_imports(&self) {
        let mut up = self.uploader.lock().unwrap();
        for i in up.imports.drain(..) {
            i.destroy(&self.gpu);
        }
    }

    pub fn stop(&self) {
        self.quit.store(true, Ordering::Relaxed);
        self.ready.notify_all();
    }
}

impl Drop for FrameSlots {
    fn drop(&mut self) {
        let gpu = self.gpu.clone();
        unsafe {
            let _ = gpu.device.device_wait_idle();
        }
        for s in self.slots.get_mut().unwrap().iter_mut() {
            if let Some(img) = s.image.take() {
                img.destroy(&gpu);
            }
        }
        let up = self.uploader.get_mut().unwrap();
        if let Some(st) = up.staging.take() {
            st.destroy(&gpu);
        }
        for i in up.imports.drain(..) {
            i.destroy(&gpu);
        }
        let rb = std::mem::replace(&mut up.readback, Staging { buffer: vk::Buffer::null(), memory: vk::DeviceMemory::null(), ptr: std::ptr::null_mut(), size: 0 });
        rb.destroy(&gpu);
        unsafe {
            gpu.device.destroy_fence(up.fence, None);
            gpu.device.destroy_command_pool(up.pool, None);
        }
    }
}

// ---------------------------------------------------------------------------
// Wayland

#[derive(Default)]
struct Wl {
    configured: Option<(u32, u32)>, // logical size from the last configure
    scale_120: u32,                 // preferred fractional scale * 120
    closed: bool,
    changed: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Wl {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Wl {
    fn event(
        state: &mut Self,
        surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                surface.ack_configure(serial);
                if state.configured != Some((width, height)) {
                    state.configured = Some((width, height));
                    state.changed = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for Wl {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if state.scale_120 != scale {
                state.scale_120 = scale;
                state.changed = true;
            }
        }
    }
}

delegate_noop!(Wl: ignore wl_compositor::WlCompositor);
delegate_noop!(Wl: ignore wl_surface::WlSurface);
delegate_noop!(Wl: ignore wl_region::WlRegion);
delegate_noop!(Wl: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(Wl: ignore wp_viewporter::WpViewporter);
delegate_noop!(Wl: ignore wp_viewport::WpViewport);
delegate_noop!(Wl: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);

// ---------------------------------------------------------------------------
// Vulkan setup

fn create_gpu(display: *mut c_void, surface_ptr: *mut c_void, gpu_index: Option<usize>) -> Result<(Gpu, vk::SurfaceKHR)> {
    unsafe {
        let entry = ash::Entry::load().context("load libvulkan")?;
        let app = vk::ApplicationInfo::default()
            .application_name(c"TweenGlass")
            .engine_name(c"tweenglass-renderer")
            .api_version(vk::API_VERSION_1_3);
        let exts = [ash::khr::surface::NAME.as_ptr(), ash::khr::wayland_surface::NAME.as_ptr()];
        let instance = entry
            .create_instance(&vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&exts), None)
            .context("create Vulkan instance")?;
        let wl_surface_fn = ash::khr::wayland_surface::Instance::new(&entry, &instance);
        let surface = wl_surface_fn
            .create_wayland_surface(&vk::WaylandSurfaceCreateInfoKHR::default().display(display).surface(surface_ptr), None)
            .context("create Wayland Vulkan surface")?;
        let surface_fn = ash::khr::surface::Instance::new(&entry, &instance);

        let pdevs = instance.enumerate_physical_devices()?;
        let props: Vec<_> = pdevs.iter().map(|&p| instance.get_physical_device_properties(p)).collect();
        let idx = match gpu_index {
            Some(i) if i < pdevs.len() => i,
            Some(i) => bail!("--gpu {i}: only {} Vulkan devices", pdevs.len()),
            None => props.iter().position(|p| p.device_type == vk::PhysicalDeviceType::DISCRETE_GPU).unwrap_or(0),
        };
        let pdev = pdevs[idx];
        let name = CStr::from_ptr(props[idx].device_name.as_ptr()).to_string_lossy().into_owned();
        let qf = instance
            .get_physical_device_queue_family_properties(pdev)
            .iter()
            .enumerate()
            .position(|(i, q)| {
                q.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && surface_fn.get_physical_device_surface_support(pdev, i as u32, surface).unwrap_or(false)
            })
            .ok_or_else(|| anyhow!("{name}: no graphics queue can present to this surface"))? as u32;

        let available: Vec<String> = instance
            .enumerate_device_extension_properties(pdev)?
            .iter()
            .map(|e| CStr::from_ptr(e.extension_name.as_ptr()).to_string_lossy().into_owned())
            .collect();
        let has = |n: &CStr| available.iter().any(|a| a.as_str() == n.to_str().unwrap());
        let dmabuf = has(ash::khr::external_memory_fd::NAME) && has(ash::ext::external_memory_dma_buf::NAME);
        let mut dexts = vec![ash::khr::swapchain::NAME.as_ptr()];
        if dmabuf {
            dexts.push(ash::khr::external_memory_fd::NAME.as_ptr());
            dexts.push(ash::ext::external_memory_dma_buf::NAME.as_ptr());
        }
        let prio = [1.0f32];
        let qinfo = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true); // filter passes
        let device = instance
            .create_device(
                pdev,
                &vk::DeviceCreateInfo::default().queue_create_infos(&qinfo).enabled_extension_names(&dexts).push_next(&mut v13),
                None,
            )
            .context("create Vulkan device")?;
        let queue = device.get_device_queue(qf, 0);
        let mem_props = instance.get_physical_device_memory_properties(pdev);
        let ext_fd = dmabuf.then(|| ash::khr::external_memory_fd::Device::new(&instance, &device));
        Ok((
            Gpu { entry, instance, pdev, name, device, queue, queue_lock: Mutex::new(()), queue_family: qf, mem_props, ext_fd },
            surface,
        ))
    }
}

struct Swapchain {
    loader: ash::khr::swapchain::Device,
    handle: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    format: vk::Format,
    extent: vk::Extent2D,
    present_done: Vec<vk::Semaphore>, // one per image: signalled by our submit, waited by present
}

fn create_swapchain(
    gpu: &Gpu,
    surface_fn: &ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    size: (u32, u32),
    old: Option<&Swapchain>,
) -> Result<Swapchain> {
    unsafe {
        let caps = surface_fn.get_physical_device_surface_capabilities(gpu.pdev, surface)?;
        let formats = surface_fn.get_physical_device_surface_formats(gpu.pdev, surface)?;
        let format = formats
            .iter()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
            .or_else(|| formats.first())
            .copied()
            .ok_or_else(|| anyhow!("surface has no formats"))?;
        let extent = if caps.current_extent.width != u32::MAX {
            caps.current_extent
        } else {
            vk::Extent2D { width: size.0.max(1), height: size.1.max(1) }
        };
        let alpha = if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) {
            vk::CompositeAlphaFlagsKHR::OPAQUE
        } else {
            vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED
        };
        let mut count = caps.min_image_count + 1;
        if caps.max_image_count != 0 {
            count = count.min(caps.max_image_count);
        }
        let loader = ash::khr::swapchain::Device::new(&gpu.instance, &gpu.device);
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(count)
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
            .composite_alpha(alpha)
            .present_mode(vk::PresentModeKHR::FIFO) // vsync; lsfg-vk paces its generated frames on it
            .clipped(true)
            .old_swapchain(old.map_or(vk::SwapchainKHR::null(), |o| o.handle));
        let handle = loader.create_swapchain(&info, None).context("create swapchain")?;
        let images = loader.get_swapchain_images(handle)?;
        let present_done = images
            .iter()
            .map(|_| gpu.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None))
            .collect::<Result<Vec<_>, _>>()?;
        let views = images.iter().map(|&i| filter::view(&gpu.device, i, format.format)).collect::<Result<Vec<_>>>()?;
        eprintln!(
            "[renderer] swapchain {}x{} FIFO x{} images (format {:?})",
            extent.width,
            extent.height,
            images.len(),
            format.format
        );
        Ok(Swapchain { loader, handle, images, views, format: format.format, extent, present_done })
    }
}

impl Swapchain {
    fn destroy(self, gpu: &Gpu) {
        unsafe {
            for s in self.present_done {
                gpu.device.destroy_semaphore(s, None);
            }
            for v in self.views {
                gpu.device.destroy_image_view(v, None);
            }
            self.loader.destroy_swapchain(self.handle, None);
        }
    }
}

/// Destination rectangle that fits `src` into `dst` keeping the aspect ratio.
pub fn letterbox(src: (u32, u32), dst: (u32, u32)) -> (i32, i32, i32, i32) {
    let (sw, sh) = (src.0 as f64, src.1 as f64);
    let (dw, dh) = (dst.0 as f64, dst.1 as f64);
    let s = (dw / sw).min(dh / sh);
    let (w, h) = ((sw * s).round(), (sh * s).round());
    let x = ((dw - w) / 2.0).round();
    let y = ((dh - h) / 2.0).round();
    (x as i32, y as i32, (x + w) as i32, (y + h) as i32)
}

// ---------------------------------------------------------------------------
// Presenter thread

pub struct PresenterStats {
    pub presents: AtomicU64,
    pub present_us: AtomicU64, // last record+submit+present duration
    /// Requested filter and sharpness; `filter_changed` tells the presenter to rebuild.
    pub filter: Mutex<(String, f32)>,
    pub filter_changed: AtomicBool,
    pub filter_error: Mutex<Option<String>>,
    /// fps counter text ("" hides it)
    pub hud: Mutex<String>,
    pub hud_changed: AtomicBool,
    /// EMA of capture arrival -> present (µs): the video delay audio sync compensates
    pub latency_us: AtomicU64,
}

pub struct Presenter {
    pub slots: Arc<FrameSlots>,
    pub stats: Arc<PresenterStats>,
    pub gpu_name: String,
    thread: Option<std::thread::JoinHandle<()>>,
}

type Ready = Result<(Arc<FrameSlots>, Arc<PresenterStats>, String)>;

impl Presenter {
    /// Create the overlay and the Vulkan device, then run the present loop on
    /// its own thread. Returns once the GPU is ready to receive frames.
    pub fn start(gpu_index: Option<usize>) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Ready>();
        let thread = std::thread::Builder::new().name("presenter".into()).spawn(move || {
            if let Err(e) = presenter_main(gpu_index, &tx) {
                let _ = tx.send(Err(anyhow!("{e:#}")));
                eprintln!("[renderer] presenter stopped: {e:#}");
            }
        })?;
        let (slots, stats, gpu_name) = rx.recv().context("presenter thread died during setup")??;
        Ok(Self { slots, stats, gpu_name, thread: Some(thread) })
    }
}

/// Thread-safe handle to change what the presenter draws.
#[derive(Clone)]
pub struct Control {
    stats: Arc<PresenterStats>,
    slots: Arc<FrameSlots>,
}

impl Control {
    pub fn set_filter(&self, name: &str, sharpness: f32) -> Result<()> {
        if !filter::FILTERS.contains(&name) {
            bail!("unknown filter {name:?} (one of {})", filter::FILTERS.join(", "));
        }
        *self.stats.filter.lock().unwrap() = (name.to_string(), sharpness.clamp(0.0, 1.0));
        self.stats.filter_changed.store(true, Ordering::Relaxed);
        self.slots.ready.notify_all();
        Ok(())
    }

    pub fn set_hud(&self, text: &str) {
        let mut h = self.stats.hud.lock().unwrap();
        if *h != text {
            *h = text.to_string();
            self.stats.hud_changed.store(true, Ordering::Relaxed);
            self.slots.ready.notify_all();
        }
    }
}

impl Presenter {
    pub fn control(&self) -> Control {
        Control { stats: self.stats.clone(), slots: self.slots.clone() }
    }

    /// Switch the scaling filter (applied on the next frame).
    pub fn set_filter(&self, name: &str, sharpness: f32) -> Result<()> {
        self.control().set_filter(name, sharpness)
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.slots.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn presenter_main(gpu_index: Option<usize>, ready_tx: &std::sync::mpsc::Sender<Ready>) -> Result<()> {
    // --- Wayland surface
    let conn = Connection::connect_to_env().context("connect to the Wayland compositor")?;
    let (globals, mut queue) = registry_queue_init::<Wl>(&conn).context("Wayland registry")?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ()).context("wl_compositor")?;
    let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
        globals.bind(&qh, 1..=4, ()).context("zwlr_layer_shell_v1 (layer-shell) is required")?;
    let viewporter: wp_viewporter::WpViewporter = globals.bind(&qh, 1..=1, ()).context("wp_viewporter")?;
    let frac_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

    let surface = compositor.create_surface(&qh, ());
    let layer = layer_shell.get_layer_surface(&surface, None, zwlr_layer_shell_v1::Layer::Overlay, "tweenglass".into(), &qh, ());
    use zwlr_layer_surface_v1::Anchor;
    layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
    layer.set_exclusive_zone(-1); // cover panels too
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
    layer.set_size(0, 0);
    let empty = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty)); // click-through: all input goes to the window below
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    let _frac = frac_mgr.as_ref().map(|m| m.get_fractional_scale(&surface, &qh, ()));
    surface.commit();

    let mut wl = Wl { scale_120: 120, ..Default::default() };
    while wl.configured.is_none() {
        queue.blocking_dispatch(&mut wl).context("waiting for the layer surface configure")?;
    }
    queue.roundtrip(&mut wl)?; // pick up the preferred fractional scale

    // --- Vulkan on the chosen GPU
    let display_ptr = conn.backend().display_ptr() as *mut c_void;
    let surface_ptr = surface.id().as_ptr() as *mut c_void;
    let (gpu, vk_surface) = create_gpu(display_ptr, surface_ptr, gpu_index)?;
    let gpu = Arc::new(gpu);
    eprintln!("[renderer] presenting on {} (dma-buf import: {})", gpu.name, gpu.dmabuf_import());
    let surface_fn = ash::khr::surface::Instance::new(&gpu.entry, &gpu.instance);

    let slots = Arc::new(FrameSlots::new(gpu.clone())?);
    let stats = Arc::new(PresenterStats {
        presents: AtomicU64::new(0),
        present_us: AtomicU64::new(0),
        filter: Mutex::new(("off".into(), 0.5)),
        filter_changed: AtomicBool::new(false),
        filter_error: Mutex::new(None),
        hud: Mutex::new(String::new()),
        hud_changed: AtomicBool::new(false),
        latency_us: AtomicU64::new(0),
    });

    let device = &gpu.device;
    let (pool, cmd, fence, acquired) = unsafe {
        let pool = device.create_command_pool(
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(gpu.queue_family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )?;
        let cmd = device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))?[0];
        let fence = device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)?;
        let acquired = device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
        (pool, cmd, fence, acquired)
    };

    let _ = ready_tx.send(Ok((slots.clone(), stats.clone(), gpu.name.clone())));

    let mut swapchain: Option<Swapchain> = None;
    let mut chain: Option<FilterChain> = None;
    let mut hud: Option<Hud> = None;
    let mut hud_disabled = false;
    let mut hud_pending = false;
    let mut last_present = Instant::now();
    let mut sharpness = 0.5f32;
    let mut need_redraw = false;
    let wl_fd = conn.backend().poll_fd().as_raw_fd();

    let result = (|| -> Result<()> {
        loop {
            if slots.quit.load(Ordering::Relaxed) || wl.closed {
                return Ok(());
            }
            // Wayland: flush requests, read without blocking, dispatch.
            conn.flush().ok();
            if let Some(guard) = queue.prepare_read() {
                let mut pfd = libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 };
                if unsafe { libc::poll(&mut pfd, 1, 0) } > 0 {
                    let _ = guard.read();
                }
            }
            queue.dispatch_pending(&mut wl)?;
            if wl.changed {
                wl.changed = false;
                let (lw, lh) = wl.configured.unwrap();
                viewport.set_destination(lw as i32, lh as i32);
                let scale = wl.scale_120 as f64 / 120.0;
                let size = ((lw as f64 * scale).round() as u32, (lh as f64 * scale).round() as u32);
                eprintln!("[renderer] surface {lw}x{lh} @ {scale} -> buffer {}x{}", size.0, size.1);
                unsafe { device.device_wait_idle()? };
                let new = create_swapchain(&gpu, &surface_fn, vk_surface, size, swapchain.as_ref())?;
                if let Some(old) = swapchain.replace(new) {
                    old.destroy(&gpu);
                }
                need_redraw = true;
            }

            if let Some(sc) = swapchain.as_ref().filter(|_| stats.filter_changed.swap(false, Ordering::Relaxed)) {
                let (name, sharp) = stats.filter.lock().unwrap().clone();
                sharpness = sharp;
                if chain.as_ref().map(|c| c.name.as_str()) != Some(name.as_str()) {
                    unsafe { device.device_wait_idle()? };
                    chain = None;
                    if filter::pass_count(&name) > 0 {
                        match FilterChain::new(device, &name, sc.format) {
                            Ok(c) => chain = Some(c),
                            Err(e) => {
                                eprintln!("[renderer] filter {name}: {e:#}");
                                *stats.filter_error.lock().unwrap() = Some(format!("{e:#}"));
                            }
                        }
                    }
                    eprintln!("[renderer] filter: {name} (sharpness {sharpness})");
                }
                need_redraw = true;
            }

            if stats.hud_changed.swap(false, Ordering::Relaxed) {
                if let Some(sc) = swapchain.as_ref() {
                    if hud.is_none() && !hud_disabled {
                        match Hud::new(device, sc.format) {
                            Ok(h) => hud = Some(h),
                            Err(e) => {
                                hud_disabled = true;
                                eprintln!("[renderer] fps counter disabled: {e:#}");
                            }
                        }
                    }
                }
                if let Some(h) = hud.as_mut() {
                    h.set_text(&stats.hud.lock().unwrap().clone());
                    hud_pending = true;
                } else if !hud_disabled {
                    stats.hud_changed.store(true, Ordering::Relaxed); // retry once there is a swapchain
                }
            }
            // A new counter value rides along with the next frame. Presenting
            // just for it while the video plays would hand lsfg-vk a repeated
            // base frame (a stutter twice a second), so only when it's paused.
            if hud_pending && last_present.elapsed() > Duration::from_millis(150) {
                need_redraw = true;
            }

            // Wait (briefly, to keep Wayland serviced) for a new frame; on a
            // pure redraw use the frame already on screen.
            let (draw, is_new) = {
                let mut guard = slots.slots.lock().unwrap();
                if !guard.iter().any(|s| s.state == SlotState::Ready) && !need_redraw {
                    guard = slots.ready.wait_timeout(guard, Duration::from_millis(4)).unwrap().0;
                }
                let newest = guard
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.state == SlotState::Ready)
                    .max_by_key(|(_, s)| s.seq)
                    .map(|(i, _)| i);
                match newest {
                    Some(i) => {
                        guard[i].state = SlotState::InFlight;
                        (Some(i), true)
                    }
                    None if need_redraw => (guard.iter().position(|s| s.state == SlotState::Shown), false),
                    None => (None, false),
                }
            };
            if draw.is_none() && !need_redraw {
                continue;
            }
            let Some(sc) = swapchain.as_ref() else { continue };

            let t0 = Instant::now();
            // The slot's image stays valid while it is InFlight/Shown (the
            // uploader only writes Free/Ready slots).
            let (src, arrived) = draw
                .map(|i| {
                    let g = slots.slots.lock().unwrap();
                    (g[i].image.as_ref().map(|im| (im.image, im.view, im.width, im.height)), g[i].arrived)
                })
                .unwrap_or((None, None));
            unsafe {
                device.wait_for_fences(&[fence], true, u64::MAX)?;
                let (image_index, _) = match sc.loader.acquire_next_image(sc.handle, u64::MAX, acquired, vk::Fence::null()) {
                    Ok(v) => v,
                    Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                        wl.changed = true;
                        if is_new {
                            finish_frame(&slots, draw, true);
                        }
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                device.reset_fences(&[fence])?;
                device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
                device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;

                let dst = sc.images[image_index as usize];
                if let (Some(ch), Some((image, view, w, h))) = (chain.as_mut(), src) {
                    // Filter passes: sample the slot image, draw into the swapchain image.
                    barrier(&gpu, cmd, image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::SHADER_READ);
                    ch.record(&gpu.mem_props, cmd, view, (w, h), dst, sc.views[image_index as usize], sc.extent, sharpness)?;
                    // Back to the layout the uploader expects.
                    barrier(&gpu, cmd, image, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::SHADER_READ, vk::AccessFlags::TRANSFER_READ);
                } else {
                barrier(&gpu, cmd, dst, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE);
                let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
                device.cmd_clear_color_image(cmd, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] }, &[range]);
                if let Some((image, _, w, h)) = src {
                    // Make the uploader's (earlier, other-thread) copy visible to this blit.
                    barrier(&gpu, cmd, image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ);
                    let (x0, y0, x1, y1) = letterbox((w, h), (sc.extent.width, sc.extent.height));
                    let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
                    let blit = vk::ImageBlit::default()
                        .src_subresource(layers)
                        .src_offsets([vk::Offset3D { x: 0, y: 0, z: 0 }, vk::Offset3D { x: w as i32, y: h as i32, z: 1 }])
                        .dst_subresource(layers)
                        .dst_offsets([vk::Offset3D { x: x0, y: y0, z: 0 }, vk::Offset3D { x: x1, y: y1, z: 1 }]);
                    device.cmd_blit_image(cmd, image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], vk::Filter::LINEAR);
                }
                barrier(&gpu, cmd, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
                }
                // dst is in COLOR_ATTACHMENT_OPTIMAL on both paths: counter, then present.
                if let Some(h) = hud.as_mut() {
                    h.record(&gpu.mem_props, cmd, sc.views[image_index as usize], sc.extent)?;
                }
                hud_pending = false;
                barrier(&gpu, cmd, dst, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::empty());
                device.end_command_buffer(cmd)?;

                let waits = [acquired];
                let stages = [vk::PipelineStageFlags::TRANSFER];
                let cmds = [cmd];
                let signals = [sc.present_done[image_index as usize]];
                let swapchains = [sc.handle];
                let indices = [image_index];
                let present = {
                    let _q = gpu.queue_lock.lock().unwrap();
                    device.queue_submit(
                        gpu.queue,
                        &[vk::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cmds).signal_semaphores(&signals)],
                        fence,
                    )?;
                    sc.loader.queue_present(gpu.queue, &vk::PresentInfoKHR::default().wait_semaphores(&signals).swapchains(&swapchains).image_indices(&indices))
                };
                match present {
                    Ok(false) => {}
                    Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => wl.changed = true,
                    Err(e) => return Err(e.into()),
                }
                // Once our blit is done the slot may be overwritten again.
                device.wait_for_fences(&[fence], true, u64::MAX)?;
            }
            if is_new {
                finish_frame(&slots, draw, false);
                if let Some(a) = arrived {
                    let us = a.elapsed().as_micros() as u64;
                    let old = stats.latency_us.load(Ordering::Relaxed);
                    let ema = if old == 0 { us } else { (old * 9 + us) / 10 };
                    stats.latency_us.store(ema, Ordering::Relaxed);
                }
            }
            last_present = Instant::now();
            need_redraw = false;
            stats.presents.fetch_add(1, Ordering::Relaxed);
            stats.present_us.store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    })();

    unsafe {
        let _ = device.device_wait_idle();
        drop(chain.take());
        drop(hud.take());
        if let Some(sc) = swapchain.take() {
            sc.destroy(&gpu);
        }
        device.destroy_semaphore(acquired, None);
        device.destroy_fence(fence, None);
        device.destroy_command_pool(pool, None);
        surface_fn.destroy_surface(vk_surface, None);
    }
    layer.destroy();
    surface.destroy();
    conn.flush().ok();
    result
}

/// The presenter is done with slot `drawn`: it becomes the one on screen (or
/// goes back to Free if the present was abandoned); the previous one is freed.
fn finish_frame(slots: &FrameSlots, drawn: Option<usize>, abandoned: bool) {
    let mut g = slots.slots.lock().unwrap();
    for (i, s) in g.iter_mut().enumerate() {
        if Some(i) == drawn {
            s.state = if abandoned { SlotState::Free } else { SlotState::Shown };
        } else if s.state == SlotState::Shown && !abandoned {
            s.state = SlotState::Free;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::letterbox;

    #[test]
    fn letterbox_keeps_aspect() {
        assert_eq!(letterbox((2560, 1440), (2560, 1440)), (0, 0, 2560, 1440));
        assert_eq!(letterbox((1920, 1080), (2560, 1440)), (0, 0, 2560, 1440));
        // 4:3 into 16:9: pillarbox
        assert_eq!(letterbox((1440, 1080), (2560, 1440)), (320, 0, 2240, 1440));
        // ultrawide into 16:9: letterbox
        assert_eq!(letterbox((2560, 1080), (2560, 1440)), (0, 180, 2560, 1260));
    }
}
