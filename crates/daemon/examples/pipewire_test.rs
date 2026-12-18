//! Connects to the PipeWire node the portal gave us and prints whatever
//! format gets negotiated, then dumps info about the first few real frames.
//! No dmabuf/GPU import yet — this just proves frames flow at all.
//!
//! Run with `cargo run -p nitwit-daemon --example pipewire_test`.
//! **Shows the screen-picker dialog — pick a screen and confirm.**

use pipewire as pw;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::format_utils;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::{object, property, Pod};
use spa::utils::{Fraction, Rectangle};

struct UserData {
    format: VideoInfoRaw,
    frames_seen: u32,
    mainloop: pw::main_loop::MainLoopWeak,
}

fn main() -> anyhow::Result<()> {
    let session = nitwit_daemon::portal::start_session()?;
    println!(
        "portal session ready: node_id={}, fd={:?}",
        session.node_id, session.pipewire_fd
    );

    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(session.pipewire_fd, None)?;

    let user_data = UserData {
        format: Default::default(),
        frames_seen: 0,
        mainloop: mainloop.downgrade(),
    };

    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream = pw::stream::StreamBox::new(&core, "nitwit-screen-capture", props)?;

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
                println!("negotiated a non-raw-video format, unexpected: {media_type:?}/{media_subtype:?}");
                return;
            }
            if user_data.format.parse(param).is_ok() {
                println!(
                    "negotiated format: {:?} {}x{} @ {}/{} modifier={:#x}",
                    user_data.format.format(),
                    user_data.format.size().width,
                    user_data.format.size().height,
                    user_data.format.framerate().num,
                    user_data.format.framerate().denom,
                    user_data.format.modifier(),
                );
            }
        })
        .process(|stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                println!("out of buffers");
                return;
            };
            let datas = buffer.datas_mut();
            if let Some(data) = datas.first() {
                let size = data.chunk().size();
                let has_fd = data.as_raw().type_ == spa::sys::SPA_DATA_DmaBuf;
                println!(
                    "frame {}: {} bytes, chunk type {:?}, is_dmabuf={}",
                    user_data.frames_seen,
                    size,
                    data.as_raw().type_,
                    has_fd,
                );
            }
            user_data.frames_seen += 1;
            if user_data.frames_seen >= 5 {
                if let Some(ml) = user_data.mainloop.upgrade() {
                    println!("got 5 frames, quitting");
                    ml.quit();
                }
            }
        })
        .register()?;

    // Offer: raw video, a handful of common packed-32bpp formats, any size,
    // any framerate — let the compositor's actual output dictate specifics.
    let obj = object!(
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
            Rectangle { width: 1920, height: 1080 },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 8192, height: 8192 }
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 1000, denom: 1 }
        ),
    );
    let bytes = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )?
    .0
    .into_inner();
    let mut params = [Pod::from_bytes(&bytes).unwrap()];

    stream.connect(
        spa::utils::Direction::Input,
        Some(session.node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    mainloop.run();
    Ok(())
}
