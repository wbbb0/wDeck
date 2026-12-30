//! MP4-only, fd-only decoding. The decoder sees no home, display or network.
//! Playback and still extraction run exclusively on caller-owned workers.
use anyhow::{ensure, Context, Result};
use std::{
    fs::File,
    io::{Read, Seek},
    os::unix::{io::AsRawFd, process::CommandExt},
    process::{Child, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub duration_ms: u64,
    pub audio: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

fn decoder(file: &File, probe: bool, audio: bool) -> Result<Command> {
    let mut source = file.try_clone()?;
    source.rewind()?;
    ensure!(source.metadata()?.is_file(), "需要本地视频");
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear().args([
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--ro-bind",
        "/usr",
        "/usr",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/run",
        "--dir",
        "/etc",
        "--setenv",
        "HOME",
        "/tmp",
        "--setenv",
        "LC_ALL",
        "C",
    ]);
    if audio {
        let socket =
            std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("无音频服务")?)
                .join("pulse/native");
        cmd.arg("--ro-bind").arg(socket).args([
            "/run/audio",
            "--setenv",
            "PULSE_SERVER",
            "unix:/run/audio",
        ]);
    }
    cmd.arg(if probe {
        "/usr/bin/ffprobe"
    } else {
        "/usr/bin/ffmpeg"
    })
    .args([
        "-v",
        "error",
        "-max_alloc",
        "134217728",
        "-probesize",
        "8388608",
        "-analyzeduration",
        "6000000",
        "-protocol_whitelist",
        "fd",
        "-format_whitelist",
        "mov",
        "-f",
        "mov",
        "-enable_drefs",
        "0",
        "-use_absolute_path",
        "0",
        "-codec_whitelist",
        "h264,hevc,aac",
        "-threads",
        "3",
    ]);
    cmd.stdin(source)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Limit malformed containers even before the first dimensions are known.
    unsafe {
        cmd.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 2 << 30,
                rlim_max: 2 << 30,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(cmd)
}

struct Pipe {
    child: Child,
    reader: ChildStdout,
}
impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Pipe {
    fn finish(&mut self, stop: &impl Fn() -> bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            ensure!(!stop() && Instant::now() < deadline, "解码器未正常结束");
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "解码器异常退出");
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn open(cmd: &mut Command) -> Result<Self> {
        let mut child = cmd.spawn()?;
        let reader = child.stdout.take().context("无解码管道")?;
        Ok(Self { child, reader })
    }
    fn read(
        &mut self,
        buf: &mut [u8],
        deadline: Instant,
        stop: &impl Fn() -> bool,
    ) -> Result<usize> {
        let mut fd = libc::pollfd {
            fd: self.reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            ensure!(!stop(), "已停止");
            ensure!(Instant::now() < deadline, "本地解码超时");
            // A generation change must interrupt even a wedged decoder.
            let ready = unsafe { libc::poll(&mut fd, 1, 20) };
            if ready < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if ready != 0 {
                return Ok(self.reader.read(buf)?);
            }
        }
    }
    fn next(&mut self, size: usize, stop: &impl Fn() -> bool) -> Result<Option<Vec<u8>>> {
        let mut frame = vec![0; size];
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut used = 0;
        while used < size {
            let n = self.read(&mut frame[used..], deadline, stop)?;
            if n == 0 {
                ensure!(used == 0, "视频帧不完整");
                return Ok(None);
            }
            used += n;
        }
        Ok(Some(frame))
    }
}

pub fn probe(file: &File, stop: &impl Fn() -> bool) -> Result<Info> {
    let mut cmd = decoder(file, true, false)?;
    cmd.args(["-show_entries","format=duration:stream=codec_name,codec_type,width,height,avg_frame_rate:stream_side_data=rotation","-of","json","-fd","0","-i","fd:"]);
    let mut p = Pipe::open(&mut cmd)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut bytes = [0; 32768];
    let mut n = 0;
    loop {
        ensure!(n < bytes.len(), "流信息过长");
        let size = p.read(&mut bytes[n..], deadline, stop)?;
        if size == 0 {
            break;
        }
        n += size;
    }
    p.finish(stop)?;
    let v: serde_json::Value = serde_json::from_slice(&bytes[..n])?;
    let streams = v["streams"].as_array().context("无视频轨道")?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .context("无画面")?;
    ensure!(
        matches!(video["codec_name"].as_str(), Some("hevc" | "h264")),
        "不支持此编码"
    );
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");
    ensure!(
        audio.is_none_or(|s| s["codec_name"] == "aac"),
        "不支持此音轨"
    );
    let ms = v["format"]["duration"]
        .as_str()
        .context("无时长")?
        .parse::<f64>()?
        * 1000.;
    ensure!((1.0..=604800000.).contains(&ms), "视频时长无效");
    let mut width = video["width"].as_u64().unwrap_or_default();
    let mut height = video["height"].as_u64().unwrap_or_default();
    ensure!(
        (1..=8192).contains(&width) && (1..=8192).contains(&height) && width * height <= 16777216,
        "视频尺寸无效"
    );
    if video["side_data_list"][0]["rotation"].as_i64().unwrap_or(0) % 180 != 0 {
        std::mem::swap(&mut width, &mut height);
    }
    let fps = video["avg_frame_rate"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .and_then(|(n, d)| n.parse::<u32>().ok()?.checked_div(d.parse().ok()?))
        .unwrap_or(30)
        .clamp(1, 60);
    Ok(Info {
        duration_ms: ms.round() as u64,
        audio: audio.is_some(),
        width: width as u32,
        height: height as u32,
        fps,
    })
}

pub fn decode(
    file: &File,
    info: Info,
    ms: u64,
    play: bool,
    small: bool,
    stop: &impl Fn() -> bool,
    mut show: impl FnMut(Frame, u64),
) -> Result<()> {
    let mut cmd = decoder(file, false, play && info.audio)?;
    let (mw, mh) = if small { (384., 216.) } else { (1920., 1080.) };
    let scale = (mw / f64::from(info.width))
        .min(mh / f64::from(info.height))
        .min(1.);
    let w = (scale * f64::from(info.width)).round().max(1.) as u32;
    let h = (scale * f64::from(info.height)).round().max(1.) as u32;
    cmd.args([
        "-nostdin",
        "-ss",
        &format!("{:.3}", ms as f64 / 1000.),
        "-fd",
        "0",
        "-i",
        "fd:",
        "-map",
        "0:v:0",
        "-an",
        "-sn",
        "-dn",
        "-vf",
        &format!("fps={},scale={w}:{h}", info.fps),
        "-threads",
        "1",
        "-pix_fmt",
        "rgb24",
    ]);
    if !play {
        cmd.args(["-frames:v", "1"]);
    }
    cmd.args(["-f", "rawvideo", "pipe:1"]);
    if play && info.audio {
        cmd.args([
            "-map",
            "0:a:0",
            "-vn",
            "-ac",
            "2",
            "-ar",
            "48000",
            "-buffer_duration",
            "60",
            "-f",
            "pulse",
            "wDeck",
        ]);
    }
    let mut pipe = Pipe::open(&mut cmd)?;
    let mut count = 0u64;
    let mut first = None;
    while let Some(rgb) = pipe.next((w * h * 3) as usize, stop)? {
        // The fps filter emits constant-rate frames. Input throttling allows
        // demuxer bursts, especially after a seek and on silent tracks.
        let due = *first.get_or_insert_with(Instant::now)
            + Duration::from_secs_f64(count as f64 / f64::from(info.fps));
        while let Some(left) = due.checked_duration_since(Instant::now()) {
            if stop() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
        if stop() {
            return Ok(());
        }
        show(
            Frame {
                width: w,
                height: h,
                rgb,
            },
            ms + count * 1000 / u64::from(info.fps),
        );
        count += 1;
        if !play {
            break;
        }
    }
    if play {
        pipe.finish(stop)?;
    }
    ensure!(count != 0, "未能读取视频画面");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_after_a_whole_frame() -> Result<()> {
        let mut pipe = Pipe::open(
            Command::new("/bin/sh")
                .args(["-c", "printf abc; exit 2"])
                .stdout(Stdio::piped()),
        )?;
        assert!(pipe.next(3, &|| false)?.is_some());
        assert!(pipe.next(3, &|| false)?.is_none());
        assert!(pipe.finish(&|| false).is_err());
        Ok(())
    }
}
