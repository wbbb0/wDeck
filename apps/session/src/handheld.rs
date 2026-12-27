use anyhow::{ensure, Context, Result};
use std::{collections::BTreeMap, fs, path::Path};
use wdeck_input::{Button, DeviceSelector};
use wdeck_protocol::DeviceKind;

/// Never infer a managed session from a platform selector. Check the pinned
/// child and the launching seat before creating data or touching any devices.
pub(super) fn verify_login() -> Result<()> {
    use std::process::{Command, Stdio};

    ensure!(
        wdeck_launcher::gamescope_x86() && std::env::args_os().len() == 1,
        "请通过 wDeck 登录入口启动"
    );
    let exe = std::env::current_exe()?;
    let release = exe
        .parent()
        .and_then(Path::parent)
        .context("missing release")?;
    ensure!(
        exe == release.join("bin/wdeck-session")
            && std::env::var_os("WDECK_RELEASE_DIR").as_deref() == Some(release.as_os_str()),
        "会话版本与启动入口不一致"
    );
    let helper = release.join("platform/armada/linux-entry.py");
    ensure!(helper.canonicalize()? == helper, "登录验证路径已变化");
    let approved = Command::new("/usr/bin/timeout")
        .args(["-k", "1", "5", "/usr/bin/python3", "-I", "-B"])
        .arg(helper)
        .arg("--verify-core")
        .stdin(Stdio::null())
        .status()?;
    ensure!(approved.success(), "未能确认本次图形登录");
    wdeck_launcher::verify_login_steam_stopped()?;
    ally_model(Path::new("/sys/class/dmi/id"))?;
    Ok(())
}

// Match the same model / board pair as the Armada session launcher. Unknown
// machines still get the common controls, never synthetic paddle inputs.
pub(super) fn detect() -> Result<(DeviceKind, String)> {
    if wdeck_launcher::gamescope_x86() {
        let model = ally_model(Path::new("/sys/class/dmi/id"))?;
        return Ok((DeviceKind::Ally, model.name));
    }
    let tree = std::path::Path::new("/sys/firmware/devicetree/base");
    let kind = identify(
        &fs::read(tree.join("model")).unwrap_or_default(),
        &fs::read(tree.join("compatible")).unwrap_or_default(),
    );
    let name = match kind {
        DeviceKind::PocketDs => "Pocket DS",
        DeviceKind::Odin3 => "Odin 3",
        _ => "",
    };
    Ok((kind, name.into()))
}

#[derive(serde::Deserialize)]
struct AllyTable {
    version: u8,
    system_vendor: String,
    models: Vec<Model>,
    buttons: BTreeMap<Button, u16>,
}
#[derive(serde::Deserialize)]
struct Model {
    board: String,
    name: String,
}

fn table() -> Result<AllyTable> {
    let table: AllyTable =
        serde_json::from_str(include_str!("../../../platform/armada/ally.json"))?;
    ensure!(table.version == 1, "unsupported Ally hardware table");
    Ok(table)
}

fn ally_model(root: &Path) -> Result<Model> {
    let table = table()?;
    let vendor = fs::read_to_string(root.join("sys_vendor"))?;
    let board = fs::read_to_string(root.join("board_name"))?;
    ensure!(
        vendor.trim_end_matches(['\r', '\n']) == table.system_vendor,
        "unexpected Ally manufacturer"
    );
    table
        .models
        .into_iter()
        .find(|m| m.board == board.trim_end_matches(['\r', '\n']))
        .context("unrecognized Ally board")
}

pub(super) fn ally_controls(devices: &mut [DeviceSelector]) -> Result<()> {
    ensure!(
        devices.len() == 2
            && devices[0].path.as_deref() == Some("inputplumber:xb360")
            && devices[1].path.as_deref() == Some("inputplumber:keyboard"),
        "unexpected Ally controller selectors"
    );
    let keys = table()?.buttons;
    // Do not inherit the ARM-only auxiliary keys or accept a keyboard that
    // advertises gamepad codes. Both halves belong to the same controller.
    devices[1].buttons = Button::ALL
        .iter()
        .map(|button| (*button, keys.get(button).copied()))
        .collect();
    Ok(())
}

fn identify(model: &[u8], compatible: &[u8]) -> DeviceKind {
    let board = compatible.split(|&b| b == 0).next().unwrap_or_default();
    match (model.strip_suffix(&[0]).unwrap_or(model), board) {
        (b"AYANEO Pocket DS", b"ayaneo,pocketds") => DeviceKind::PocketDs,
        (b"AYN Odin 3", b"ayn,odin3") => DeviceKind::Odin3,
        _ => DeviceKind::Generic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_only_paired_vendor_and_board_and_issued_buttons() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("sys_vendor"), "ASUSTeK COMPUTER INC.\n")?;
        for board in ["RC71L", "RC72LA", "RC73XA", "RC73YA"] {
            fs::write(root.path().join("board_name"), format!("{board}\n"))?;
            assert_eq!(ally_model(root.path())?.board, board);
        }
        fs::write(root.path().join("sys_vendor"), "ASUSTeK\n")?;
        assert!(ally_model(root.path()).is_err());
        fs::write(root.path().join("sys_vendor"), "ASUSTeK COMPUTER INC.\n")?;
        fs::write(root.path().join("board_name"), "RC73\n")?;
        assert!(ally_model(root.path()).is_err());
        let mut devices: Vec<DeviceSelector> =
            serde_json::from_str(include_str!("../../../platform/armada/devices.json"))?;
        ally_controls(&mut devices)?;
        assert_eq!(devices[1].buttons[&Button::BackRight], Some(186));
        assert_eq!(devices[1].buttons[&Button::Home], Some(183));
        assert_eq!(devices[1].buttons[&Button::Share], None);
        assert!(ally_controls(&mut devices[..1]).is_err());
        Ok(())
    }
    #[test]
    fn exact_pairs_only() {
        assert_eq!(
            identify(b"AYANEO Pocket DS\0", b"ayaneo,pocketds\0other"),
            DeviceKind::PocketDs
        );
        assert_eq!(identify(b"AYN Odin 3", b"ayn,odin3"), DeviceKind::Odin3);
        assert_eq!(
            identify(b"AYN Odin 3", b"ayaneo,pocketds"),
            DeviceKind::Generic
        );
        assert_eq!(identify(b"", b""), DeviceKind::Generic);
    }
}
