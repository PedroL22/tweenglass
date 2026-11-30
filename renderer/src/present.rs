// SPDX-License-Identifier: GPL-3.0-or-later
//! Click-through fullscreen overlay: a wlr-layer-shell surface (layer OVERLAY,
//! empty input region, no keyboard) presented with Vulkan on the chosen GPU, so
//! the user's lsfg-vk implicit layer hooks our swapchain and interpolates
//! between the frames we present.
//!
//! Frames reach the GPU through `FrameSlots`: the capture thread copies each
//! frame straight into one of a few HOST_COHERENT staging buffers (coherent by
//! Vulkan's guarantee — a plain dma-buf of system memory is not, see
//! overlay.py's cache_flusher), and the presenter thread uploads the newest one
//! and presents. We present only when a new frame arrives (or on resize): every
//! present is a base frame for lsfg-vk.

use anyhow::{anyhow, bail, Context, Result};
use ash::vk;
use std::ffi::{c_void, CStr};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_compositor, wl_region, wl_registry, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const SLOTS: usize = 3;
const SRC_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;

// ---------------------------------------------------------------------------
// GPU context shared by both threads (Vulkan allows allocating from any thread)

pub struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    pdev: vk::PhysicalDevice,
    pub name: String,
    device: ash::Device,
    queue: vk::Queue,
    queue_family: u32,
    mem_props: vk::PhysicalDeviceMemoryProperties,
}

impl Gpu {
    fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Result<u32> {
        (0..self.mem_props.memory_type_count)
            .find(|&i| bits & (1 << i) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(want))
            .ok_or_else(|| anyhow!("no memory type with {want:?}"))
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

/// A persistently mapped HOST_COHERENT transfer-source buffer.
struct Staging {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: usize,
}

unsafe impl Send for Staging {}

impl Staging {
    fn new(gpu: &Gpu, size: usize) -> Result<Self> {
        unsafe {
            let buffer = gpu.device.create_buffer(
                &vk::BufferCreateInfo::default().size(size as u64).usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )?;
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SlotState {
    Free,
    Writing,
    Ready,
    InFlight,
}

struct Slot {
    staging: Option<Staging>,
    state: SlotState,
    width: u32,
    height: u32,
    stride: u32,
    seq: u64,
}

/// Hand-off between the capture thread (writer) and the presenter (reader).
pub struct FrameSlots {
    gpu: Arc<Gpu>,
    slots: Mutex<Vec<Slot>>,
    ready: Condvar,
    seq: AtomicU64,
    pub replaced: AtomicU64,
    pub dropped: AtomicU64,
    quit: AtomicBool,
}

impl FrameSlots {
    /// Copy one BGRx/BGRA frame into a free staging buffer and mark it ready,
    /// replacing an older ready frame that was never presented.
    pub fn write_frame(&self, width: u32, height: u32, stride: u32, bytes: &[u8]) {
        let need = stride as usize * height as usize;
        if bytes.len() < need {
            return;
        }
        let idx = {
            let mut slots = self.slots.lock().unwrap();
            let pick = slots
                .iter()
                .position(|s| s.state == SlotState::Free)
                .or_else(|| slots.iter().position(|s| s.state == SlotState::Ready));
            let Some(i) = pick else {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return; // all busy: the GPU is behind, skip this frame
            };
            if slots[i].state == SlotState::Ready {
                self.replaced.fetch_add(1, Ordering::Relaxed);
            }
            slots[i].state = SlotState::Writing;
            i
        };
        // Outside the lock: (re)allocate if needed and copy.
        let mut staging = self.slots.lock().unwrap()[idx].staging.take();
        if staging.as_ref().map_or(true, |s| s.size < need) {
            if let Some(old) = staging.take() {
                old.destroy(&self.gpu);
            }
            match Staging::new(&self.gpu, need) {
                Ok(s) => staging = Some(s),
                Err(e) => {
                    eprintln!("[renderer] staging allocation failed: {e:#}");
                    self.slots.lock().unwrap()[idx].state = SlotState::Free;
                    return;
                }
            }
        }
        let st = staging.as_ref().unwrap();
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), st.ptr, need) };
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut slots = self.slots.lock().unwrap();
        // An older ready frame is now stale: free it (newest wins).
        for s in slots.iter_mut() {
            if s.state == SlotState::Ready {
                s.state = SlotState::Free;
                self.replaced.fetch_add(1, Ordering::Relaxed);
            }
        }
        let s = &mut slots[idx];
        s.staging = staging;
        s.state = SlotState::Ready;
        (s.width, s.height, s.stride, s.seq) = (width, height, stride, seq);
        drop(slots);
        self.ready.notify_one();
    }

    pub fn stop(&self) {
        self.quit.store(true, Ordering::Relaxed);
        self.ready.notify_all();
    }
}

impl Drop for FrameSlots {
    fn drop(&mut self) {
        let mut slots = self.slots.lock().unwrap();
        for s in slots.iter_mut() {
            if let Some(st) = s.staging.take() {
                st.destroy(&self.gpu);
            }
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
            .create_wayland_surface(
                &vk::WaylandSurfaceCreateInfoKHR::default().display(display).surface(surface_ptr),
                None,
            )
            .context("create Wayland Vulkan surface")?;
        let surface_fn = ash::khr::surface::Instance::new(&entry, &instance);

        let pdevs = instance.enumerate_physical_devices()?;
        let props: Vec<_> = pdevs.iter().map(|&p| instance.get_physical_device_properties(p)).collect();
        let idx = match gpu_index {
            Some(i) if i < pdevs.len() => i,
            Some(i) => bail!("--gpu {i}: only {} Vulkan devices", pdevs.len()),
            None => props
                .iter()
                .position(|p| p.device_type == vk::PhysicalDeviceType::DISCRETE_GPU)
                .unwrap_or(0),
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
        let prio = [1.0f32];
        let qinfo = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
        let dexts = [ash::khr::swapchain::NAME.as_ptr()];
        let device = instance
            .create_device(pdev, &vk::DeviceCreateInfo::default().queue_create_infos(&qinfo).enabled_extension_names(&dexts), None)
            .context("create Vulkan device")?;
        let queue = device.get_device_queue(qf, 0);
        let mem_props = instance.get_physical_device_memory_properties(pdev);
        Ok((Gpu { _entry: entry, instance, pdev, name, device, queue, queue_family: qf, mem_props }, surface))
    }
}

struct Swapchain {
    loader: ash::khr::swapchain::Device,
    handle: vk::SwapchainKHR,
    images: Vec<vk::Image>,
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
        eprintln!(
            "[renderer] swapchain {}x{} {:?} x{} images (format {:?})",
            extent.width,
            extent.height,
            vk::PresentModeKHR::FIFO,
            images.len(),
            format.format
        );
        Ok(Swapchain { loader, handle, images, extent, present_done })
    }
}

impl Swapchain {
    fn destroy(self, gpu: &Gpu) {
        unsafe {
            for s in self.present_done {
                gpu.device.destroy_semaphore(s, None);
            }
            self.loader.destroy_swapchain(self.handle, None);
        }
    }
}

/// Device-local copy of the latest source frame (kept to redraw on resize).
struct SourceImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    width: u32,
    height: u32,
    initialized: bool,
}

impl SourceImage {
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
            Ok(Self { image, memory, width, height, initialized: false })
        }
    }

