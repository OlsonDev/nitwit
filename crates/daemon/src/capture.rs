//! Live screen-content brightness, via the portal/PipeWire/Vulkan pipeline
//! proven out in the `vulkan_import` and `mip_average` examples — replaces
//! the one-shot KWin `ScreenShot2` polling that used to live here as
//! `screen.rs`.
//!
//! Runs its own background thread: one portal session, one PipeWire stream,
//! one Vulkan device, for the daemon's whole lifetime. Every presented frame
//! gets GPU-mipmapped down to 1x1 and the result is published to an atomic
//! the main loop reads whenever it wants — never blocking on the GPU.
//!
//! Async by construction: at most one mip-chain submission is ever in
//! flight. A frame that arrives while the previous submission is still
//! running on the GPU is simply dropped (checked with a non-blocking
//! `vkGetFenceStatus`, never `vkWaitForFences`) — the screen doesn't need
//! every frame averaged, just a steady stream of fairly-recent ones, and the
//! daemon's own EMA smoothing over in `main.rs` absorbs the resulting jitter.

use std::ffi::CStr;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use anyhow::{Context, Result};
use ash::vk;
use nitwit_common::log::{self, EventData};
use nitwit_common::Thumb;
use pipewire as pw;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{object, property, Object, Pod, Property, PropertyFlags};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle};

use crate::portal;
use crate::Captured;
use crate::suspend;

const DRM_FORMAT_MOD_INVALID: i64 = 0x00ff_ffff_ffff_ffffu64 as i64;

/// How many stages of the mip chain to expose as captured-brightness
/// thumbnails, and how
/// large each one gets (long edge, aspect-preserved).
const CAPTURED_BRIGHTNESS_THUMB_MAX_DIM: u32 = 160;

/// A running capture session. Dropping this has no effect on the background
/// thread (it runs for the process's lifetime, like the daemon itself) — it
/// only exists to hand out [`content_luma`](Self::content_luma) reads.
pub struct LiveScreenCapture {
    luma: Arc<AtomicU64>,
    thumbs: Arc<SharedThumbs>,
    captured_brightness_enabled: Arc<AtomicBool>,
}

/// How often the stream looks for having been paused or resumed.
const PAUSE_CHECK: std::time::Duration = std::time::Duration::from_millis(500);

impl LiveScreenCapture {
    /// Stops the compositor sending frames, or has it start again.
    pub fn set_paused(&self, paused: bool) {
        self.thumbs.paused.store(paused, Ordering::Relaxed);
    }

    /// The GPU doing the work, frames handled so far, and microseconds each
    /// has lately taken.
    pub fn figures(&self) -> (String, u64, f64) {
        (
            self.thumbs.gpu_name.lock().unwrap().clone(),
            self.thumbs.frames.load(Ordering::Relaxed),
            f64::from_bits(self.thumbs.frame_us.load(Ordering::Relaxed)),
        )
    }

    /// Starts the portal/PipeWire/Vulkan pipeline on a background thread and
    /// waits for the format to be negotiated before returning. The
    /// captured-brightness thumbnail slots exist from the start (they're
    /// tiny), but the extra
    /// blits/readback to fill them only happen once something calls
    /// [`set_captured_brightness_enabled(true)`](Self::set_captured_brightness_enabled) — by default this
    /// is the fast production path: only the final 1x1 texel is read back.
    ///
    /// **Shows the screen-share picker dialog the first time it runs** — the
    /// caller must warn the user before calling this.
    /// Starts capturing, raising `changed` as soon as the content's luma does.
    pub fn start(changed: Arc<crate::Signal>) -> Result<Self> {
        let luma = Arc::new(AtomicU64::new(f64::to_bits(128.0)));
        let thumbs = Arc::new(SharedThumbs { changed, ..Default::default() });
        let captured_brightness_enabled = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

        let thread_luma = Arc::clone(&luma);
        let thread_thumbs = Arc::clone(&thumbs);
        let thread_enabled = Arc::clone(&captured_brightness_enabled);
        std::thread::Builder::new()
            .name("nitwit-screen-capture".into())
            .spawn(move || {
                if let Err(e) = run(thread_luma, thread_thumbs, thread_enabled, ready_tx.clone()) {
                    // run() only returns on a setup failure *before* signaling
                    // ready — once streaming starts it loops forever. Per-frame
                    // errors are logged and skipped inside run(), not propagated.
                    let _ = ready_tx.send(Err(e));
                }
            })
            .context("spawning screen-capture thread")?;

        ready_rx
            .recv()
            .context("screen-capture thread exited before negotiating a format")??;

        Ok(Self {
            luma,
            thumbs,
            captured_brightness_enabled,
        })
    }

    /// Mean luma (0-255) of the most recently averaged screen frame. Starts
    /// at a neutral 128.0 until the first frame has made it through the mip
    /// chain and readback.
    pub fn content_luma(&self) -> f64 {
        f64::from_bits(self.luma.load(Ordering::Relaxed))
    }

    /// Turns the extra captured-brightness-thumbnail extraction on or off. Takes effect on
    /// the next captured frame.
    pub fn set_captured_brightness_enabled(
        &self,
        enabled: bool,
        color: bool,
        preview: Option<(u32, u32)>,
    ) {
        let packed = preview.map_or(0, |(w, h)| u64::from(w) << 32 | u64::from(h));
        self.thumbs.preview.store(packed, Ordering::Relaxed);
        self.thumbs.color.store(color, Ordering::Relaxed);
        self.captured_brightness_enabled.store(enabled, Ordering::Relaxed);
    }

    /// What the latest frame provides for the display. None until
    /// captured-brightness extraction has been enabled and a frame has made it
    /// through since.
    pub fn captured_brightness_thumbnails(&self) -> Option<Captured> {
        self.thumbs.latest.lock().unwrap().clone()
    }

