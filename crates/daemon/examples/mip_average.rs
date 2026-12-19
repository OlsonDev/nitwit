//! Takes one real dmabuf screen frame, imports it into Vulkan (same as
//! `vulkan_import`), then generates a full mipmap chain down to 1x1 via
//! `vkCmdBlitImage`'s linear-filtered downsampling — box-filter averaging,
//! entirely on the GPU — and reads back the final texel as this frame's
//! average screen brightness.
//!
//! Box-filter averaging is linear in R/G/B, so mipmapping the color image
//! directly and computing luma from the final texel gives the same number
//! as converting to luma first and mipmapping that (what the daemon will
//! eventually do, to also expose intermediate levels for the app window).
//!
//! Run with `cargo run -p nitwit-daemon --example mip_average`.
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
    let stream = pw::stream::StreamBox::new(&core, "nitwit-mip-average", props)?;

    let _listener = stream
        .add_local_listener_with_user_data(user_data)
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
                return;
            }
            let Some(vk_format) = vk_format_for(user_data.format.format()) else {
                return;
            };
            let raw_fd: RawFd = data.fd() as RawFd;
            let dup_fd = unsafe { libc::dup(raw_fd) };
            if dup_fd < 0 {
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
        if name.contains("Intel") {
            return Ok(pd);
        }
    }
    anyhow::bail!("no Intel GPU found among Vulkan physical devices")
}

fn find_memory_type(
    memory_properties: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required_flags: vk::MemoryPropertyFlags,
) -> anyhow::Result<u32> {
    (0..memory_properties.memory_type_count)
        .find(|&i| {
            type_bits & (1 << i) != 0
                && memory_properties.memory_types[i as usize]
                    .property_flags
                    .contains(required_flags)
        })
        .ok_or_else(|| anyhow::anyhow!("no Vulkan memory type matches {required_flags:?}"))
}

/// Mip levels needed to go from `max(width, height)` down to 1x1.
fn mip_level_count(width: u32, height: u32) -> u32 {
    32 - (width.max(height)).leading_zeros()
}

