//! Supply real directory identities to the offline installer acceptance test.
use anyhow::{Context, Result};
use std::path::Path;

#[test]
#[ignore = "requires an isolated installation from tests/updates/test_real_release.py"]
fn print_rollback_origin() -> Result<()> {
    let root = std::env::var_os("WDECK_ROLLBACK_ROOT").context("missing fixture root")?;
    let origin = wdeck_storage::RootIdentity::capture(Path::new(&root))?;
    println!("WDECK_ROLLBACK_ORIGIN={}", serde_json::to_string(&origin)?);
    Ok(())
}