    /// Changes whenever new thumbnails are stored.
    pub fn generation(&self) -> u64 {
        self.thumbs.generation.load(Ordering::Relaxed)
    }
}

/// What the capture thread and its readers share about thumbnails.
#[derive(Default)]
struct SharedThumbs {
    /// Raised when the screen's luma changes.
    changed: Arc<crate::Signal>,
    latest: Mutex<Option<Captured>>,
    /// The preview size wanted, width in the high half; 0 for none.
    preview: AtomicU64,
    generation: AtomicU64,
    /// Whether the finest one is wanted in color.
    color: AtomicBool,
    paused: AtomicBool,
    frames: AtomicU64,
    /// A running average, as `f64` bits.
    frame_us: AtomicU64,
    gpu_name: Mutex<String>,
}

/// `DRM_FORMAT_MOD_LINEAR`: rows one after another, no tiling or compression.
const DRM_FORMAT_MOD_LINEAR: i64 = 0;

/// The stream formats we accept. Frames are offered with an explicit LINEAR
/// modifier, not the implicit one (`DRM_FORMAT_MOD_INVALID`): with an implicit
/// modifier the compositor may hand over a buffer in whatever layout its GPU
/// driver prefers (tiled or compressed after a Mesa/KWin update, say), which
/// the Vulkan import cannot know and reads as scrambled rows. LINEAR is
/// something every GPU can render to and import, and the stride in the
/// buffer's chunk is then exactly the layout.
fn video_format_offer(with_dmabuf_modifier: bool) -> Object {
    let mut obj = object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::RGB,
            VideoFormat::RGB,
            VideoFormat::RGBA,
            VideoFormat::RGBx,
            VideoFormat::BGRx,
            VideoFormat::YUY2,
            VideoFormat::I420,
        ),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    if with_dmabuf_modifier {
        obj.properties.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: DRM_FORMAT_MOD_LINEAR,
                    alternatives: vec![DRM_FORMAT_MOD_LINEAR],
                },
            ))),
        });
    }
    obj
}

fn vk_format_for(format: VideoFormat) -> Option<vk::Format> {
    match format {
        VideoFormat::RGBA | VideoFormat::RGBx => Some(vk::Format::R8G8B8A8_UNORM),
        VideoFormat::BGRA | VideoFormat::BGRx => Some(vk::Format::B8G8R8A8_UNORM),
        VideoFormat::RGB => Some(vk::Format::R8G8B8_UNORM),
        _ => None,
    }
}

/// Mip levels needed to go from `max(width, height)` down to 1x1.
fn mip_level_count(width: u32, height: u32) -> u32 {
    32 - (width.max(height)).leading_zeros()
}

/// Scales `(width, height)` down to fit within a `max_dim x max_dim` box,
/// preserving aspect ratio, never below 1x1.
fn fit_within(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    let scale = (max_dim as f64 / width.max(height) as f64).min(1.0);
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

/// Vulkan instance/device/queue — created once, lives for the thread's
/// lifetime (the process exiting is what finally tears it down).
struct GpuContext {
    _entry: ash::Entry,
    _instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    command_pool: vk::CommandPool,
    /// The device's own name for itself.
    name: String,
}

impl GpuContext {
    fn new() -> Result<Self> {
        let entry = unsafe { ash::Entry::load()? };
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"nitwit-daemon")
            .api_version(vk::API_VERSION_1_2);
        let instance_create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&instance_create_info, None)? };

        let physical_device = unsafe { find_physical_device(&instance)? };
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(physical_device) };
        let name = unsafe { instance.get_physical_device_properties(physical_device) }
            .device_name_as_c_str()
            .map_or_else(|_| "unknown".into(), |name| name.to_string_lossy().into_owned());

        let queue_priorities = [1.0f32];
        let queue_create_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&queue_priorities);
        let device_extensions = [
            vk::KHR_EXTERNAL_MEMORY_FD_NAME.as_ptr(),
            vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME.as_ptr(),
            vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME.as_ptr(),
            vk::EXT_QUEUE_FAMILY_FOREIGN_NAME.as_ptr(),
        ];
        let device_create_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&queue_create_info))
            .enabled_extension_names(&device_extensions);
        let device = unsafe { instance.create_device(physical_device, &device_create_info, None)? };
        let queue = unsafe { device.get_device_queue(0, 0) };

        let command_pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(0)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?
        };

        Ok(Self {
            _entry: entry,
            _instance: instance,
            device,
            queue,
            memory_properties,
            command_pool,
            name,
        })
    }

    fn find_memory_type(
        &self,
        type_bits: u32,
        required_flags: vk::MemoryPropertyFlags,
    ) -> Result<u32> {
        (0..self.memory_properties.memory_type_count)
            .find(|&i| {
                type_bits & (1 << i) != 0
                    && self.memory_properties.memory_types[i as usize]
                        .property_flags
                        .contains(required_flags)
            })
            .ok_or_else(|| anyhow::anyhow!("no Vulkan memory type matches {required_flags:?}"))
    }
}

