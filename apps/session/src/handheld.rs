use std::fs;
use wdeck_protocol::DeviceKind;

// Match the same model / board pair as the Armada session launcher. Unknown
// machines still get the common controls, never synthetic paddle inputs.
pub(super) fn detect() -> DeviceKind {
    let tree = std::path::Path::new("/sys/firmware/devicetree/base");
    identify(
        &fs::read(tree.join("model")).unwrap_or_default(),
        &fs::read(tree.join("compatible")).unwrap_or_default(),
    )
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
