//! Native X11 menus can take the keyboard without becoming the Gamescope base.
//! Inspect the live clients on the caller's connection, including inside XTest's
//! server grab. Never consult the session thread from the grabbed connection.
use super::*;

/// Atoms for checking popup ownership on an independent X11 connection.
pub struct MenuScope(Atoms);

impl MenuScope {
    pub fn new(connection: &RustConnection) -> Result<Self, String> {
        Ok(Self(
            Atoms::new(connection)
                .map_err(xerror)?
                .reply()
                .map_err(xerror)?,
        ))
    }

    pub fn contains(&self, connection: &RustConnection, base: Window, candidate: Window) -> bool {
        verified(connection, &self.0, base, candidate)
    }
}

pub(super) fn local_pid(connection: &RustConnection, window: Window) -> Option<u32> {
    res::query_client_ids(
        connection,
        &[res::ClientIdSpec {
            client: window,
            mask: res::ClientIdMask::LOCAL_CLIENT_PID,
        }],
    )
    .ok()
    .and_then(|cookie| cookie.reply().ok())
    .and_then(|reply| {
        reply.ids.into_iter().find_map(|id| {
            id.value
                .first()
                .copied()
                .filter(|&pid| pid != 0 && pid != u32::MAX)
        })
    })
}

pub(super) fn verified(
    connection: &RustConnection,
    a: &Atoms,
    base: Window,
    candidate: Window,
) -> bool {
    if base <= 1 || candidate <= 1 || base == candidate {
        return false;
    }
    let attrs = connection.get_window_attributes(candidate);
    let queries = [
        (candidate, a._NET_WM_WINDOW_TYPE),
        (candidate, a._NET_WM_STATE),
        (candidate, a.WM_TRANSIENT_FOR),
        (candidate, a._NET_WM_PID),
        (base, a._NET_WM_PID),
        (candidate, a.STEAM_GAME),
        (base, a.STEAM_GAME),
        (candidate, a.STEAM_OVERLAY),
        (candidate, a.GAMESCOPE_EXTERNAL_OVERLAY),
    ]
    .map(|(window, atom)| connection.get_property(false, window, atom, AtomEnum::ANY, 0, 128));
    let Some(attrs) = attrs.ok().and_then(|c| c.reply().ok()) else {
        return false;
    };
    if attrs.class != WindowClass::INPUT_OUTPUT
        || attrs.map_state != MapState::VIEWABLE
        || !attrs.override_redirect
    {
        return false;
    }
    let [Some(kind), Some(state), Some(parent), Some(pid), Some(owner), Some(app), Some(main), Some(overlay), Some(external)] =
        queries.map(|q| q.ok()?.reply().ok().filter(|v| v.bytes_after == 0))
    else {
        return false;
    };
    let word = |v| Display::read_word(v).unwrap_or(0);
    let app = word(app);
    if Display::classify(a, kind) != WindowKind::Menu
        || state
            .value32()
            .is_some_and(|mut s| s.any(|v| v == a._NET_WM_STATE_MODAL))
        || ![0, base].contains(&word(parent))
        || word(overlay) != 0
        || word(external) != 0
        || app == 0
        || app != word(main)
    {
        return false;
    }
    // Both live connections must attest to the same local process. Client
    // hints alone (including a matching app ID) cannot authorize injection.
    let Some(local) = local_pid(connection, base) else {
        return false;
    };
    local_pid(connection, candidate) == Some(local)
        && [word(owner), word(pid)]
            .into_iter()
            .all(|hint| hint == 0 || hint == local)
}
