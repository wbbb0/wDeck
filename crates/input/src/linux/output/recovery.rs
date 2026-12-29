//! Keep one authenticated, release-only connection to the same server.
//! Destruction of our unshared lifetime window is the ordering barrier:
//! the retired client can no longer inject a queued press after cleanup.
use super::*;
use deadline::{Connector, Socket, Timer};
use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};

pub(super) fn down(c: &RustConnection, root: u32, kind: u8, code: u8) -> Result<bool, OutputLoss> {
    if kind == xproto::KEY_PRESS_EVENT {
        let keys = c
            .query_keymap()
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .keys;
        return Ok(keys[usize::from(code / 8)] & (1 << (code % 8)) != 0);
    }
    if code <= 5 {
        let mask = c
            .query_pointer(root)
            .map_err(xerror)?
            .reply()
            .map_err(xerror)?
            .mask;
        return Ok(u16::from(mask) & (1 << (7 + code)) != 0);
    }
    // The core mask has no bits for horizontal scroll or side buttons.
    use x11rb::protocol::xinput::ConnectionExt as _;
    c.xinput_xi_query_version(2, 0)
        .map_err(xerror)?
        .reply()
        .map_err(xerror)?;
    let device = c
        .xinput_xi_get_client_pointer(0)
        .map_err(xerror)?
        .reply()
        .map_err(xerror)?
        .deviceid;
    let pointer = c
        .xinput_xi_query_pointer(root, device)
        .map_err(xerror)?
        .reply()
        .map_err(xerror)?;
    let mask = pointer.buttons.first().ok_or("missing XI2 button state")?;
    Ok(mask & (1 << code) != 0)
}

pub(super) struct Rescue {
    connection: RustConnection,
    socket: Socket,
    marker: u32,
    root: u32,
}

fn peer(socket: &Socket) -> Result<(i32, u32), OutputLoss> {
    let mut creds = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: socket is live; getsockopt receives the full ucred buffer.
    let ok = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            creds.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if ok != 0 || len as usize != std::mem::size_of::<libc::ucred>() {
        return Err("cannot verify local Xwayland peer".into());
    }
    let creds = unsafe { creds.assume_init() };
    if creds.pid <= 0 {
        return Err("missing local Xwayland peer".into());
    }
    Ok((creds.pid, creds.uid))
}

impl Rescue {
    pub(super) fn new(
        x: &X11,
        connector: &mut Connector,
        timer: &Timer,
        display: &str,
        end: Instant,
    ) -> Result<Self, OutputLoss> {
        let server = peer(&x.socket)?;
        let guard = timer.arm(&x.socket, end)?;
        let marker = guard.finish((|| {
            let marker = x.connection.generate_id().map_err(xerror)?;
            x.connection
                .create_window(
                    0,
                    marker,
                    x.root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_ONLY,
                    0,
                    &CreateWindowAux::default(),
                )
                .map_err(xerror)?
                .check()
                .map_err(xerror)?;
            Ok(marker)
        })())?;
        connector.connect(timer, display, end, |connection, screen, socket| {
            if peer(&socket)? != server
                || connection.setup().roots.get(screen).map(|r| r.root) != Some(x.root)
            {
                return Err("Xwayland peer changed before injection".into());
            }
            connection
                .xtest_get_version(2, 2)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?;
            connection
                .change_window_attributes(
                    marker,
                    &xproto::ChangeWindowAttributesAux::new()
                        .event_mask(xproto::EventMask::STRUCTURE_NOTIFY),
                )
                .map_err(xerror)?
                .check()
                .map_err(xerror)?;
            Ok(Self {
                connection,
                socket,
                marker,
                root: x.root,
            })
        })
    }

    pub(super) fn release(
        &self,
        timer: &Timer,
        end: Instant,
        held: &mut BTreeSet<(u8, u8)>,
        unconfirmed: Option<(u8, u8)>,
        authorized: &mut impl FnMut() -> bool,
    ) -> Result<(), OutputLoss> {
        let guard = timer.arm(&self.socket, end)?;
        guard.finish((|| {
            loop {
                match self.connection.wait_for_event().map_err(xerror)? {
                    Event::DestroyNotify(e)
                        if e.window == self.marker
                            && e.response_type == xproto::DESTROY_NOTIFY_EVENT =>
                    {
                        break
                    }
                    _ => continue,
                }
            }
            // A timed-out release may already have taken effect. Check
            // before emitting anything, under one short release-only grab.
            self.connection
                .grab_server()
                .map_err(xerror)?
                .check()
                .map_err(xerror)?;
            // A first press might never have reached X, or our release
            // might already have run. Neither permits us to claim another
            // client's new press based solely on a global down bit.
            if let Some((kind, code)) = unconfirmed {
                if !down(&self.connection, self.root, kind, code)? {
                    held.remove(&(kind, code));
                }
            }
            while let Some(&(kind, code)) = held.iter().rfind(|&&key| Some(key) != unconfirmed) {
                if down(&self.connection, self.root, kind, code)? {
                    if !authorized() {
                        return Err(OutputLoss::SeatUnavailable);
                    }
                    release_one(&self.connection, kind, code)?;
                }
                held.remove(&(kind, code));
            }
            #[cfg(test)]
            super::fault_tests::pause(&self.connection, super::fault_tests::At::RescueUngrab);
            self.connection
                .ungrab_server()
                .map_err(xerror)?
                .check()
                .map_err(xerror)
        })())
    }
}

pub(super) fn release(
    x: &mut X11,
    authorized: &mut impl FnMut() -> bool,
) -> Result<(), OutputLoss> {
    while let Some(&(kind, code)) = x.held.last() {
        if !authorized() {
            return Err(OutputLoss::SeatUnavailable);
        }
        x.unconfirmed = Some((kind, code));
        release_one(&x.connection, kind, code)?;
        x.unconfirmed = None;
        x.held.remove(&(kind, code));
    }
    Ok(())
}

fn release_one(c: &RustConnection, kind: u8, code: u8) -> Result<(), OutputLoss> {
    let cookie = c
        .xtest_fake_input(kind + 1, code, 0, 0, 0, 0, 0)
        .map_err(xerror)?;
    #[cfg(test)]
    super::fault_tests::pause(c, super::fault_tests::At::Fence);
    cookie.check().map_err(xerror)
}
