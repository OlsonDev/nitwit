//! Takes one real dmabuf frame from the portal-negotiated PipeWire stream
//! and imports it into Vulkan as a GPU-resident image — zero-copy, no
//! pixels ever touch the CPU. Picks the Intel iGPU explicitly, since
//! that's the GPU that actually renders this laptop's panel (and thus
//! produced the dmabuf); a dmabuf can only be imported on the GPU that
//! allocated it.
//!
//! This only proves the import succeeds (binds real device memory to a
//! real `VkImage`). Generating the mipmap chain and reading back the
//! averaged texel is the next step, not this one.
//!
//! Run with `cargo run -p nitwit-daemon --example vulkan_import`.
//! **Shows the screen-picker dialog — pick a screen and confirm.**

use std::cell::RefCell;
use std::ffi::CStr;
use std::os::fd::{OwnedFd, RawFd};
use std::rc::Rc;

use ash::vk;
use pipewire as pw;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{object, property, Object, Pod, Property, PropertyFlags};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle};

const DRM_FORMAT_MOD_INVALID: i64 = 0x00ff_ffff_ffff_ffffu64 as i64;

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
                    default: DRM_FORMAT_MOD_INVALID,
                    alternatives: vec![DRM_FORMAT_MOD_INVALID],
                },
            ))),
        });
    }
    obj
}

/// Maps the handful of packed formats we offered to their Vulkan
/// equivalent. The trailing byte in `*x` formats (unused padding) lines
/// up with Vulkan's alpha channel, which we simply don't read.
fn vk_format_for(format: VideoFormat) -> Option<vk::Format> {
    match format {
        VideoFormat::RGBA | VideoFormat::RGBx => Some(vk::Format::R8G8B8A8_UNORM),
        VideoFormat::BGRA | VideoFormat::BGRx => Some(vk::Format::B8G8R8A8_UNORM),
        VideoFormat::RGB => Some(vk::Format::R8G8B8_UNORM),
        _ => None,
    }
}

struct CapturedFrame {
    fd: OwnedFd,
    offset: u32,
    size: u32,
    stride: i32,
    width: u32,
    height: u32,
    vk_format: vk::Format,
    modifier: u64,
}

struct UserData {
    format: VideoInfoRaw,
    captured: Rc<RefCell<Option<CapturedFrame>>>,
    mainloop: pw::main_loop::MainLoopWeak,
}

