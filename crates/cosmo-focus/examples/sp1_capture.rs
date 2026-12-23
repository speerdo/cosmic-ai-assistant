//! SP-1 probe: capture one window straight from the compositor
//! (`ext_image_copy_capture` with a foreign-toplevel source): no portal, no
//! raise, and nothing else on the desktop in the picture.
//!
//! `cargo run -p cosmo-focus --example sp1_capture -- <app_id> <out.ppm>`
//!
//! It only captures a window whose title starts with `cosmo-sp1`, so it
//! can't be pointed at the user's own windows by mistake. This path skips
//! the desktop's screenshot consent prompt: see
//! `docs/sp1-observation-findings.md` before reusing it.

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1 as Handle},
    ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1 as List},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as SourceManager,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1 as Frame},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1 as CopyManager, Options},
    ext_image_copy_capture_session_v1::{self as session, ExtImageCopyCaptureSessionV1 as Session},
};

const TITLE_MARKER: &str = "cosmo-sp1";

#[derive(Default)]
struct State {
    windows: Vec<(Handle, String, String)>,
    size: (u32, u32),
    formats: Vec<wl_shm::Format>,
    constraints_done: bool,
    outcome: Option<Result<(), String>>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<List, ()> for State {
    fn event(
        state: &mut Self,
        _: &List,
        event: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let list::Event::Toplevel { toplevel } = event {
            state.windows.push((toplevel, String::new(), String::new()));
        }
    }
    event_created_child!(State, List, [list::EVT_TOPLEVEL_OPCODE => (Handle, ())]);
}

impl Dispatch<Handle, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &Handle,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(window) = state.windows.iter_mut().find(|w| w.0.id() == proxy.id()) else {
            return;
        };
        match event {
            handle::Event::AppId { app_id } => window.1 = app_id,
            handle::Event::Title { title } => window.2 = title,
            _ => {}
        }
    }
}

impl Dispatch<Session, ()> for State {
    fn event(
        state: &mut Self,
        _: &Session,
        event: session::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            session::Event::BufferSize { width, height } => state.size = (width, height),
            session::Event::ShmFormat {
                format: WEnum::Value(format),
            } => state.formats.push(format),
            session::Event::Done => state.constraints_done = true,
            session::Event::Stopped => state.outcome = Some(Err("session stopped".into())),
            _ => {}
        }
    }
}

impl Dispatch<Frame, ()> for State {
    fn event(
        state: &mut Self,
        _: &Frame,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Ready => state.outcome = Some(Ok(())),
            frame::Event::Failed { reason } => {
                state.outcome = Some(Err(format!("capture failed: {reason:?}")));
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: SourceManager);
delegate_noop!(State: Source);
delegate_noop!(State: CopyManager);

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: sp1_capture <app_id> <out.ppm>";
    let app_id = args.next().context(usage)?;
    let out = args.next().context(usage)?;

    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
    let _list: List = globals.bind(&qh, 1..=1, ())?;
    let sources: SourceManager = globals.bind(&qh, 1..=1, ())?;
    let copies: CopyManager = globals.bind(&qh, 1..=1, ())?;
    let mut state = State::default();
    // One round trip for the handles, one for their titles and app ids.
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let matching: Vec<Handle> = state
        .windows
        .iter()
        .filter(|(_, id, title)| *id == app_id && title.starts_with(TITLE_MARKER))
        .map(|(handle, ..)| handle.clone())
        .collect();
    let [window] = matching.as_slice() else {
        bail!(
            "need exactly one {app_id} window titled {TITLE_MARKER}..., found {}",
            matching.len()
        );
    };

    let start = Instant::now();
    let source = sources.create_source(window, &qh, ());
    let session = copies.create_session(&source, Options::empty(), &qh, ());
    while !state.constraints_done && state.outcome.is_none() {
        queue.blocking_dispatch(&mut state)?;
    }
    if let Some(Err(error)) = state.outcome.take() {
        bail!(error);
    }
    let (width, height) = state.size;
    let format = [
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xbgr8888,
        wl_shm::Format::Abgr8888,
    ]
    .into_iter()
    .find(|f| state.formats.contains(f))
    .with_context(|| format!("no 8-bit format among {:?}", state.formats))?;

    let stride = width * 4;
    let bytes = stride * height;
    let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR")?;
    let path = std::path::Path::new(&dir).join(format!("cosmo-sp1-{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    file.set_len(u64::from(bytes))?;
    let pool = shm.create_pool(file.as_fd(), i32::try_from(bytes)?, &qh, ());
    let buffer = pool.create_buffer(
        0,
        i32::try_from(width)?,
        i32::try_from(height)?,
        i32::try_from(stride)?,
        format,
        &qh,
        (),
    );
    let frame = session.create_frame(&qh, ());
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, i32::try_from(width)?, i32::try_from(height)?);
    frame.capture();
    let outcome = loop {
        if let Some(outcome) = state.outcome.take() {
            break outcome;
        }
        queue.blocking_dispatch(&mut state)?;
    };
    if let Err(error) = outcome {
        bail!(error);
    }
    let took = start.elapsed();

    let mut pixels = Vec::with_capacity(bytes as usize);
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut pixels)?;
    // Little-endian: Xrgb/Argb are B,G,R,_ in memory; Xbgr/Abgr are R,G,B,_.
    let bgr = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    for pixel in pixels.chunks_exact(4) {
        ppm.extend(if bgr {
            [pixel[2], pixel[1], pixel[0]]
        } else {
            [pixel[0], pixel[1], pixel[2]]
        });
    }
    std::fs::File::create(&out)?.write_all(&ppm)?;
    println!("{width}x{height} {format:?}, captured in {took:?}");
    Ok(())
}