/// Picks the Vulkan device that imports the compositor's dmabuf frames: any
/// GPU with the dmabuf and DRM-modifier extensions. A frame can only be
/// imported on the GPU that rendered it, which on a hybrid laptop is the
/// integrated one (the compositor runs there), so integrated GPUs come first,
/// then discrete, then anything else. `NITWIT_VULKAN_DEVICE` overrides the
/// choice with a case-insensitive part of a device's name.
unsafe fn find_physical_device(instance: &ash::Instance) -> Result<vk::PhysicalDevice> {
    let wanted = [
        vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME,
        vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME,
        vk::KHR_EXTERNAL_MEMORY_FD_NAME,
    ];
    let override_name = std::env::var("NITWIT_VULKAN_DEVICE").ok().map(|n| n.to_lowercase());
    let mut best: Option<(u8, vk::PhysicalDevice, String)> = None;
    for pd in unsafe { instance.enumerate_physical_devices()? } {
        let props = unsafe { instance.get_physical_device_properties(pd) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy().into_owned();
        let extensions = unsafe { instance.enumerate_device_extension_properties(pd)? };
        let supported = wanted.iter().all(|w| {
            extensions
                .iter()
                .any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) } == *w)
        });
        if !supported {
            continue;
        }
        let rank = match &override_name {
            Some(wanted_name) if name.to_lowercase().contains(wanted_name) => 0,
            Some(_) => 9,
            None => match props.device_type {
                vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                vk::PhysicalDeviceType::DISCRETE_GPU => 2,
                _ => 3,
            },
        };
        if best.as_ref().is_none_or(|(r, _, _)| rank < *r) {
            best = Some((rank, pd, name));
        }
    }
    match best {
        Some((_, pd, name)) => {
            eprintln!("nitwit-daemon: capture GPU: {name}");
            Ok(pd)
        }
        None => anyhow::bail!(
            "no Vulkan device supports dmabuf import (VK_EXT_external_memory_dma_buf and VK_EXT_image_drm_format_modifier)"
        ),
    }
}

/// One mip-chain stage copied out at a small, fixed size for captured-brightness display.
struct CapturedBrightnessSlot {
    level: u32,
    extent: vk::Extent3D,
    image: vk::Image,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    layout: vk::SubresourceLayout,
    /// Whether it has been blitted into, and so has a layout to leave.
    used: bool,
}