fn capture_one_dmabuf_frame() -> anyhow::Result<CapturedFrame> {
    let session = nitwit_daemon::portal::start_session()?;
    println!("portal session ready: node_id={}", session.node_id);

    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(session.pipewire_fd, None)?;

    let captured: Rc<RefCell<Option<CapturedFrame>>> = Rc::new(RefCell::new(None));
    let user_data = UserData {
        format: Default::default(),
        captured: captured.clone(),
        mainloop: mainloop.downgrade(),
    };

    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream = pw::stream::StreamBox::new(&core, "nitwit-vulkan-import", props)?;

    let _listener = stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(|_stream, _user_data, old, new| {
            println!("stream state: {old:?} -> {new:?}");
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
            let _ = user_data.format.parse(param);
        })
        .process(|stream, user_data| {
            if user_data.captured.borrow().is_some() {
                return;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            if data.type_() != spa::buffer::DataType::DmaBuf {
                println!("got a non-dmabuf frame, waiting for a dmabuf one instead");
                return;
            }
            let Some(vk_format) = vk_format_for(user_data.format.format()) else {
                println!(
                    "unhandled negotiated format {:?}",
                    user_data.format.format()
                );
                return;
            };
            let raw_fd: RawFd = data.fd() as RawFd;
            // The buffer (and its fd) is recycled back to the stream the
            // moment it drops, so take our own independent copy now —
            // Vulkan's import also needs to own whatever fd it's given.
            let dup_fd = unsafe { libc::dup(raw_fd) };
            if dup_fd < 0 {
                println!("dup() of dmabuf fd failed");
                return;
            }
            let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(dup_fd) };
            let chunk = data.chunk();
            *user_data.captured.borrow_mut() = Some(CapturedFrame {
                fd,
                offset: chunk.offset(),
                size: chunk.size(),
                stride: chunk.stride(),
                width: user_data.format.size().width,
                height: user_data.format.size().height,
                vk_format,
                modifier: user_data.format.modifier(),
            });
            if let Some(ml) = user_data.mainloop.upgrade() {
                ml.quit();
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

    mainloop.run();

    let frame = captured.borrow_mut().take();
    frame.ok_or_else(|| anyhow::anyhow!("stream stopped without ever producing a dmabuf frame"))
}

unsafe fn find_intel_physical_device(
    instance: &ash::Instance,
) -> anyhow::Result<vk::PhysicalDevice> {
    let devices = unsafe { instance.enumerate_physical_devices()? };
    for pd in devices {
        let props = unsafe { instance.get_physical_device_properties(pd) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy();
        println!("Vulkan device: {name}");
        if name.contains("Intel") {
            return Ok(pd);
        }
    }
    anyhow::bail!("no Intel GPU found among Vulkan physical devices")
}

fn main() -> anyhow::Result<()> {
    let frame = capture_one_dmabuf_frame()?;
    println!(
        "captured dmabuf frame: fd={:?} {}x{} format={:?} modifier={:#x} offset={} stride={} size={}",
        frame.fd, frame.width, frame.height, frame.vk_format, frame.modifier,
        frame.offset, frame.stride, frame.size,
    );

    let entry = unsafe { ash::Entry::load()? };

    let app_info = vk::ApplicationInfo::default()
        .application_name(c"nitwit-vulkan-import")
        .api_version(vk::API_VERSION_1_2);
    let instance_create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&instance_create_info, None)? };
    println!("created Vulkan instance");

    let physical_device = unsafe { find_intel_physical_device(&instance)? };
    println!("picked physical device");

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
    println!("created logical device");

    // DRM_FORMAT_MOD_INVALID means "no real modifier — plain linear
    // layout", not a modifier value to hand to the *explicit* modifier
    // create-info struct. The stride (width*4, tightly packed) confirms
    // linear, so we import with ordinary LINEAR tiling instead of the
    // DRM-modifier tiling path.
    let plane_layout = vk::SubresourceLayout::default()
        .offset(frame.offset as u64)
        .size(frame.size as u64)
        .row_pitch(frame.stride as u64);
    let is_explicit_modifier = frame.modifier != DRM_FORMAT_MOD_INVALID as u64;
    let mut drm_modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(frame.modifier)
        .plane_layouts(std::slice::from_ref(&plane_layout));
    let mut external_memory_info = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut image_create_info = vk::ImageCreateInfo::default()
        .push_next(&mut external_memory_info)
        .image_type(vk::ImageType::TYPE_2D)
        .format(frame.vk_format)
        .extent(vk::Extent3D {
            width: frame.width,
            height: frame.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(if is_explicit_modifier {
            vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
        } else {
            vk::ImageTiling::LINEAR
        })
        .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    if is_explicit_modifier {
        image_create_info = image_create_info.push_next(&mut drm_modifier_info);
    }
    let image = unsafe { device.create_image(&image_create_info, None)? };
    println!(
        "created VkImage ({})",
        if is_explicit_modifier {
            "DRM modifier tiling"
        } else {
            "linear tiling"
        }
    );

    let image_requirements_info = vk::ImageMemoryRequirementsInfo2::default().image(image);
    let mut requirements2 = vk::MemoryRequirements2::default();
    unsafe {
        device.get_image_memory_requirements2(&image_requirements_info, &mut requirements2);
    }
    let requirements = requirements2.memory_requirements;

    let memory_properties =
        unsafe { instance.get_physical_device_memory_properties(physical_device) };
    let memory_type_index = (0..memory_properties.memory_type_count)
        .find(|&i| requirements.memory_type_bits & (1 << i) != 0)
        .ok_or_else(|| {
            anyhow::anyhow!("no compatible Vulkan memory type for the imported dmabuf")
        })?;

    // Vulkan takes ownership of this fd on a successful import.
    let import_fd = std::os::fd::IntoRawFd::into_raw_fd(frame.fd);
    let mut import_info = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(import_fd);
    let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type_index)
        .push_next(&mut import_info)
        .push_next(&mut dedicated_info);
    let memory = match unsafe { device.allocate_memory(&allocate_info, None) } {
        Ok(memory) => memory,
        Err(e) => {
            // Import failed: Vulkan did *not* take ownership, so we still
            // own (and must close) the fd ourselves.
            unsafe { libc::close(import_fd) };
            return Err(e.into());
        }
    };
    println!("imported dmabuf as VkDeviceMemory (memory_type_index={memory_type_index})");

    let bind_info = vk::BindImageMemoryInfo::default()
        .image(image)
        .memory(memory)
        .memory_offset(0);
    unsafe { device.bind_image_memory2(std::slice::from_ref(&bind_info))? };
    println!("bound VkImage to the imported dmabuf — zero-copy GPU import succeeded");

    unsafe {
        device.free_memory(memory, None);
        device.destroy_image(image, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
    }
    Ok(())
}