    fn destroy(self, gpu: &Gpu) {
        unsafe {
            gpu.device.destroy_image(self.image, None);
            gpu.device.free_memory(self.memory, None);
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
    let range = vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1);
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
    pub present_ms_x1000: AtomicU64, // last present+submit duration in µs
}

pub struct Presenter {
    pub slots: Arc<FrameSlots>,
    pub stats: Arc<PresenterStats>,
    pub gpu_name: String,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Presenter {
    /// Create the overlay and the Vulkan device, then run the present loop on
    /// its own thread. Returns once the GPU is ready to receive frames.
    pub fn start(gpu_index: Option<usize>) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Result<(Arc<FrameSlots>, Arc<PresenterStats>, String)>>();
        let thread = std::thread::Builder::new()
            .name("presenter".into())
            .spawn(move || {
                if let Err(e) = presenter_main(gpu_index, &tx) {
                    let _ = tx.send(Err(anyhow!("{e:#}")));
                    eprintln!("[renderer] presenter stopped: {e:#}");
                }
            })?;
        let (slots, stats, gpu_name) = rx.recv().context("presenter thread died during setup")??;
        Ok(Self { slots, stats, gpu_name, thread: Some(thread) })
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

type Ready = Result<(Arc<FrameSlots>, Arc<PresenterStats>, String)>;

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
    eprintln!("[renderer] presenting on {}", gpu.name);
    let surface_fn = ash::khr::surface::Instance::new(&gpu._entry, &gpu.instance);

    let slots = Arc::new(FrameSlots {
        gpu: gpu.clone(),
        slots: Mutex::new(
            (0..SLOTS)
                .map(|_| Slot { staging: None, state: SlotState::Free, width: 0, height: 0, stride: 0, seq: 0 })
                .collect(),
        ),
        ready: Condvar::new(),
        seq: AtomicU64::new(0),
        replaced: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
        quit: AtomicBool::new(false),
    });
    let stats = Arc::new(PresenterStats { presents: AtomicU64::new(0), present_ms_x1000: AtomicU64::new(0) });

    let device = &gpu.device;
    let (pool, cmd, fence, acquired) = unsafe {
        let pool = device.create_command_pool(
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(gpu.queue_family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )?;
        let cmd = device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1),
        )?[0];
        let fence = device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)?;
        let acquired = device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
        (pool, cmd, fence, acquired)
    };

    let _ = ready_tx.send(Ok((slots.clone(), stats.clone(), gpu.name.clone())));

