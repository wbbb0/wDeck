#!/usr/bin/env bash
# Build a disposable harness and route synthetic bottom actions into two Xvfb displays.
set -euo pipefail
case "${1:-}" in
  --main)
    export WD_FIXTURE_MAIN_DISPLAY="$DISPLAY" WD_FIXTURE_MAIN_AUTH="$XAUTHORITY"
    exec xvfb-run -a -n 120 -s '-screen 0 960x540x24 -nolisten tcp' bash "$0" --bottom
    ;;
  --bottom)
    export WD_FIXTURE_BOTTOM_DISPLAY="$DISPLAY"
    auth="$WD_FIXTURE_RUN_DIR/authority"
    touch "$auth"
    chmod 600 "$auth"
    xauth -f "$auth" merge "$WD_FIXTURE_MAIN_AUTH" "$XAUTHORITY"
    export XAUTHORITY="$auth" DISPLAY="$WD_FIXTURE_MAIN_DISPLAY"
    cargo_bin="$(command -v cargo || printf '%s' "$HOME/.cargo/bin/cargo")"
    "$cargo_bin" run --quiet --manifest-path "$WD_FIXTURE_RUN_DIR/harness/Cargo.toml"
    ;;
  *)
    repo="$(cd "$(dirname "$0")/../.." && pwd -P)"
    scratch_base="$(printenv TMPDIR || printf /tmp)"
    export WD_FIXTURE_X11_PY="$repo/tools/fixtures/x11_window.py"
    export WD_FIXTURE_RUN_DIR="$(mktemp -d "$scratch_base/wdeck-headless-XXXXXX")"
    export WD_FIXTURE_REPO="$repo"
    mkdir -p "$WD_FIXTURE_RUN_DIR/harness/src"
    cp "$repo/tests/fixtures/headless.rs" "$WD_FIXTURE_RUN_DIR/harness/src/main.rs"
    python3 -B - <<'PY'
import json
import os
from pathlib import Path

repo = Path(os.environ["WD_FIXTURE_REPO"])
directory = Path(os.environ["WD_FIXTURE_RUN_DIR"]) / "harness"
dependencies = "\n".join(f"wdeck-{part} = {{ path = {json.dumps(str(repo / 'crates' / part))} }}"
                          for part in ["launcher", "platform", "input"])
(directory / "Cargo.toml").write_text(f'''[package]
name = "wdeck-headless-fixture"
version = "0.0.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
anyhow = "1"
serde_json = "1"
sha2 = "0.10"
uuid = {{ version = "1", features = ["v4"] }}
{dependencies}
''')
PY
    printf 'Synthetic fixture work directory: %s\n' "$WD_FIXTURE_RUN_DIR"
    xvfb-run -a -s '-screen 0 960x540x24 -nolisten tcp' bash "$repo/tests/fixtures/run-headless.sh" --main
    if [[ -v WD_FIXTURE_REPORT_DIR ]]; then
        test -d "$WD_FIXTURE_REPORT_DIR"
        (set -o noclobber; cat "$WD_FIXTURE_RUN_DIR/headless-result.json" > "$WD_FIXTURE_REPORT_DIR/headless-result.json")
    fi
    printf 'JSON result: %s/headless-result.json\n' "$WD_FIXTURE_RUN_DIR"
    ;;
esac
