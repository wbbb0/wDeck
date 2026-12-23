#!/usr/bin/bash
# Sourced by the pinned supervisor. InputPlumber remains the sole owner of the
# hidden physical controllers. Never write to /etc or a persisted user profile.
wdeck_prepare() {
    /usr/bin/timeout 18s /usr/bin/python3 -I -B "$WDECK_RELEASE_DIR/platform/armada/controller.py" prepare
}
wdeck_watch() {
    exec /usr/bin/python3 -I -B "$WDECK_RELEASE_DIR/platform/armada/controller.py" watch "$1"
}
wdeck_restore() {
    /usr/bin/timeout 18s /usr/bin/python3 -I -B "$WDECK_RELEASE_DIR/platform/armada/controller.py" restore
}
