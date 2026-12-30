//! Read a single named client pixmap. Never redirect windows or read the root.
use super::Display;
use std::{
    os::fd::{AsFd, AsRawFd},
    sync::mpsc,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_millis(180);

// X11 reply cookies can wait indefinitely. Hold a duplicate descriptor so a
// timeout can only interrupt this request, even if the fd number is reused.
fn watchdog(fd: impl AsFd, remaining: Duration) -> Option<mpsc::Sender<()>> {
    let socket = fd.as_fd().try_clone_to_owned().ok()?;
    let (done, wait) = mpsc::channel();
    std::thread::Builder::new()
        .name("preview-deadline".into())
        .spawn(move || {
            if matches!(
                wait.recv_timeout(remaining),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                // SAFETY: owned duplicate of the private X socket, held until shutdown completes.
                unsafe {
                    libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR);
                }
            }
        })
        .ok()?;
    Some(done)
}

use x11rb::{
    connection::Connection,
    protocol::{
        composite::ConnectionExt as _,
        render::{self, ConnectionExt as _},
        xproto::{ConnectionExt as _, ImageFormat, ImageOrder},
    },
    reexports::x11rb_protocol::{parse_display::parse_display, xauth::get_auth},
    rust_connection::{DefaultStream, RustConnection},
};

use crate::PreviewPixels;

fn handshake(
    stream: DefaultStream,
    screen: usize,
    auth: (Vec<u8>, Vec<u8>),
    started: Instant,
) -> Option<(RustConnection, mpsc::Sender<()>)> {
    let guard = watchdog(&stream, TIMEOUT.checked_sub(started.elapsed())?)?;
    let connection =
        RustConnection::connect_to_stream_with_auth_info(stream, screen, auth.0, auth.1).ok()?;
    Some((connection, guard))
}

fn fit(width: u16, height: u16) -> Option<(u16, u16)> {
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
        return None;
    }
    let scale = (640.0 / width as f64).min(480.0 / height as f64).min(1.0);
    Some((
        (width as f64 * scale).round().max(1.) as u16,
        (height as f64 * scale).round().max(1.) as u16,
    ))
}

fn private_display(name: Option<&str>, started: Instant) -> Option<(Display, mpsc::Sender<()>)> {
    let display = parse_display(name).ok()?;
    // Use the same transport and authority lookup as RustConnection::connect,
    // retaining the socket before the server's setup reply can block.
    let (stream, (family, address)) = display
        .connect_instruction()
        .take_while(|_| started.elapsed() < TIMEOUT)
        .find_map(|address| DefaultStream::connect(&address).ok())?;
    let auth = get_auth(family, &address, display.display)
        .ok()
        .flatten()
        .unwrap_or_default();
    let index = display.screen.into();
    let (connection, guard) = handshake(stream, index, auth, started)?;
    Some((Display::from_connection(connection, index).ok()?, guard))
}

/// Read-only check on the capture worker. Focus properties alone cannot
/// distinguish two processes reusing the same XID or application ID.
pub fn screenshot_matches(
    display: Option<&str>,
    window: u32,
    app_id: u32,
    pid: u32,
    start_time: u64,
) -> bool {
    let started = Instant::now();
    let Some((d, _guard)) = private_display(display, started) else {
        return false;
    };
    let info = d.attributes(window).and_then(|a| d.window_info(window, a));
    info.is_ok_and(|w| {
        w.pid_verified
            && w.mapped
            && !w.overlay
            && !w.override_redirect
            && !w.dialog()
            && w.pid == pid
            && w.start_time == Some(start_time)
            && w.app_id == app_id
            && app_id != 0
    }) && d.focus_signature().is_ok_and(|focus| {
        focus.base == Some(window) && focus.keyboard == Some(window) && focus.app_id == Some(app_id)
    }) && started.elapsed() < TIMEOUT
}