    let mut swapchain: Option<Swapchain> = None;
    let mut source: Option<SourceImage> = None;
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

            // Wait (briefly, to keep Wayland serviced) for a new frame.
            let ready = {
                let mut guard = slots.slots.lock().unwrap();
                if !guard.iter().any(|s| s.state == SlotState::Ready) && !need_redraw {
                    guard = slots.ready.wait_timeout(guard, Duration::from_millis(4)).unwrap().0;
                }
                let idx = guard
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.state == SlotState::Ready)
                    .max_by_key(|(_, s)| s.seq)
                    .map(|(i, _)| i);
                if let Some(i) = idx {
                    guard[i].state = SlotState::InFlight;
                }
                idx.map(|i| (i, guard[i].width, guard[i].height, guard[i].stride, guard[i].staging.as_ref().unwrap().buffer))
            };
            if ready.is_none() && !need_redraw {
                continue;
            }
            let Some(sc) = swapchain.as_ref() else { continue };

            let t0 = Instant::now();
            unsafe {
                device.wait_for_fences(&[fence], true, u64::MAX)?;
                let (image_index, _) = match sc.loader.acquire_next_image(sc.handle, u64::MAX, acquired, vk::Fence::null()) {
                    Ok(v) => v,
                    Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                        wl.changed = true;
                        release_inflight(&slots);
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                device.reset_fences(&[fence])?;
                device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
                device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;

                // Upload the new frame into the source image.
                if let Some((_, w, h, stride, buffer)) = ready {
                    if source.as_ref().map_or(true, |s| (s.width, s.height) != (w, h)) {
                        device.device_wait_idle()?;
                        if let Some(old) = source.take() {
                            old.destroy(&gpu);
                        }
                        source = Some(SourceImage::new(&gpu, w, h)?);
                    }
                    let src = source.as_mut().unwrap();
                    let from = if src.initialized { vk::ImageLayout::TRANSFER_SRC_OPTIMAL } else { vk::ImageLayout::UNDEFINED };
                    barrier(&gpu, cmd, src.image, from, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::TRANSFER_WRITE);
                    let region = vk::BufferImageCopy::default()
                        .buffer_row_length(stride / 4)
                        .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                        .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
                    device.cmd_copy_buffer_to_image(cmd, buffer, src.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
                    barrier(&gpu, cmd, src.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ);
                    src.initialized = true;
                }

                // Draw: black, then the source letterboxed into the swapchain image.
                let dst = sc.images[image_index as usize];
                barrier(&gpu, cmd, dst, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE);
                let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
                device.cmd_clear_color_image(cmd, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] }, &[range]);
                if let Some(src) = source.as_ref().filter(|s| s.initialized) {
                    let (x0, y0, x1, y1) = letterbox((src.width, src.height), (sc.extent.width, sc.extent.height));
                    let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
                    let blit = vk::ImageBlit::default()
                        .src_subresource(layers)
                        .src_offsets([vk::Offset3D { x: 0, y: 0, z: 0 }, vk::Offset3D { x: src.width as i32, y: src.height as i32, z: 1 }])
                        .dst_subresource(layers)
                        .dst_offsets([vk::Offset3D { x: x0, y: y0, z: 0 }, vk::Offset3D { x: x1, y: y1, z: 1 }]);
                    device.cmd_blit_image(cmd, src.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], vk::Filter::LINEAR);
                }
                barrier(&gpu, cmd, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty());
                device.end_command_buffer(cmd)?;

                let waits = [acquired];
                let stages = [vk::PipelineStageFlags::TRANSFER];
                let cmds = [cmd];
                let signals = [sc.present_done[image_index as usize]];
                device.queue_submit(
                    gpu.queue,
                    &[vk::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cmds).signal_semaphores(&signals)],
                    fence,
                )?;
                let swapchains = [sc.handle];
                let indices = [image_index];
                match sc.loader.queue_present(
                    gpu.queue,
                    &vk::PresentInfoKHR::default().wait_semaphores(&signals).swapchains(&swapchains).image_indices(&indices),
                ) {
                    Ok(false) => {}
                    Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => wl.changed = true,
                    Err(e) => return Err(e.into()),
                }
                // The upload has finished once the fence signals: free the staging slot.
                device.wait_for_fences(&[fence], true, u64::MAX)?;
            }
            release_inflight(&slots);
            need_redraw = false;
            stats.presents.fetch_add(1, Ordering::Relaxed);
            stats.present_ms_x1000.store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    })();

    unsafe {
        let _ = device.device_wait_idle();
        if let Some(sc) = swapchain.take() {
            sc.destroy(&gpu);
        }
        if let Some(src) = source.take() {
            src.destroy(&gpu);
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

fn release_inflight(slots: &FrameSlots) {
    let mut guard = slots.slots.lock().unwrap();
    for s in guard.iter_mut() {
        if s.state == SlotState::InFlight {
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
