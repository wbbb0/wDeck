//! Private per-generation Armada core handoff. The normal session protocol
//! never carries process, path, lock or startup authority for a core switch.
use crate::db::Paths;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io;
use std::mem::{self, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_PACKET: usize = 128 * 1024;
const WIRE: u8 = 1;
const SOCKET_PREFIX: &str = "wdeck-core-";
const REQUEST_SECONDS: libc::time_t = 20;
const ACTIVATION_SECONDS: libc::time_t = 4;
const ACTIVATION_ATTEMPTS: usize = 3;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Release {
    pub tag: String,
    pub tree: String,
    pub serial: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proof {
    #[serde(rename = "source")]
    pub from: Release,
    pub target: Release,
    binding: String,
    pub(crate) library: [u64; 2],
}

pub(crate) struct Startup {
    pub channel: Arc<Channel>,
    pub lock: Option<File>,
    pub desktop: Option<Value>,
    pub activating: bool,
}

pub(crate) struct Channel {
    socket: Mutex<Wire>,
    generation: String,
    activation: Option<ActivationIdentity>,
}

struct ActivationIdentity {
    login: String,
    release: String,
    operation: u64,
    library: [u64; 2],
}

struct Wire {
    fd: OwnedFd,
    request: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    event: String,
    version: u8,
    generation: String,
    login: String,
    release: String,
    operation: u64,
    desktop: Option<Value>,
    library: Option<[u64; 2]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    request: u64,
    ok: Option<bool>,
    proof: Option<Proof>,
    error: Option<String>,
}

impl Channel {
    pub(crate) fn connect(paths: &Paths) -> Result<Option<Startup>> {
        let incoming = std::env::var("WDECK_HANDOFF_INCOMING").as_deref() == Ok("1");
        let Some(address) = std::env::var_os("WDECK_HANDOFF_SOCKET") else {
            ensure!(!incoming, "缺少 wDeck 交接通道");
            return Ok(None);
        };
        // run_session calls this before starting workers or built-in clients.
        // Only the verified supervisor and this core need the rendezvous name.
        std::env::remove_var("WDECK_HANDOFF_SOCKET");
        std::env::remove_var("WDECK_HANDOFF_INCOMING");
        let address = address.to_str().context("无效的 wDeck 交接通道")?;
        let generation = address
            .strip_prefix(SOCKET_PREFIX)
            .filter(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
            .context("无效的 wDeck 交接代次")?;
        let socket =
            connect(address.as_bytes(), REQUEST_SECONDS).context("无法连接 wDeck 监督器")?;
        // A delegated scope can outlive its broker. Bind only this managed
        // core, then verify the parent again to close the parent-exit race.
        unsafe {
            syscall(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0))?;
        }
        ensure!(
            peer_is_parent(socket.as_raw_fd())?,
            "wDeck 交接通道的监督器身份不符"
        );

        let (packet, descriptor) =
            receive(socket.as_raw_fd()).context("无法读取 wDeck 启动交接")?;
        let start: Start = serde_json::from_slice(&packet).context("无效的 wDeck 启动交接")?;
        let release = paths.bin.parent().and_then(|dir| dir.file_name());
        ensure!(
            start.event == "start"
                && start.version == WIRE
                && start.generation == generation
                && std::env::var("WDECK_SESSION_ID").as_deref() == Ok(start.login.as_str())
                && release == Some(start.release.as_ref())
                && descriptor.is_some() == incoming,
            "wDeck 交接启动身份不符"
        );
        let channel = Arc::new(Self {
            socket: Mutex::new(Wire {
                fd: socket,
                request: 0,
            }),
            generation: start.generation,
            activation: start.library.map(|library| ActivationIdentity {
                login: start.login,
                release: start.release,
                operation: start.operation,
                library,
            }),
        });

        let lock = if let Some(descriptor) = descriptor {
            ensure!(
                start.operation > 0
                    && start.library.is_some()
                    && matches!(start.desktop, Some(Value::Array(_) | Value::Object(_))),
                "无效的 wDeck 切换记录"
            );
            let lock = File::from(descriptor);
            check_lock(paths, &lock)?;
            ensure!(
                start.library == Some(library_identity(paths)?),
                "wDeck 正式库已变化"
            );
            paths.verify_selection(false)?;
            // Do not open SQLite until the supervisor confirms receipt of the
            // same locked OFD and releases install.lock.
            channel.request("accepted", json!({}), None)?;
            Some(lock)
        } else {
            ensure!(
                start.operation == 0 && start.library.is_none() && start.desktop.is_none(),
                "普通启动收到无效的 wDeck 交接记录"
            );
            None
        };
        Ok(Some(Startup {
            channel,
            lock,
            desktop: start.desktop,
            activating: incoming,
        }))
    }

    pub(crate) fn preflight(&self, paths: &Paths) -> Result<Proof> {
        let proof = self
            .request("preflight", json!({}), None)?
            .proof
            .context("缺少 wDeck 切换预检记录")?;
        ensure!(
            proof.library == library_identity(paths)?,
            "wDeck 正式库已变化"
        );
        Ok(proof)
    }

    pub(crate) fn arm(
        &self,
        paths: &Paths,
        lock: &File,
        proof: &Proof,
        operation: u64,
        desktop: Value,
    ) -> Result<()> {
        check_lock(paths, lock)?;
        ensure!(
            operation > 0 && proof.library == library_identity(paths)?,
            "wDeck 切换请求或正式库已变化"
        );
        self.request(
            "arm",
            json!({"proof": proof, "operation": operation, "desktop": desktop}),
            Some(lock.as_raw_fd()),
        )?;
        Ok(())
    }

    pub(crate) fn abort(&self) -> Result<()> {
        self.request("abort", json!({}), None)?;
        Ok(())
    }

    /// A valid positive receipt gates the running core. Transport recovery
    /// only permits a new activation query on this exact startup identity.
    pub(crate) fn activated(&self) -> Result<bool> {
        let mut wire = self.socket.lock().map_err(|_| protocol_error())?;
        set_timeouts(wire.fd.as_raw_fd(), ACTIVATION_SECONDS).map_err(|_| protocol_error())?;
        let mut reconnected = false;
        let result = (|| {
            for attempt in 0..ACTIVATION_ATTEMPTS {
                let receipt = self.exchange(&mut wire, "activated", json!({}), None);
                let last = attempt + 1 == ACTIVATION_ATTEMPTS;
                match receipt {
                    Ok(result) if result.ok == Some(true) && result.error.is_none() => {
                        return Ok(!reconnected);
                    }
                    Ok(result) if result.error.as_deref() == Some("busy") && !last => {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    Ok(result) => return response_error(result),
                    Err(_) if !reconnected && !last => {
                        wire.fd = self.reconnect_activation()?;
                        reconnected = true;
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(protocol_error())
        })();
        if !reconnected {
            set_timeouts(wire.fd.as_raw_fd(), REQUEST_SECONDS).map_err(|_| protocol_error())?;
        }
        result
    }

    fn reconnect_activation(&self) -> Result<OwnedFd> {
        let expected = self
            .activation
            .as_ref()
            .context("缺少 wDeck 启动交接身份")?;
        let address = format!("{SOCKET_PREFIX}{}", self.generation);
        let socket =
            connect(address.as_bytes(), ACTIVATION_SECONDS).map_err(|_| protocol_error())?;
        ensure!(peer_is_parent(socket.as_raw_fd())?, "wDeck 监督器身份不符");
        let (packet, fd) = receive(socket.as_raw_fd()).map_err(|_| protocol_error())?;
        let start: Start = serde_json::from_slice(&packet).map_err(|_| protocol_error())?;
        ensure!(
            fd.is_none()
                && start.event == "activation"
                && start.version == WIRE
                && start.generation == self.generation
                && start.login == expected.login
                && start.release == expected.release
                && start.operation == expected.operation
                && start.library == Some(expected.library)
                && start.desktop.is_none(),
            "wDeck 生效补查身份不符"
        );
        Ok(socket)
    }

    /// Call after closing SQLite, while the outgoing core still owns a copy
    /// of the locked description. The supervisor also waits for exit 93.
    pub(crate) fn commit(&self) -> Result<()> {
        let mut socket = self.socket.lock().map_err(|_| protocol_error())?;
        socket.request += 1;
        send(
            socket.fd.as_raw_fd(),
            &json!({"method": "commit", "generation": self.generation, "request": socket.request}),
            None,
        )
    }

    fn request(&self, method: &str, data: Value, fd: Option<RawFd>) -> Result<Response> {
        let mut wire = self.socket.lock().map_err(|_| protocol_error())?;
        let result = self.exchange(&mut wire, method, data, fd)?;
        if result.ok == Some(true) && result.error.is_none() {
            Ok(result)
        } else {
            response_error(result)
        }
    }

    fn exchange(
        &self,
        wire: &mut Wire,
        method: &str,
        mut data: Value,
        fd: Option<RawFd>,
    ) -> Result<Response> {
        data["method"] = Value::from(method);
        data["generation"] = Value::from(self.generation.as_str());
        wire.request += 1;
        data["request"] = Value::from(wire.request);
        let channel = wire.fd.as_raw_fd();
        let exchange = || -> Result<Response> {
            send(channel, &data, fd)?;
            let (packet, descriptor) = receive(channel).map_err(|_| protocol_error())?;
            ensure!(descriptor.is_none(), "无效的 wDeck 监督器回执");
            let result: Response = serde_json::from_slice(&packet).map_err(|_| protocol_error())?;
            ensure!(result.request == wire.request, "wDeck 监督器回执已失效");
            ensure!(
                result.proof.is_some() == (method == "preflight" && result.ok == Some(true)),
                "无效的 wDeck 监督器回执"
            );
            Ok(result)
        };
        exchange().inspect_err(|_| unsafe {
            libc::shutdown(channel, libc::SHUT_RDWR);
        })
    }
}

fn response_error<T>(result: Response) -> Result<T> {
    let message = match result.error.as_deref() {
        Some("busy") => "wDeck 安装正在进行",
        Some("seat") => "当前 Armada 图形会话已失效",
        Some("lock") => "无法移交 wDeck 正式库的独占锁",
        Some("timeout") => "wDeck 切换核验超时",
        Some("changed") => "已安装版本或 wDeck 运行条件已变化，请重新检查",
        Some("unconfigured" | "unmanaged" | "incompatible") => {
            "当前 Armada 入口或已安装版本不支持立即切换，下次进入 wDeck 生效"
        }
        _ => "无法核验 wDeck 切换条件",
    };
    bail!(message)
}

#[cfg(test)]
pub(crate) fn fixture() -> (Arc<Channel>, OwnedFd) {
    let mut pair = [-1; 2];
    let (client, supervisor) = unsafe {
        assert_eq!(
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                pair.as_mut_ptr(),
            ),
            0,
        );
        (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1]))
    };
    (
        Arc::new(Channel {
            socket: Mutex::new(Wire {
                fd: client,
                request: 0,
            }),
            generation: "fixture".into(),
            activation: None,
        }),
        supervisor,
    )
}

fn protocol_error() -> anyhow::Error {
    anyhow::anyhow!("无法与 wDeck 监督器完成交接")
}

fn library_identity(paths: &Paths) -> Result<[u64; 2]> {
    let meta = paths
        .data
        .join("library.sqlite")
        .symlink_metadata()
        .context("无法核验 wDeck 正式库")?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == unsafe { libc::getuid() },
        "无法核验 wDeck 正式库"
    );
    Ok([meta.dev(), meta.ino()])
}

fn check_lock(paths: &Paths, lock: &File) -> Result<()> {
    let meta = lock.metadata().context("无法核验 wDeck 核心锁")?;
    let named = paths
        .runtime
        .join("core.lock")
        .symlink_metadata()
        .context("无法核验 wDeck 核心锁")?;
    ensure!(
        meta.is_file()
            && meta.uid() == unsafe { libc::getuid() }
            && meta.nlink() == 1
            && meta.mode() & 0o077 == 0
            && named.dev() == meta.dev()
            && named.ino() == meta.ino(),
        "wDeck 核心锁身份不符"
    );
    // Inspect the lock on this OFD. Calling flock() on the received file
    // could instead turn a mistakenly unlocked descriptor into a new lock.
    let state = fs::read_to_string(format!("/proc/self/fdinfo/{}", lock.as_raw_fd()))
        .context("无法核验 wDeck 核心锁状态")?;
    ensure!(
        state.lines().any(|line| {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            fields.len() == 9
                && fields[0] == "lock:"
                && fields[2..5] == ["FLOCK", "ADVISORY", "WRITE"]
                && fields[7..9] == ["0", "EOF"]
        }),
        "未收到已独占锁定的 wDeck 核心锁"
    );
    Ok(())
}

fn syscall(status: libc::c_int) -> io::Result<libc::c_int> {
    if status == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(status)
    }
}

fn connect(address: &[u8], seconds: libc::time_t) -> io::Result<OwnedFd> {
    let socket = unsafe {
        OwnedFd::from_raw_fd(syscall(libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        ))?)
    };
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in addr.sun_path[1..].iter_mut().zip(address) {
        *dst = *src as libc::c_char;
    }
    let size =
        (mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + address.len()) as libc::socklen_t;
    let socket_fd = socket.as_raw_fd();
    unsafe {
        syscall(libc::connect(
            socket_fd,
            (&addr as *const libc::sockaddr_un).cast(),
            size,
        ))?;
        syscall(libc::fcntl(socket_fd, libc::F_SETFL, 0))?;
    }
    set_timeouts(socket_fd, seconds)?;
    Ok(socket)
}