/// Called off the UI thread. A private connection owns and releases all server
/// resources even on partial failure. Unsupported formats fall back to artwork.
pub fn capture_preview(
    window: u32,
    pid: u32,
    start_time: u64,
    allow_implicit_normal: bool,
    authorize: Option<impl FnOnce() -> bool>,
) -> Option<PreviewPixels> {
    let started = Instant::now();
    let (d, _guard) = private_display(None, started)?;
    let c = &d.connection;
    if window == d.root || c.setup().image_byte_order != ImageOrder::LSB_FIRST {
        return None;
    }
    let verify = || {
        let attrs = d.attributes(window).ok()?;
        let visual = attrs.visual;
        let info = d.window_info(window, attrs).ok()?;
        (info.previewable_with_implicit(allow_implicit_normal)
            && info.pid == pid
            && info.start_time == Some(start_time)
            && d.focus_signature().ok()?.base == Some(window))
        .then_some(visual)
    };
    let visual = verify()?;
    c.composite_query_version(0, 4).ok()?.reply().ok()?;
    c.render_query_version(0, 11).ok()?.reply().ok()?;
    let formats = c.render_query_pict_formats().ok()?.reply().ok()?;
    let format = formats
        .screens
        .iter()
        .flat_map(|s| &s.depths)
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual == visual)?
        .format;
    let f = formats.formats.iter().find(|f| f.id == format)?;
    let ch = f.direct;
    if !matches!(f.depth, 24 | 32)
        || f.type_ != render::PictType::DIRECT
        || (ch.red_shift, ch.green_shift, ch.blue_shift) != (16, 8, 0)
        || (ch.red_mask, ch.green_mask, ch.blue_mask) != (255, 255, 255)
        || !c
            .setup()
            .pixmap_formats
            .iter()
            .any(|p| p.depth == f.depth && p.bits_per_pixel == 32)
    {
        return None;
    }
    let raw = c.generate_id().ok()?;
    c.composite_name_window_pixmap(window, raw)
        .ok()?
        .check()
        .ok()?;
    let geo = c.get_geometry(raw).ok()?.reply().ok()?;
    let (w, h) = fit(geo.width, geo.height)?;
    let dest = c.generate_id().ok()?;
    let src = c.generate_id().ok()?;
    let out = c.generate_id().ok()?;
    let aux = render::CreatePictureAux::default();
    let pix = c.create_pixmap(f.depth, dest, d.root, w, h).ok()?;
    let from = c.render_create_picture(src, raw, format, &aux).ok()?;
    let to = c.render_create_picture(out, dest, format, &aux).ok()?;
    let transform = c
        .render_set_picture_transform(
            src,
            render::Transform {
                matrix11: (geo.width as i32 * 65536) / w as i32,
                matrix22: (geo.height as i32 * 65536) / h as i32,
                matrix33: 65536,
                ..Default::default()
            },
        )
        .ok()?;
    let filter = c.render_set_picture_filter(src, b"bilinear", &[]).ok()?;
    let draw = c
        .render_composite(render::PictOp::SRC, src, 0u32, out, 0, 0, 0, 0, 0, 0, w, h)
        .ok()?;
    // The named source can change with every swap. Fence the scaled copy
    // before asking the owner to confirm continuity of the public frame.
    // The watchdog also bounds the lifetime of an unapproved server pixmap.
    let mut requests = Some([pix, from, to, transform, filter, draw]);
    if let Some(authorize) = authorize {
        // This identity query is also a round trip after the draw, so
        // checking the batched request cookies below needs no extra trips.
        if verify()? != visual {
            return None;
        }
        for request in requests.take()? {
            request.check().ok()?;
        }
        if !authorize() || started.elapsed() >= TIMEOUT {
            return None;
        }
    }
    let reply = c
        .get_image(ImageFormat::Z_PIXMAP, dest, 0, 0, w, h, u32::MAX)
        .ok()?
        .reply()
        .ok()?;
    for request in requests.into_iter().flatten() {
        request.check().ok()?;
    }
    if verify()? != visual || reply.data.len() != usize::from(w) * usize::from(h) * 4 {
        return None;
    }
    let mut rgba = reply.data;
    for p in rgba.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        p[3] = 255;
    }
    (started.elapsed() < TIMEOUT).then_some(PreviewPixels {
        width: w.into(),
        height: h.into(),
        rgba,
    })
}

#[test]
fn preview_is_bounded_without_upscaling_or_stretching() {
    assert_eq!(fit(1920, 1080), Some((640, 360)));
    assert_eq!(fit(960, 1280), Some((360, 480)));
    assert_eq!(fit(300, 300), Some((300, 300)));
    assert_eq!(fit(0, 720), None);
    assert_eq!(fit(u16::MAX, 1), None);
}

#[test]
fn stalled_preview_releases_its_private_connection() {
    use std::{io::Read, os::unix::net::UnixStream};
    let (mut reader, _unused) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let _guard = watchdog(&reader, Duration::from_millis(10)).unwrap();
    assert_eq!(reader.read(&mut [0u8]).unwrap(), 0);
}

#[test]
fn stalled_x11_setup_is_covered_by_the_capture_deadline() {
    use std::{io::Read, os::unix::net::UnixStream};

    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let (done, wait) = mpsc::channel::<()>();
    let peer = std::thread::spawn(move || {
        let mut header = [0; 12];
        server.read_exact(&mut header).unwrap();
        // Withhold the setup reply. Close eventually if the deadline regresses.
        let _ = wait.recv_timeout(Duration::from_secs(3));
    });
    let (stream, _) = DefaultStream::from_unix_stream(client).unwrap();
    let started = Instant::now();
    let result = handshake(stream, 0, (vec![], vec![]), started);
    let elapsed = started.elapsed();
    drop(done);
    peer.join().unwrap();
    assert!(result.is_none());
    assert!(elapsed < Duration::from_secs(2), "setup took {elapsed:?}");
}
