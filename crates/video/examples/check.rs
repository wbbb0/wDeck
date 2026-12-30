//! Exercise the same descriptor-only decode path on a disposable clip.
use anyhow::{ensure, Result};
use std::{fs::File, time::Instant};
fn main() -> Result<()> {
    let f = File::open(std::env::args_os().nth(1).expect("local fixture"))?;
    let info = wdeck_video::probe(&f, &|| false)?;
    println!("{info:?}");
    let mut count = 0;
    wdeck_video::decode(&f, info, 0, false, true, &|| false, |frame, _| {
        assert!(frame.rgb.iter().any(|&x| x > 0));
        count += 1;
    })?;
    ensure!(count == 1, "cover");
    let start = Instant::now();
    let seek = info.duration_ms.saturating_sub(2200);
    wdeck_video::decode(&f, info, seek, true, false, &|| false, |_, _| count += 1)?;
    println!(
        "frames={} elapsed_ms={}",
        count - 1,
        start.elapsed().as_millis()
    );
    ensure!(count > 2);
    Ok(())
}
