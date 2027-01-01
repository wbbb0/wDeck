//! Demonstrates replayable direct links only. Run in an otherwise empty,
//! private directory with exclusive access to the two example files.
use http_download_engine::{download, Cancellation, Checkpoint, Replay, Request};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

fn save(checkpoint: &Checkpoint) -> io::Result<()> {
    let mut tmp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open("progress.next")?;
    tmp.write_all(&checkpoint.encode())?;
    tmp.sync_all()?;
    fs::rename("progress.next", "progress.bin")?;
    File::open(".")?.sync_all()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut url = String::new();
    io::stdin().read_line(&mut url)?;
    let mut req = Request::new(url.trim());
    req.replay = Replay::Allowed;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let resume = if Path::new("progress.bin").try_exists()? {
        let mut data = Vec::new();
        File::open("progress.bin")?
            .take(165_000)
            .read_to_end(&mut data)?;
        Some(Checkpoint::decode(&data)?)
    } else {
        options.create_new(true);
        None
    };
    let file = options.open("download.part")?;
    let pause = env::args().nth(1).as_deref() == Some("pause");
    let cancel = Cancellation::default();
    let result = download(
        &req,
        &file,
        resume.as_ref(),
        &cancel,
        |p| {
            eprintln!("{} bytes", p.bytes);
            if pause && p.resumable && p.bytes >= 1_048_576 {
                cancel.cancel();
            }
        },
        |cp| save(cp).is_ok(),
    )?;
    println!("{} bytes synchronized in download.part", result.bytes);
    Ok(())
}