fn set_timeouts(socket: RawFd, seconds: libc::time_t) -> io::Result<()> {
    let timeout = libc::timeval {
        tv_sec: seconds,
        tv_usec: 0,
    };
    for option in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
        unsafe {
            syscall(libc::setsockopt(
                socket,
                libc::SOL_SOCKET,
                option,
                (&timeout as *const libc::timeval).cast(),
                size_of::<libc::timeval>() as libc::socklen_t,
            ))?;
        }
    }
    Ok(())
}

fn peer_is_parent(fd: RawFd) -> io::Result<bool> {
    let mut peer: libc::ucred = unsafe { mem::zeroed() };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    unsafe {
        syscall(libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut size,
        ))?;
        Ok(size as usize == size_of::<libc::ucred>()
            && peer.uid == libc::getuid()
            && peer.pid > 1
            && peer.pid == libc::getppid())
    }
}

// Align the ancillary buffer to cmsghdr and leave space for every descriptor
// the kernel could fit in the single control-message slot.
type AncillaryBuffer = [usize; 8];

fn receive(socket: RawFd) -> Result<(Vec<u8>, Option<OwnedFd>)> {
    let mut packet = vec![0; MAX_PACKET];
    let mut data = libc::iovec {
        iov_base: packet.as_mut_ptr().cast(),
        iov_len: packet.len(),
    };
    let mut control: AncillaryBuffer = [0; 8];
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = size_of::<AncillaryBuffer>();
    let count = unsafe { libc::recvmsg(socket, &mut message, libc::MSG_CMSG_CLOEXEC) };
    if count == -1 {
        return Err(io::Error::last_os_error().into());
    }
    let mut rights = Vec::new();
    let mut unknown = false;
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*header).cmsg_len - libc::CMSG_LEN(0) as usize;
                let descriptors = libc::CMSG_DATA(header).cast::<RawFd>();
                for index in 0..bytes / size_of::<RawFd>() {
                    rights.push(OwnedFd::from_raw_fd(
                        descriptors.add(index).read_unaligned(),
                    ));
                }
            } else {
                unknown = true;
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    ensure!(
        count > 0
            && !unknown
            && rights.len() <= 1
            && message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) == 0,
        "无效的 wDeck 交接数据"
    );
    packet.truncate(count as usize);
    Ok((packet, rights.pop()))
}

fn send(socket: RawFd, packet: &Value, passed: Option<RawFd>) -> Result<()> {
    let mut packet = serde_json::to_vec(packet).map_err(|_| protocol_error())?;
    ensure!(packet.len() <= MAX_PACKET, "需保留的应用超过切换数据上限");
    let mut data = libc::iovec {
        iov_base: packet.as_mut_ptr().cast(),
        iov_len: packet.len(),
    };
    let mut control: AncillaryBuffer = [0; 8];
    let mut message: libc::msghdr = unsafe { mem::zeroed() };
    message.msg_iov = &mut data;
    message.msg_iovlen = 1;
    if let Some(fd) = passed {
        unsafe {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize;
            libc::CMSG_DATA(header).cast::<RawFd>().write_unaligned(fd);
        }
    }
    let sent = unsafe { libc::sendmsg(socket, &message, libc::MSG_NOSIGNAL) };
    ensure!(sent == packet.len() as isize, "无法发送 wDeck 交接请求");
    Ok(())
}
