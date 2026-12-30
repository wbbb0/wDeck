//! Narrow, synchronous registry and `gamescope_control` v3/v6 transport.
use crate::FrameSample;
use std::{
    io::{BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

const CONTROL: u32 = 4;
const CALLBACK: u32 = 3;
const TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Limiter {
    stream: BufReader<UnixStream>,
    payload: Vec<u8>,
    read_timeout: Option<Duration>,
}

impl Limiter {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream: BufReader::with_capacity(1024, stream),
            payload: Vec::new(),
            read_timeout: None,
        }
    }

    pub fn stream(&self) -> &UnixStream {
        self.stream.get_ref()
    }

    pub fn connect(path: &Path) -> Result<Self, String> {
        let stream = UnixStream::connect(path).map_err(io_error)?;
        Self::bind(stream, TIMEOUT)
    }

    pub(super) fn bind(stream: UnixStream, timeout: Duration) -> Result<Self, String> {
        Self::bind_version(stream, timeout, 6)
    }

    pub(super) fn bind_version(
        stream: UnixStream,
        timeout: Duration,
        required: u32,
    ) -> Result<Self, String> {
        stream.set_write_timeout(Some(timeout)).map_err(io_error)?;
        let mut client = Self::new(stream);
        client.send_word(1, 1, 2)?;
        client.send_word(1, 0, CALLBACK)?;
        let deadline = Instant::now() + timeout;
        let mut control = None;
        loop {
            let (object, opcode, payload) = client.event(deadline)?;
            if object == 1 && opcode == 1 && word(payload, 0) == Some(CALLBACK) {
                break;
            }
            if object == 2 && opcode == 0 {
                word(payload, 0).ok_or("invalid Wayland registry event")?;
                let size = word(payload, 4).ok_or("invalid Wayland registry name")? as usize;
                let name_end = size
                    .checked_add(8)
                    .ok_or("invalid Wayland registry name size")?;
                let version_at = name_end.next_multiple_of(4);
                if payload.get(8..name_end) == Some(b"gamescope_control\0")
                    && word(payload, version_at).is_some_and(|version| version >= required)
                {
                    control = Some(payload[..version_at].to_vec());
                }
            }
        }
        let Some(mut binding) = control else {
            return Err(format!("gamescope_control v{required} is unavailable"));
        };
        binding.extend(words(&[required, CONTROL]));
        client.send(2, 0, &binding)?;
        client.sync(Instant::now() + timeout)?;
        Ok(client)
    }

    pub(super) fn screenshot(
        &mut self,
        path: &Path,
        mode: u32,
        deadline: Instant,
    ) -> Result<(), String> {
        let name = path.to_str().ok_or("invalid screenshot name")?.as_bytes();
        if !path.is_absolute() || name.contains(&0) || name.len() >= 4096 {
            return Err("invalid screenshot path".into());
        }
        let len = name.len() + 1;
        let mut payload = words(&[len as u32]);
        payload.extend_from_slice(name);
        payload.resize(4 + len.next_multiple_of(4), 0);
        let end = payload.len();
        payload.extend(words(&[mode, 0]));
        self.send(CONTROL, 2, &payload)?;
        // screenshot_taken is broadcast to all control connections. Never
        // open another client's path or let an unrelated reply reset time.
        loop {
            let (object, opcode, data) = self.event(deadline)?;
            if object == CONTROL
                && opcode == 2
                && data.len() == end
                && data[..4 + len] == payload[..4 + len]
            {
                return Ok(());
            }
        }
    }

    pub fn set(&mut self, fps: u32) -> Result<(), String> {
        // set_app_target_refresh_cycle. INTERNAL_DISPLAY only, no refresh-rate switching.
        self.send(CONTROL, 1, &words(&[fps, 1]))?;
        self.sync(Instant::now() + TIMEOUT)
    }

    pub fn sample(&mut self, app_id: u32, samples: u8) -> Result<FrameSample, String> {
        if !(1..=16).contains(&samples) {
            return Err("select one to sixteen frame samples".into());
        }
        let deadline = Instant::now() + TIMEOUT;
        let mut durations = Vec::with_capacity(usize::from(samples));
        for _ in 0..samples {
            let ns = self.interval(app_id, deadline)?;
            if ns == 0 {
                return Err("Gamescope has not measured an application frame time".into());
            }
            durations.push(ns);
        }
        durations.sort_unstable();
        let median_micros = durations[durations.len() / 2] / 1000;
        Ok(FrameSample {
            frames: samples,
            median_micros,
        })
    }

    /// A zero is a complete reply with no measured interval. Only the
    /// passive reader can skip one, still within its original deadline.
    pub(super) fn observe_interval(&mut self, app_id: u32, deadline: Instant) -> Option<u64> {
        for _ in 0..2 {
            let ns = self.interval(app_id, deadline).ok()?;
            if ns != 0 {
                return Some(ns);
            }
        }
        None
    }

    /// One request, one matching reply. On timeout callers discard the
    /// connection so an old reply cannot be mistaken for a later request.
    fn interval(&mut self, app_id: u32, deadline: Instant) -> Result<u64, String> {
        self.send_word(CONTROL, 6, app_id)?;
        loop {
            let (object, opcode, payload) = self.event(deadline)?;
            if object != CONTROL || opcode != 3 || word(payload, 0) != Some(app_id) {
                continue;
            }
            let low = word(payload, 4).ok_or("Gamescope performance sample was incomplete")?;
            let high = word(payload, 8).ok_or("Gamescope performance sample was incomplete")?;
            return Ok((u64::from(high) << 32) | u64::from(low));
        }
    }

    fn sync(&mut self, deadline: Instant) -> Result<(), String> {
        self.send_word(1, 0, CALLBACK)?;
        loop {
            let (object, opcode, payload) = self.event(deadline)?;
            if object == 1 && opcode == 1 && word(payload, 0) == Some(CALLBACK) {
                return Ok(());
            }
        }
    }

    // Registry, sync and per-presentation requests all carry a single word.
    fn send_word(&self, object: u32, opcode: u32, value: u32) -> Result<(), String> {
        let mut packet = [0; 12];
        packet[..4].copy_from_slice(&object.to_ne_bytes());
        packet[4..8].copy_from_slice(&(12 << 16 | opcode).to_ne_bytes());
        packet[8..].copy_from_slice(&value.to_ne_bytes());
        self.stream().write_all(&packet).map_err(io_error)
    }

    fn send(&mut self, object: u32, opcode: u32, payload: &[u8]) -> Result<(), String> {
        let size = u16::try_from(8 + payload.len()).map_err(|_| "Wayland message is too large")?;
        let mut wire = words(&[object, u32::from(size) << 16 | opcode]);
        wire.extend(payload);
        self.stream().write_all(&wire).map_err(io_error)
    }

    fn event(&mut self, deadline: Instant) -> Result<(u32, u32, &[u8]), String> {
        let mut header = [0; 8];
        self.read(&mut header, deadline)?;
        let object = word(&header, 0).expect("fixed-size Wayland header");
        let info = word(&header, 4).expect("fixed-size Wayland header");
        let size = (info >> 16) as usize;
        if size < 8 || !size.is_multiple_of(4) {
            return Err("invalid Gamescope Wayland event size".into());
        }
        let mut payload = std::mem::take(&mut self.payload);
        payload.resize(size - 8, 0);
        self.read(&mut payload, deadline)?;
        self.payload = payload;
        let opcode = info & 65535;
        if object == 1 && opcode == 0 {
            return Err("Gamescope rejected the Wayland control request".into());
        }
        Ok((object, opcode, &self.payload))
    }

    fn read(&mut self, mut buffer: &mut [u8], deadline: Instant) -> Result<(), String> {
        while !buffer.is_empty() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("Gamescope Wayland control timed out")?;
            // The header and body usually arrive together. Buffered bytes
            // need no socket option, and consecutive frame requests normally
            // share the same timeout. Recheck the absolute deadline even for
            // fragmented or unrelated events.
            if self.stream.buffer().is_empty() {
                let timeout =
                    Duration::from_millis(remaining.as_nanos().div_ceil(1_000_000).max(1) as u64);
                if self.read_timeout != Some(timeout) {
                    self.stream()
                        .set_read_timeout(Some(timeout))
                        .map_err(io_error)?;
                    self.read_timeout = Some(timeout);
                }
            }
            match self.stream.read(buffer) {
                Ok(0) => return Err("Gamescope closed its Wayland control connection".into()),
                Ok(count) => buffer = &mut buffer[count..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => (),
                Err(error) => return Err(io_error(error)),
            }
        }
        Ok(())
    }
}