impl CapturedBrightnessSlot {
    /// A host-readable `size` image, to be filled from the mip `level`.
    fn new(gpu: &GpuContext, format: vk::Format, level: u32, size: (u32, u32)) -> Result<Self> {
        let device = &gpu.device;
        let extent = vk::Extent3D { width: size.0, height: size.1, depth: 1 };
        let image = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(extent)
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::LINEAR)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?
        };
        let requirements = unsafe { device.get_image_memory_requirements(image) };
        let memory_type = gpu.find_memory_type(
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let memory = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(memory_type),
                None,
            )?
        };
        unsafe { device.bind_image_memory(image, memory, 0)? };
        let layout = unsafe {
            device.get_image_subresource_layout(
                image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    array_layer: 0,
                },
            )
        };
        let ptr = unsafe {
            device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?
        } as *mut u8;
        Ok(Self { level, extent, image, memory, ptr, layout, used: false })
    }

    /// Frees it; the GPU must be done with it.
    fn destroy(self, device: &ash::Device) {
        unsafe {
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// The smallest mip level still at least `size` on both sides, so that
/// blitting from it to `size` shrinks by less than half and skips no pixels.
fn source_level(extent: (u32, u32), levels: u32, size: (u32, u32)) -> u32 {
    (1..levels)
        .take_while(|&l| (extent.0 >> l) >= size.0 && (extent.1 >> l) >= size.1)
        .last()
        .unwrap_or(0)
}

/// The persistent per-session pipeline: the device-local mip chain, the
/// host-visible 1x1 readback target, and the one in-flight submission slot.
struct MipPipeline {
    /// Handles to destroy the rest with.
    device: ash::Device,
    command_pool: vk::CommandPool,
    extent: vk::Extent3D,
    format: vk::Format,
    levels: u32,
    mip_image: vk::Image,
    mip_memory: vk::DeviceMemory,
    readback_image: vk::Image,
    readback_memory: vk::DeviceMemory,
    readback_ptr: *mut u8,
    readback_layout: vk::SubresourceLayout,
    captured_brightness_slots: Vec<CapturedBrightnessSlot>,
    thumbs: Arc<SharedThumbs>,
    captured_brightness_enabled: Arc<AtomicBool>,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    /// The source frame of a submission the GPU hasn't been seen to finish,
    /// which has to outlive it.
    unfinished: Option<(vk::Image, vk::DeviceMemory)>,
    first_frame: bool,
    /// The hover preview's image, made when first wanted at its size.
    preview_slot: Option<CapturedBrightnessSlot>,
}

impl MipPipeline {
    fn new(
        gpu: &GpuContext,
        format: vk::Format,
        width: u32,
        height: u32,
        thumbs: Arc<SharedThumbs>,
        captured_brightness_enabled: Arc<AtomicBool>,
    ) -> Result<Self> {
        let device = &gpu.device;
        let extent = vk::Extent3D {
            width,
            height,
            depth: 1,
        };
        let levels = mip_level_count(width, height);

        let mip_image = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(extent)
                    .mip_levels(levels)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?
        };
        let mip_requirements = unsafe { device.get_image_memory_requirements(mip_image) };
        let mip_memory_type = gpu.find_memory_type(
            mip_requirements.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        let mip_memory = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(mip_requirements.size)
                    .memory_type_index(mip_memory_type),
                None,
            )?
        };
        unsafe { device.bind_image_memory(mip_image, mip_memory, 0)? };

        let readback_image = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D {
                        width: 1,
                        height: 1,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::LINEAR)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?
        };
        let readback_requirements = unsafe { device.get_image_memory_requirements(readback_image) };
        let readback_memory_type = gpu.find_memory_type(
            readback_requirements.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let readback_memory = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(readback_requirements.size)
                    .memory_type_index(readback_memory_type),
                None,
            )?
        };
        unsafe { device.bind_image_memory(readback_image, readback_memory, 0)? };
        let readback_layout = unsafe {
            device.get_image_subresource_layout(
                readback_image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    array_layer: 0,
                },
            )
        };
        // Mapped once and kept mapped for the pipeline's lifetime — HOST_COHERENT
        // memory needs no explicit flush/invalidate around each read.
        let readback_ptr = unsafe {
            device.map_memory(
                readback_memory,
                0,
                vk::WHOLE_SIZE,
                vk::MemoryMapFlags::empty(),
            )?
        } as *mut u8;

        // Only what the display is made from: the first thumbnail, filled from
        // the level just above its size, then each level shown as it is.
        let dim = CAPTURED_BRIGHTNESS_THUMB_MAX_DIM;
        let finest = fit_within(width, height, dim);
        let mut captured_brightness_slots = vec![CapturedBrightnessSlot::new(
            gpu,
            format,
            source_level((width, height), levels, finest),
            finest,
        )?];
        for level in nitwit_common::tile_levels((width, height)) {
            let size = nitwit_common::mip_size((width, height), level);
            captured_brightness_slots.push(CapturedBrightnessSlot::new(gpu, format, level, size)?);
        }

        let command_buffer = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(gpu.command_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0]
        };
        let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None)? };

        Ok(Self {
            device: device.clone(),
            command_pool: gpu.command_pool,
            extent,
            format,
            levels,
            mip_image,
            mip_memory,
            readback_image,
            readback_memory,
            readback_ptr,
            readback_layout,
            captured_brightness_slots,
            thumbs,
            captured_brightness_enabled,
            command_buffer,
            fence,
            unfinished: None,
            first_frame: true,
            preview_slot: None,
        })
    }

    /// Runs one captured frame through the mip chain and frees it, now or,
    /// if the GPU is late with it, on a later call. Frames that arrive while
    /// the GPU is still busy are dropped.
    fn submit(
        &mut self,
        gpu: &GpuContext,
        src_image: vk::Image,
        src_memory: vk::DeviceMemory,
        luma: &AtomicU64,
    ) -> Result<()> {
        let free = |(image, memory): (vk::Image, vk::DeviceMemory)| unsafe {
            gpu.device.free_memory(memory, None);
            gpu.device.destroy_image(image, None);
        };
        if let Some(late) = self.unfinished {
            let done = unsafe { gpu.device.get_fence_status(self.fence) };
            if !matches!(done, Ok(true)) {
                free((src_image, src_memory));
                done?;
                return Ok(());
            }
            self.unfinished = None;
            free(late);
        }
        let result = self.render(gpu, src_image, src_memory, luma);
        if self.unfinished.is_none() {
            free((src_image, src_memory));
        }
        result
    }

    /// Records and submits the mip-chain generation + readback for one
    /// captured frame, waits for it to finish, and publishes the result.
    fn render(
        &mut self,
        gpu: &GpuContext,
        src_image: vk::Image,
        src_memory: vk::DeviceMemory,
        luma: &AtomicU64,
    ) -> Result<()> {
        let device = &gpu.device;
        let packed = self.thumbs.preview.load(Ordering::Relaxed);
        let source = (self.extent.width, self.extent.height);
        let wanted = (packed != 0)
            .then(|| nitwit_common::fit_size(source, ((packed >> 32) as u32, packed as u32)));
        let have = self.preview_slot.as_ref().map(|s| (s.extent.width, s.extent.height));
        if wanted != have {
            if let Some(slot) = self.preview_slot.take() {
                slot.destroy(&gpu.device);
            }
            if let Some(size) = wanted {
                let level = source_level(source, self.levels, size);
                self.preview_slot = Some(CapturedBrightnessSlot::new(gpu, self.format, level, size)?);
            }
        }
        unsafe { device.reset_fences(std::slice::from_ref(&self.fence))? };
        unsafe {
            device
                .reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())?
        };
        unsafe {
            device
                .begin_command_buffer(self.command_buffer, &vk::CommandBufferBeginInfo::default())?
        };

        let whole_mip_range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .base_mip_level(0)
            .level_count(self.levels)
            .base_array_layer(0)
            .layer_count(1);
        let level_range = |level: u32| {
            vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .base_mip_level(level)
                .level_count(1)
                .base_array_layer(0)
                .layer_count(1)
        };
        let pipeline_barrier = |cb, barriers: &[vk::ImageMemoryBarrier]| unsafe {
            device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::HOST,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                barriers,
            )
        };

        let (mip_old_layout, mip_old_access) = if self.first_frame {
            (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty())
        } else {
            (
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::TRANSFER_READ,
            )
        };
        let (readback_old_layout, readback_old_access) = if self.first_frame {
            (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty())
        } else {
            (vk::ImageLayout::GENERAL, vk::AccessFlags::HOST_READ)
        };

        pipeline_barrier(
            self.command_buffer,
            &[
                vk::ImageMemoryBarrier::default()
                    .image(src_image)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(level_range(0)),
                vk::ImageMemoryBarrier::default()
                    .image(self.mip_image)
                    .old_layout(mip_old_layout)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_access_mask(mip_old_access)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(whole_mip_range),
            ],
        );

        let copy_in = vk::ImageCopy::default()
            .src_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(0)
                    .layer_count(1),
            )
            .dst_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(0)
                    .layer_count(1),
            )
            .extent(self.extent);
        unsafe {
            device.cmd_copy_image(
                self.command_buffer,
                src_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.mip_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(&copy_in),
            )
        };

        pipeline_barrier(
            self.command_buffer,
            &[vk::ImageMemoryBarrier::default()
                .image(self.mip_image)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(level_range(0))],
        );

        let mip_extent = |level: u32| vk::Extent3D {
            width: (self.extent.width >> level).max(1),
            height: (self.extent.height >> level).max(1),
            depth: 1,
        };
        for level in 1..self.levels {
            let src_extent = mip_extent(level - 1);
            let dst_extent = mip_extent(level);
            let blit = vk::ImageBlit::default()
                .src_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .mip_level(level - 1)
                        .layer_count(1),
                )
                .src_offsets([
                    vk::Offset3D::default(),
                    vk::Offset3D {
                        x: src_extent.width as i32,
                        y: src_extent.height as i32,
                        z: 1,
                    },
                ])
                .dst_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .mip_level(level)
                        .layer_count(1),
                )
                .dst_offsets([
                    vk::Offset3D::default(),
                    vk::Offset3D {
                        x: dst_extent.width as i32,
                        y: dst_extent.height as i32,
                        z: 1,
                    },
                ]);
            unsafe {
                device.cmd_blit_image(
                    self.command_buffer,
                    self.mip_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    self.mip_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    std::slice::from_ref(&blit),
                    vk::Filter::LINEAR,
                )
            };
            pipeline_barrier(
                self.command_buffer,
                &[vk::ImageMemoryBarrier::default()
                    .image(self.mip_image)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(level_range(level))],
            );
        }

        // Every mip level is TRANSFER_SRC_OPTIMAL at this point — pull out
        // the chosen captured-brightness levels into their own small, fixed-size images,
        // but only when something actually wants to see them.
        let captured_brightness_enabled = self.captured_brightness_enabled.load(Ordering::Relaxed);
        if captured_brightness_enabled {
            for slot in self.captured_brightness_slots.iter().chain(&self.preview_slot) {
                let (slot_old_layout, slot_old_access) = if !slot.used {
                    (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty())
                } else {
                    (vk::ImageLayout::GENERAL, vk::AccessFlags::HOST_READ)
                };
                pipeline_barrier(
                    self.command_buffer,
                    &[vk::ImageMemoryBarrier::default()
                        .image(slot.image)
                        .old_layout(slot_old_layout)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_access_mask(slot_old_access)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .subresource_range(level_range(0))],
                );
                let native = mip_extent(slot.level);
                let blit = vk::ImageBlit::default()
                    .src_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .mip_level(slot.level)
                            .layer_count(1),
                    )
                    .src_offsets([
                        vk::Offset3D::default(),
                        vk::Offset3D {
                            x: native.width as i32,
                            y: native.height as i32,
                            z: 1,
                        },
                    ])
                    .dst_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .mip_level(0)
                            .layer_count(1),
                    )
                    .dst_offsets([
                        vk::Offset3D::default(),
                        vk::Offset3D {
                            x: slot.extent.width as i32,
                            y: slot.extent.height as i32,
                            z: 1,
                        },
                    ]);
                unsafe {
                    device.cmd_blit_image(
                        self.command_buffer,
                        self.mip_image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        slot.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        std::slice::from_ref(&blit),
                        vk::Filter::LINEAR,
                    )
                };
                pipeline_barrier(
                    self.command_buffer,
                    &[vk::ImageMemoryBarrier::default()
                        .image(slot.image)
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::HOST_READ)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .subresource_range(level_range(0))],
                );
            }
        }

        pipeline_barrier(
            self.command_buffer,
            &[vk::ImageMemoryBarrier::default()
                .image(self.readback_image)
                .old_layout(readback_old_layout)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_access_mask(readback_old_access)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(level_range(0))],
        );
        let final_copy = vk::ImageCopy::default()
            .src_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(self.levels - 1)
                    .layer_count(1),
            )
            .dst_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(0)
                    .layer_count(1),
            )
            .extent(vk::Extent3D {
                width: 1,
                height: 1,
                depth: 1,
            });
        unsafe {
            device.cmd_copy_image(
                self.command_buffer,
                self.mip_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.readback_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(&final_copy),
            )
        };
        pipeline_barrier(
            self.command_buffer,
            &[vk::ImageMemoryBarrier::default()
                .image(self.readback_image)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(level_range(0))],
        );

        unsafe { device.end_command_buffer(self.command_buffer)? };
        unsafe {
            device.queue_submit(
                gpu.queue,
                std::slice::from_ref(
                    &vk::SubmitInfo::default()
                        .command_buffers(std::slice::from_ref(&self.command_buffer)),
                ),
                self.fence,
            )?
        };
        self.unfinished = Some((src_image, src_memory));
        // The images change layout once the work is queued, however long
        // it then takes.
        self.first_frame = false;
        if captured_brightness_enabled {
            for slot in self.captured_brightness_slots.iter_mut().chain(&mut self.preview_slot) {
                slot.used = true;
            }
        }

        // Waited out here rather than deferred to whenever the next frame
        // happens to show up: KWin's portal stream is damage-gated and can
        // go quiet for a long time when the screen is static, so "check the
        // previous submission's fence when the next frame arrives" would
        // leave `luma` stuck on a stale value indefinitely. A bounded wait
        // is fine in practice — this mip chain finishes in well under a
        // millisecond on this hardware (confirmed in the `mip_average`
        // example) — but TODO: replace with a PipeWire timer source so this
        // thread's event loop never blocks at all, once that's worth doing.
        unsafe { device.wait_for_fences(std::slice::from_ref(&self.fence), true, 200_000_000)? };
        self.unfinished = None;

        let texel = unsafe {
            std::slice::from_raw_parts(
                self.readback_ptr.add(self.readback_layout.offset as usize),
                4,
            )
        };
        let (r, g, b) = match self.format {
            vk::Format::B8G8R8A8_UNORM => (texel[2], texel[1], texel[0]),
            vk::Format::R8G8B8A8_UNORM => (texel[0], texel[1], texel[2]),
            _ => (texel[0], texel[0], texel[0]),
        };
        let value = 0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64;
        luma.store(value.to_bits(), Ordering::Relaxed);

        if captured_brightness_enabled {
            let color = self.thumbs.color.load(Ordering::Relaxed);
            let format = self.format;
            // The finest is the first slot; the levels after it are always gray.
            let read = |slot: &CapturedBrightnessSlot, color: bool| {
                let width = slot.extent.width as usize;
                let height = slot.extent.height;
                let mut pixels =
                    Vec::with_capacity(width * height as usize * Thumb::bytes_per_pixel(color));
                for y in 0..height {
                    let row = unsafe {
                        std::slice::from_raw_parts(
                            slot.ptr.add(
                                (slot.layout.offset + y as u64 * slot.layout.row_pitch) as usize,
                            ),
                            width * 4,
                        )
                    };
                    match (color, format) {
                        // Already in the order the app draws.
                        (true, vk::Format::B8G8R8A8_UNORM) => pixels.extend_from_slice(row),
                        (true, _) => {
                            for px in row.chunks_exact(4) {
                                pixels.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                            }
                        }
                        (false, _) => pixels.extend(row.chunks_exact(4).map(|px| {
                            let (r, g, b) = match format {
                                vk::Format::B8G8R8A8_UNORM => (px[2], px[1], px[0]),
                                vk::Format::R8G8B8A8_UNORM => (px[0], px[1], px[2]),
                                _ => (px[0], px[0], px[0]),
                            };
                            (0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64) as u8
                        })),
                    }
                }
                Thumb { width: slot.extent.width, height, color, pixels }
            };
            if let Some((finest, levels)) = self.captured_brightness_slots.split_first() {
                *self.thumbs.latest.lock().unwrap() = Some(Captured {
                    finest: read(finest, color),
                    levels: levels.iter().map(|slot| read(slot, false)).collect(),
                    preview: self.preview_slot.as_ref().map(|slot| read(slot, color)),
                });
                self.thumbs.generation.fetch_add(1, Ordering::Relaxed);
            }
        }

        Ok(())
    }
}