fn main() -> anyhow::Result<()> {
    let frame = capture_one_dmabuf_frame()?;
    println!(
        "captured dmabuf frame: {}x{} format={:?} modifier={:#x}",
        frame.width, frame.height, frame.vk_format, frame.modifier,
    );

    let entry = unsafe { ash::Entry::load()? };
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"nitwit-mip-average")
        .api_version(vk::API_VERSION_1_2);
    let instance_create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&instance_create_info, None)? };

    let physical_device = unsafe { find_intel_physical_device(&instance)? };
    let memory_properties =
        unsafe { instance.get_physical_device_memory_properties(physical_device) };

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

    // --- Import the captured frame (same approach as vulkan_import) ---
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
    let extent = vk::Extent3D {
        width: frame.width,
        height: frame.height,
        depth: 1,
    };
    let mut src_image_info = vk::ImageCreateInfo::default()
        .push_next(&mut external_memory_info)
        .image_type(vk::ImageType::TYPE_2D)
        .format(frame.vk_format)
        .extent(extent)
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
        src_image_info = src_image_info.push_next(&mut drm_modifier_info);
    }
    let src_image = unsafe { device.create_image(&src_image_info, None)? };

    let src_requirements_info = vk::ImageMemoryRequirementsInfo2::default().image(src_image);
    let mut src_requirements2 = vk::MemoryRequirements2::default();
    unsafe {
        device.get_image_memory_requirements2(&src_requirements_info, &mut src_requirements2)
    };
    let src_memory_type = find_memory_type(
        &memory_properties,
        src_requirements2.memory_requirements.memory_type_bits,
        vk::MemoryPropertyFlags::empty(),
    )?;

    let import_fd = std::os::fd::IntoRawFd::into_raw_fd(frame.fd);
    let mut import_info = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(import_fd);
    let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(src_image);
    let src_allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(src_requirements2.memory_requirements.size)
        .memory_type_index(src_memory_type)
        .push_next(&mut import_info)
        .push_next(&mut dedicated_info);
    let src_memory = match unsafe { device.allocate_memory(&src_allocate_info, None) } {
        Ok(memory) => memory,
        Err(e) => {
            unsafe { libc::close(import_fd) };
            return Err(e.into());
        }
    };
    unsafe {
        device.bind_image_memory2(std::slice::from_ref(
            &vk::BindImageMemoryInfo::default()
                .image(src_image)
                .memory(src_memory),
        ))?
    };
    println!("imported source frame into Vulkan");

    // --- Device-local image to hold the full mip chain ---
    let levels = mip_level_count(frame.width, frame.height);
    println!("generating {levels} mip levels down to 1x1");
    let mip_image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(frame.vk_format)
        .extent(extent)
        .mip_levels(levels)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let mip_image = unsafe { device.create_image(&mip_image_info, None)? };
    let mip_requirements = unsafe { device.get_image_memory_requirements(mip_image) };
    let mip_memory_type = find_memory_type(
        &memory_properties,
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

    // --- 1x1 host-visible image to read the final averaged texel back from ---
    let readback_image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(frame.vk_format)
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
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let readback_image = unsafe { device.create_image(&readback_image_info, None)? };
    let readback_requirements = unsafe { device.get_image_memory_requirements(readback_image) };
    let readback_memory_type = find_memory_type(
        &memory_properties,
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

    // --- Record: copy src -> mip level 0, blit-downsample the chain, copy the last level -> readback ---
    let command_pool = unsafe {
        device.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(0),
            None,
        )?
    };
    let command_buffer = unsafe {
        device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(command_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1),
        )?[0]
    };

    unsafe { device.begin_command_buffer(command_buffer, &vk::CommandBufferBeginInfo::default())? };

    let color_subresource = |level: u32| {
        vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .base_mip_level(level)
            .level_count(1)
            .base_array_layer(0)
            .layer_count(1)
    };
    let barrier = |image: vk::Image,
                   level: u32,
                   old: vk::ImageLayout,
                   new: vk::ImageLayout,
                   src_access: vk::AccessFlags,
                   dst_access: vk::AccessFlags| {
        vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(old)
            .new_layout(new)
            .src_access_mask(src_access)
            .dst_access_mask(dst_access)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(color_subresource(level))
    };
    let pipeline_barrier = |cb, barriers: &[vk::ImageMemoryBarrier]| unsafe {
        device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            barriers,
        )
    };

    // src: UNDEFINED -> TRANSFER_SRC; mip level 0: UNDEFINED -> TRANSFER_DST
    pipeline_barrier(
        command_buffer,
        &[
            barrier(
                src_image,
                0,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_READ,
            ),
            barrier(
                mip_image,
                0,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
            ),
        ],
    );

    let copy = vk::ImageCopy::default()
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
        .extent(extent);
    unsafe {
        device.cmd_copy_image(
            command_buffer,
            src_image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            mip_image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            std::slice::from_ref(&copy),
        )
    };

    // mip level 0: TRANSFER_DST -> TRANSFER_SRC, ready to be downsampled from
    pipeline_barrier(
        command_buffer,
        &[barrier(
            mip_image,
            0,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::TRANSFER_READ,
        )],
    );

    // Pre-transition every remaining mip level (still UNDEFINED) to TRANSFER_DST up front.
    pipeline_barrier(
        command_buffer,
        &[vk::ImageMemoryBarrier::default()
            .image(mip_image)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .base_mip_level(1)
                    .level_count(levels - 1)
                    .base_array_layer(0)
                    .layer_count(1),
            )],
    );

    let mip_extent = |level: u32| vk::Extent3D {
        width: (frame.width >> level).max(1),
        height: (frame.height >> level).max(1),
        depth: 1,
    };
    for level in 1..levels {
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
                command_buffer,
                mip_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                mip_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(&blit),
                vk::Filter::LINEAR,
            )
        };
        // This level: TRANSFER_DST -> TRANSFER_SRC, so the next iteration (or the final readback) can read it.
        pipeline_barrier(
            command_buffer,
            &[barrier(
                mip_image,
                level,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::TRANSFER_READ,
            )],
        );
    }

    pipeline_barrier(
        command_buffer,
        &[barrier(
            readback_image,
            0,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        )],
    );
    let final_copy = vk::ImageCopy::default()
        .src_subresource(
            vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(levels - 1)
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
            command_buffer,
            mip_image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            readback_image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            std::slice::from_ref(&final_copy),
        )
    };
    pipeline_barrier(
        command_buffer,
        &[barrier(
            readback_image,
            0,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::GENERAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::HOST_READ,
        )],
    );

    unsafe { device.end_command_buffer(command_buffer)? };

    let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None)? };
    unsafe {
        device.queue_submit(
            queue,
            std::slice::from_ref(
                &vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&command_buffer)),
            ),
            fence,
        )?;
        device.wait_for_fences(std::slice::from_ref(&fence), true, u64::MAX)?;
    }
    println!("mip chain generated and copied to a readable 1x1 image");

    let layout = unsafe {
        device.get_image_subresource_layout(
            readback_image,
            vk::ImageSubresource {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                array_layer: 0,
            },
        )
    };
    let ptr = unsafe {
        device.map_memory(
            readback_memory,
            0,
            vk::WHOLE_SIZE,
            vk::MemoryMapFlags::empty(),
        )?
    };
    let texel =
        unsafe { std::slice::from_raw_parts((ptr as *const u8).add(layout.offset as usize), 4) };
    let (r, g, b) = match frame.vk_format {
        vk::Format::B8G8R8A8_UNORM => (texel[2], texel[1], texel[0]),
        vk::Format::R8G8B8A8_UNORM => (texel[0], texel[1], texel[2]),
        _ => (texel[0], texel[0], texel[0]),
    };
    let luma = 0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64;
    println!("average screen color: r={r} g={g} b={b} -> luma={luma:.1}/255");
    unsafe { device.unmap_memory(readback_memory) };

    unsafe {
        device.destroy_fence(fence, None);
        device.destroy_command_pool(command_pool, None);
        device.free_memory(readback_memory, None);
        device.destroy_image(readback_image, None);
        device.free_memory(mip_memory, None);
        device.destroy_image(mip_image, None);
        device.free_memory(src_memory, None);
        device.destroy_image(src_image, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
    }
    Ok(())
}