fn words(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_ne_bytes())
        .collect()
}

fn word(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .and_then(|value| value.try_into().ok())
        .map(u32::from_ne_bytes)
}

fn io_error(error: std::io::Error) -> String {
    format!("Gamescope Wayland control: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn recv(stream: &mut UnixStream) -> (u32, u32, Vec<u8>) {
        let mut header = [0; 8];
        stream.read_exact(&mut header).unwrap();
        let info = word(&header, 4).unwrap();
        let mut payload = vec![0; (info >> 16) as usize - 8];
        stream.read_exact(&mut payload).unwrap();
        (word(&header, 0).unwrap(), info & 65535, payload)
    }

    fn send(stream: &mut UnixStream, id: u32, opcode: u32, payload: &[u8]) {
        let mut message = words(&[id, ((8 + payload.len()) as u32) << 16 | opcode]);
        message.extend(payload);
        // Exercise handling messages fragmented across Unix socket reads.
        for chunk in message.chunks(3) {
            stream.write_all(chunk).unwrap();
        }
    }

    fn reply_to_sync(stream: &mut UnixStream) {
        assert_eq!(recv(stream), (1, 0, words(&[CALLBACK])));
        send(stream, CALLBACK, 0, &words(&[42]));
        send(stream, 1, 1, &words(&[CALLBACK]));
    }

    #[test]
    fn ordered_feedback_ignores_other_apps_and_never_sorts_the_curve() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            for duration in [22_000_000, 8_000_000, 16_000_000] {
                assert_eq!(recv(&mut peer), (CONTROL, 6, words(&[327])));
                send(&mut peer, CONTROL, 3, &words(&[123, 1, 0]));
                send(&mut peer, CONTROL, 3, &words(&[327, duration, 0]));
            }
        });
        let mut reader = Limiter::new(socket);
        let durations: Vec<_> = (0..3)
            .map(|_| reader.interval(327, Instant::now() + TIMEOUT).unwrap())
            .collect();
        assert_eq!(durations, [22_000_000, 8_000_000, 16_000_000]);
        server.join().unwrap();
    }

    #[test]
    fn a_missing_interval_is_a_reply_but_not_a_frame_limit_sample() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mut reader = Limiter::new(socket);
        for ns in [0, 16_667_000, 0, 0, 0, 8_333_000] {
            send(&mut peer, CONTROL, 3, &words(&[327, ns, 0]));
        }
        let deadline = Instant::now() + TIMEOUT;
        assert_eq!(reader.observe_interval(327, deadline), Some(16_667_000));
        assert!(reader.sample(327, 1).is_err());
        assert_eq!(reader.observe_interval(327, deadline), None);
        peer.set_nonblocking(true).unwrap();
        for _ in 0..5 {
            assert_eq!(recv(&mut peer), (CONTROL, 6, words(&[327])));
        }
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn consecutive_frame_replies_reuse_the_payload_and_socket_timeout() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mut reader = Limiter::new(socket);
        let mut packets = Vec::new();
        for ns in [10_000_000, 12_000_000] {
            packets.extend(words(&[CONTROL, 20 << 16 | 3, 52, ns, 0]));
        }
        peer.write_all(&packets).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        assert_eq!(reader.interval(52, deadline).unwrap(), 10_000_000);
        let storage = reader.payload.as_ptr();
        let timeout = reader.read_timeout;
        assert!(timeout.is_some());
        assert_eq!(reader.interval(52, deadline).unwrap(), 12_000_000);
        assert_eq!(reader.payload.as_ptr(), storage);
        assert_eq!(reader.read_timeout, timeout);
        for _ in 0..2 {
            assert_eq!(recv(&mut peer), (CONTROL, 6, words(&[52])));
        }
    }

    #[test]
    fn stalled_feedback_obeys_the_request_deadline() {
        for unmeasured in [false, true] {
            let (socket, mut peer) = UnixStream::pair().unwrap();
            let mut reader = Limiter::new(socket);
            if unmeasured {
                send(&mut peer, CONTROL, 3, &words(&[27, 0, 0]));
            }
            let deadline = Instant::now() + Duration::from_millis(20);
            assert_eq!(reader.observe_interval(27, deadline), None);
            peer.set_nonblocking(true).unwrap();
            assert_eq!(recv(&mut peer), (CONTROL, 6, words(&[27])));
            if unmeasured {
                assert_eq!(recv(&mut peer), (CONTROL, 6, words(&[27])));
            }
        }
    }

    #[test]
    fn screenshot_only_binds_v3_and_declines_older_compositors() {
        for version in [2, 3, 7] {
            let (socket, mut peer) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                peer.set_read_timeout(Some(TIMEOUT)).unwrap();
                assert_eq!(recv(&mut peer), (1, 1, words(&[2])));
                let mut global = words(&[12, 18]);
                global.extend(b"gamescope_control\0");
                global.resize(28, 0);
                global.extend(words(&[version]));
                send(&mut peer, 2, 0, &global);
                reply_to_sync(&mut peer);
                if version >= 3 {
                    global.splice(28..32, words(&[3, CONTROL]));
                    assert_eq!(recv(&mut peer), (2, 0, global));
                    reply_to_sync(&mut peer);
                }
            });
            assert_eq!(
                Limiter::bind_version(socket, TIMEOUT, 3).is_ok(),
                version >= 3
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn screenshot_requires_exact_broadcast_path_even_after_sync() {
        for mode in [1, 3] {
            let (socket, mut peer) = UnixStream::pair().unwrap();
            let mut wire = Limiter::new(socket);
            let path = Path::new("/private/opaque.png");
            let server = std::thread::spawn(move || {
                let (object, opcode, mut payload) = recv(&mut peer);
                assert_eq!((object, opcode), (CONTROL, 2));
                assert_eq!(word(&payload, 0), Some(20));
                assert_eq!(&payload[4..24], b"/private/opaque.png\0");
                assert_eq!(payload.split_off(24), words(&[mode, 0]));
                let mut other = payload.clone();
                other[5] ^= 1;
                send(&mut peer, CONTROL, 2, &other);
                send(&mut peer, 1, 1, &words(&[CALLBACK]));
                send(&mut peer, CONTROL, 2, &payload);
            });
            wire.screenshot(path, mode, Instant::now() + TIMEOUT)
                .unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn screenshot_missing_matching_receipt_times_out() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mut wire = Limiter::new(socket);
        send(&mut peer, CONTROL, 2, &words(&[u32::MAX]));
        send(&mut peer, 1, 1, &words(&[CALLBACK]));
        assert!(wire
            .screenshot(
                Path::new("/private/opaque.png"),
                1,
                Instant::now() + Duration::from_millis(20),
            )
            .is_err());
    }

    #[test]
    fn negotiates_v6_and_sends_internal_display_without_refresh_switching() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("compositor");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            assert_eq!(recv(&mut stream), (1, 1, words(&[2])));
            assert_eq!(recv(&mut stream), (1, 0, words(&[CALLBACK])));
            let mut global = words(&[12, 18]);
            global.extend(b"gamescope_control\0");
            global.resize(28, 0);
            global.extend(words(&[7]));
            send(&mut stream, 2, 0, &global);
            send(&mut stream, CALLBACK, 0, &words(&[42]));
            send(&mut stream, 1, 1, &words(&[CALLBACK]));
            global.splice(28..32, words(&[6, CONTROL]));
            assert_eq!(recv(&mut stream), (2, 0, global));
            reply_to_sync(&mut stream);
            assert_eq!(recv(&mut stream), (CONTROL, 1, words(&[40, 1])));
            reply_to_sync(&mut stream);
            for duration in [25_000_000, 24_000_000, 26_000_000] {
                assert_eq!(recv(&mut stream), (CONTROL, 6, words(&[327])));
                send(&mut stream, CONTROL, 3, &words(&[326, 1, 0]));
                send(&mut stream, CONTROL, 3, &words(&[327, duration, 0]));
            }
        });
        let mut limiter = Limiter::connect(&socket).unwrap();
        limiter.set(40).unwrap();
        assert_eq!(
            limiter.sample(327, 3).unwrap(),
            FrameSample {
                frames: 3,
                median_micros: 25_000
            }
        );
        server.join().unwrap();
    }
}