/// A pipeline is replaced whenever the stream renegotiates its format, and
/// dropped with each capture session, so it gives back what it made.
impl Drop for MipPipeline {
    fn drop(&mut self) {
        let device = &self.device;
        if self.unfinished.is_some() {
            let fence = std::slice::from_ref(&self.fence);
            // Leaking beats destroying what a hung GPU may still be using.
            if unsafe { device.wait_for_fences(fence, true, 1_000_000_000) }.is_err() {
                return;
            }
        }
        for slot in self.captured_brightness_slots.drain(..).chain(self.preview_slot.take()) {
            slot.destroy(device);
        }
        unsafe {
            if let Some((image, memory)) = self.unfinished.take() {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            device.destroy_fence(self.fence, None);
            device.free_command_buffers(self.command_pool, std::slice::from_ref(&self.command_buffer));
            device.destroy_image(self.readback_image, None);
            device.free_memory(self.readback_memory, None);
            device.destroy_image(self.mip_image, None);
            device.free_memory(self.mip_memory, None);
        }
    }
}

/// Borrows `gpu` rather than owning it: the GPU context is created once in
/// `run` and reused across every reconnect in the retry loop below, since
/// it's tied to the machine's physical device, not to any one portal/stream
/// session.
struct UserData<'g> {
    format: VideoInfoRaw,
    gpu: &'g GpuContext,
    pipeline: Option<MipPipeline>,
    luma: Arc<AtomicU64>,
    thumbs: Arc<SharedThumbs>,
    captured_brightness_enabled: Arc<AtomicBool>,
    ready_tx: Option<mpsc::Sender<Result<()>>>,
}

/// Runs the capture pipeline for the process's lifetime, reconnecting (fresh
/// portal session, fresh PipeWire stream) whenever the current one dies —
/// because the system just resumed from suspend (which the portal's
/// `ScreenCast` session and its PipeWire stream are known not to survive),
/// because the stream or core connection itself reports an error/disconnect
/// after having been live, or because the compositor that granted the
/// session restarted (e.g. a logout/login) and so destroyed its node out
/// from under us — see `run_stream`'s registry listener. The very first
/// connection attempt still has to succeed before this returns, same as
/// before — only `ready_tx`'s *first* send matters, so later reconnects
/// don't block anything.
fn run(
    luma: Arc<AtomicU64>,
    thumbs: Arc<SharedThumbs>,
    captured_brightness_enabled: Arc<AtomicBool>,
    ready_tx: mpsc::Sender<Result<()>>,
) -> Result<()> {
    let gpu = GpuContext::new()?;
    *thumbs.gpu_name.lock().unwrap() = gpu.name.clone();
    pw::init();

    let (resume_tx, mut resume_rx) = pw::channel::channel::<()>();
    suspend::watch_resume(move || {
        let _ = resume_tx.send(());
    })?;

    let mut ready_tx = Some(ready_tx);
    loop {
        let (result, rx) = run_session(
            &gpu,
            &luma,
            &thumbs,
            &captured_brightness_enabled,
            &mut ready_tx,
            resume_rx,
        );
        resume_rx = rx;
        match result {
            Ok(()) => {
                log::info(EventData::CaptureReconnecting {
                    reason: "the capture session ended".into(),
                });
            }
            Err(e) => {
                log::error("capture", format!("session failed: {e:#} — retrying in 2s"));
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    }
}

/// One attempt: negotiate a portal session, run its PipeWire stream until it
/// dies (quit requested via `resume_rx`, or the stream's own state turns
/// Error/unexpectedly-Unconnected), then hand `resume_rx` back so the caller
/// can feed it to the next attempt — always, even on failure, so a session
/// that never got far enough to see a resume doesn't silently cost the
/// *next* attempt its ability to react to one too. That's why this returns a
/// plain tuple rather than `Result<Receiver<()>>`: the latter would drop
/// `resume_rx` on every `?` between here and the first point it's attached.
fn run_session(
    gpu: &GpuContext,
    luma: &Arc<AtomicU64>,
    thumbs: &Arc<SharedThumbs>,
    captured_brightness_enabled: &Arc<AtomicBool>,
    ready_tx: &mut Option<mpsc::Sender<Result<()>>>,
    resume_rx: pw::channel::Receiver<()>,
) -> (Result<()>, pw::channel::Receiver<()>) {
    let session = match portal::start_session() {
        Ok(s) => s,
        Err(e) => return (Err(e), resume_rx),
    };
    log::info(EventData::CaptureReady { node_id: session.node_id });

    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => return (Err(e.into()), resume_rx),
    };

    // Attached as early as possible: everything from here on can fail
    // through plain `?` inside the closure below without ever risking
    // `resume_rx` itself — ownership already moved into `attached_resume`,
    // which gets `.deattach()`-ed back out unconditionally at the bottom.
    let attached_resume = {
        let mainloop_for_quit = mainloop.clone();
        resume_rx.attach(mainloop.loop_(), move |()| {
            log::info(EventData::SystemResumed);
            mainloop_for_quit.quit();
        })
    };

    let result = run_stream(gpu, luma, thumbs, captured_brightness_enabled, ready_tx, &mainloop, session);
    (result, attached_resume.deattach())
}

/// The fallible middle section of [`run_session`] — building the PipeWire
/// stream and listener and running the mainloop — split out so `?` can be
/// used freely without endangering `resume_rx` (see `run_session`'s docs).
fn run_stream(
    gpu: &GpuContext,
    luma: &Arc<AtomicU64>,
    thumbs: &Arc<SharedThumbs>,
    captured_brightness_enabled: &Arc<AtomicBool>,
    ready_tx: &mut Option<mpsc::Sender<Result<()>>>,
    mainloop: &pw::main_loop::MainLoopRc,
    session: portal::ScreenCastSession,
) -> Result<()> {
    let context = pw::context::ContextRc::new(mainloop, None)?;
    let core = context.connect_fd_rc(session.pipewire_fd, None)?;

    // Catches a fatal error on the connection itself (e.g. the central
    // PipeWire server going away) — distinct from the registry listener
    // below, which catches the narrower, and so far the only observed in
    // practice, case of just our one node dying under us.
    let _core_listener = core
        .add_listener_local()
        .error({
            let mainloop = mainloop.clone();
            move |id, _seq, res, message| {
                log::error(
                    "capture",
                    format!("PipeWire core error (object {id}, {res}): {message} — reconnecting"),
                );
                mainloop.quit();
            }
        })
        .register();

    // The portal's negotiated node is owned by the compositor instance that
    // granted it, not by the PipeWire server itself (which, being a
    // separate, longer-lived service, keeps running across a logout) — so
    // logging out and back in, which restarts the compositor, silently
    // destroys this node without the stream itself necessarily reporting an
    // error or a state change: `process` just stops being called forever,
    // leaving `luma` frozen on whatever it last saw (confirmed live: the
    // webcam's independent `ambient` reading kept moving while `content`
    // sat on one exact value for minutes after a logout/login). Watching
    // the registry for this specific node's removal is how PipeWire clients
    // are meant to notice that, and — unlike a "no frames in N seconds"
    // timeout — doesn't risk a spurious reconnect when the screen is simply
    // static for a while, which KWin's damage-gated screencast does on
    // purpose (see `MipPipeline::submit`'s doc comment).
    let registry = core.get_registry()?;
    let _registry_listener = registry
        .add_listener_local()
        .global_remove({
            let mainloop = mainloop.clone();
            let node_id = session.node_id;
            move |id| {
                if id == node_id {
                    log::info(EventData::CaptureReconnecting {
                        reason: format!("node {node_id} disappeared (compositor restarted?)"),
                    });
                    mainloop.quit();
                }
            }
        })
        .register();

    let user_data = UserData {
        format: Default::default(),
        gpu,
        pipeline: None,
        luma: Arc::clone(luma),
        thumbs: Arc::clone(thumbs),
        captured_brightness_enabled: Arc::clone(captured_brightness_enabled),
        ready_tx: ready_tx.take(),
    };

    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream = pw::stream::StreamRc::new(core.clone(), "nitwit-screen-capture", props)?;

    let _listener = stream
        .add_local_listener_with_user_data(user_data)
        .state_changed({
            let mainloop = mainloop.clone();
            move |_stream, _user_data, old, new| {
                let broke = matches!(new, pw::stream::StreamState::Error(_))
                    || (matches!(old, pw::stream::StreamState::Streaming | pw::stream::StreamState::Paused)
                        && matches!(new, pw::stream::StreamState::Unconnected));
                if broke {
                    log::info(EventData::CaptureReconnecting {
                        reason: format!("stream went from {old:?} to {new:?}"),
                    });
                    mainloop.quit();
                }
            }
        })
        .param_changed(|_stream, user_data, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            if user_data.format.parse(param).is_err() {
                return;
            }
            let Some(vk_format) = vk_format_for(user_data.format.format()) else {
                log::info(EventData::ScreenFormatUnhandled {
                    format: format!("{:?}", user_data.format.format()),
                });
                return;
            };
            let size = user_data.format.size();
            match MipPipeline::new(
                user_data.gpu,
                vk_format,
                size.width,
                size.height,
                Arc::clone(&user_data.thumbs),
                Arc::clone(&user_data.captured_brightness_enabled),
            ) {
                Ok(pipeline) => {
                    user_data.pipeline = Some(pipeline);
                    if let Some(tx) = user_data.ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                }
                Err(e) => log::error("capture", format!("failed to set up the GPU mip pipeline: {e:#}")),
            }
        })
        .process(|stream, user_data| {
            let Some(pipeline) = user_data.pipeline.as_mut() else {
                return;
            };

            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            if data.type_() != spa::buffer::DataType::DmaBuf {
                return;
            }
            let raw_fd: RawFd = data.fd() as RawFd;
            let dup_fd = unsafe { libc::dup(raw_fd) };
            if dup_fd < 0 {
                return;
            }
            let fd: OwnedFd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(dup_fd) };
            let chunk = data.chunk();
            let modifier = user_data.format.modifier();

            match import_dmabuf(
                user_data.gpu,
                pipeline,
                fd.as_raw_fd(),
                chunk.offset(),
                chunk.size(),
                chunk.stride(),
                modifier,
            ) {
                Ok((src_image, src_memory)) => {
                    // Vulkan took ownership of the fd on a successful import.
                    std::mem::forget(fd);
                    let before = user_data.luma.load(Ordering::Relaxed);
                    let started = std::time::Instant::now();
                    if let Err(e) =
                        pipeline.submit(user_data.gpu, src_image, src_memory, &user_data.luma)
                    {
                        log::error("capture", format!("submitting the GPU mip chain failed: {e:#}"));
                    }
                    let thumbs = &user_data.thumbs;
                    let us = started.elapsed().as_secs_f64() * 1e6;
                    let average = f64::from_bits(thumbs.frame_us.load(Ordering::Relaxed));
                    let average = if average == 0.0 { us } else { average * 0.95 + us * 0.05 };
                    thumbs.frame_us.store(average.to_bits(), Ordering::Relaxed);
                    thumbs.frames.fetch_add(1, Ordering::Relaxed);
                    if user_data.luma.load(Ordering::Relaxed) != before {
                        user_data.thumbs.changed.raise();
                    }
                }
                Err(e) => {
                    log::error("capture", format!("importing the captured frame into Vulkan failed: {e:#}"))
                }
            }
        })
        .register()?;

    let dmabuf_bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(video_format_offer(true)),
    )?
    .0
    .into_inner();
    let memory_bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(video_format_offer(false)),
    )?
    .0
    .into_inner();
    let mut params = [
        Pod::from_bytes(&dmabuf_bytes).unwrap(),
        Pod::from_bytes(&memory_bytes).unwrap(),
    ];

    stream.connect(
        spa::utils::Direction::Input,
        Some(session.node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    // Pausing has to happen on this thread, so it looks now and then.
    let pause_check = mainloop.loop_().add_timer({
        let (stream, thumbs) = (stream.clone(), Arc::clone(thumbs));
        let active = std::cell::Cell::new(true);
        move |_| {
            let wanted = !thumbs.paused.load(Ordering::Relaxed);
            if active.get() != wanted {
                match stream.set_active(wanted) {
                    Ok(()) => active.set(wanted),
                    Err(e) => log::error("capture", format!("pausing the stream failed: {e}")),
                }
            }
        }
    });
    pause_check
        .update_timer(Some(PAUSE_CHECK), Some(PAUSE_CHECK))
        .into_result()?;

    // Blocks until `mainloop.quit()` is called — by the resume listener in
    // `run_session`, or by the state_changed listener above noticing the
    // stream broke.
    mainloop.run();
    Ok(())
}

fn import_dmabuf(
    gpu: &GpuContext,
    pipeline: &MipPipeline,
    fd: RawFd,
    offset: u32,
    _size: u32,
    stride: i32,
    modifier: u64,
) -> Result<(vk::Image, vk::DeviceMemory)> {
    let device = &gpu.device;
    let plane_layout = vk::SubresourceLayout::default()
        .offset(offset as u64)
        // Must be zero for an explicit layout (VUID-VkImageDrmFormatModifierExplicitCreateInfoEXT).
        .size(0)
        .row_pitch(stride as u64);
    let is_explicit_modifier = modifier != DRM_FORMAT_MOD_INVALID as u64;
    let mut drm_modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(modifier)
        .plane_layouts(std::slice::from_ref(&plane_layout));
    let mut external_memory_info = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut image_create_info = vk::ImageCreateInfo::default()
        .push_next(&mut external_memory_info)
        .image_type(vk::ImageType::TYPE_2D)
        .format(pipeline.format)
        .extent(pipeline.extent)
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(if is_explicit_modifier {
            vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
        } else {
            vk::ImageTiling::LINEAR
        })
        .usage(vk::ImageUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    if is_explicit_modifier {
        image_create_info = image_create_info.push_next(&mut drm_modifier_info);
    }
    let image = unsafe { device.create_image(&image_create_info, None)? };

    let image_requirements_info = vk::ImageMemoryRequirementsInfo2::default().image(image);
    let mut requirements2 = vk::MemoryRequirements2::default();
    unsafe { device.get_image_memory_requirements2(&image_requirements_info, &mut requirements2) };
    let memory_type_index = gpu.find_memory_type(
        requirements2.memory_requirements.memory_type_bits,
        vk::MemoryPropertyFlags::empty(),
    )?;

    // `fd` is caller-owned (an `OwnedFd` it hasn't forgotten yet) until this
    // import actually succeeds, at which point Vulkan takes ownership of it
    // and the caller must forget it instead of letting it close normally.
    let mut import_info = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(fd);
    let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements2.memory_requirements.size)
        .memory_type_index(memory_type_index)
        .push_next(&mut import_info)
        .push_next(&mut dedicated_info);
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(e) => {
            unsafe { device.destroy_image(image, None) };
            return Err(e.into());
        }
    };
    if let Err(e) = unsafe { device.bind_image_memory(image, memory, 0) } {
        unsafe {
            device.free_memory(memory, None);
            device.destroy_image(image, None);
        }
        return Err(e.into());
    }
    Ok((image, memory))
}
