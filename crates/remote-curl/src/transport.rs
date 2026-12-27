use curl::easy::{Easy, NetRc, SslVersion};
use libc::c_long;
use std::time::Duration;
use wdeck_protocol::{Endpoint, NetworkError as Error, NetworkProtocol};
use wdeck_remote::{ReadFailure, ReadPhase, Result};

pub(crate) const METADATA_LIMIT: usize = 8 * 1024 * 1024;
// Public CURLPROTO_FTP and CURLFTPAUTH_TLS values in curl/curl.h,
// omitted by the curl-sys bindings.
const PROTOCOL_FTP: c_long = 1 << 2;
const AUTH_TLS_FIRST: c_long = 2;

const NO_PROGRESS: Duration = Duration::from_secs(5);

struct Password(String);

impl Drop for Password {
    fn drop(&mut self) {
        // SAFETY: zero is a valid UTF-8 byte.
        for byte in unsafe { self.0.as_bytes_mut() } {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

pub(crate) struct Transport {
    pub(crate) endpoint: Endpoint,
    password: Password,
    easy: Easy,
}

impl Transport {
    pub fn new(endpoint: Endpoint, password: &str) -> Self {
        Self {
            endpoint,
            password: Password(password.to_owned()),
            easy: Easy::new(),
        }
    }

    pub fn url(&self, path: &[String], directory: bool) -> Result<String> {
        wdeck_remote::check_parts(path)?;
        if self.endpoint.requires_confirmation() {
            return Err(Error::ConfirmPlainFtp);
        }
        let scheme = match self.endpoint.protocol {
            NetworkProtocol::WebDav => "https",
            NetworkProtocol::Ftps | NetworkProtocol::Ftp { .. } => "ftp",
            NetworkProtocol::Smb { .. } => return Err(Error::Invalid),
        };
        let mut url = format!("{scheme}://{}:{}", self.endpoint.host, self.endpoint.port);
        for part in self.endpoint.base.iter().chain(path) {
            url.push('/');
            encode_segment(part, &mut url);
        }
        if directory {
            url.push('/');
        }
        Ok(url)
    }

    pub fn request(
        &mut self,
        path: &[String],
        directory: bool,
        metadata: bool,
    ) -> Result<&mut Easy> {
        let url = self.url(path, directory)?;
        let easy = &mut self.easy;
        easy.reset();
        easy.url(&url).map_err(error)?;
        easy.proxy("").map_err(error)?;
        easy.netrc(NetRc::Ignored).map_err(error)?;
        easy.follow_location(false).map_err(error)?;
        easy.unrestricted_auth(false).map_err(error)?;
        easy.signal(false).map_err(error)?;
        easy.connect_timeout(NO_PROGRESS).map_err(error)?;
        easy.low_speed_time(NO_PROGRESS).map_err(error)?;
        easy.low_speed_limit(1).map_err(error)?;
        if metadata {
            easy.timeout(NO_PROGRESS).map_err(error)?;
        }
        if !self.endpoint.user.is_empty() {
            easy.username(&self.endpoint.user).map_err(error)?;
            easy.password(&self.password.0).map_err(error)?;
        }
        match self.endpoint.protocol {
            NetworkProtocol::WebDav => {
                set_long(
                    easy,
                    curl_sys::CURLOPT_PROTOCOLS,
                    curl_sys::CURLPROTO_HTTPS as c_long,
                )?;
            }
            NetworkProtocol::Ftps | NetworkProtocol::Ftp { .. } => {
                set_long(easy, curl_sys::CURLOPT_PROTOCOLS, PROTOCOL_FTP)?;
                set_long(easy, curl_sys::CURLOPT_FTP_USE_EPSV, 1)?;
                set_long(easy, curl_sys::CURLOPT_FTP_SKIP_PASV_IP, 1)?;
                if matches!(self.endpoint.protocol, NetworkProtocol::Ftps) {
                    set_long(
                        easy,
                        curl_sys::CURLOPT_USE_SSL,
                        curl_sys::CURLUSESSL_ALL as c_long,
                    )?;
                    set_long(easy, curl_sys::CURLOPT_FTPSSLAUTH, AUTH_TLS_FIRST)?;
                    set_long(easy, curl_sys::CURLOPT_FTP_SSL_CCC, 0)?;
                }
            }
            _ => return Err(Error::Invalid),
        }
        easy.ssl_version(SslVersion::Tlsv12).map_err(error)?;
        easy.ssl_verify_peer(true).map_err(error)?;
        easy.ssl_verify_host(true).map_err(error)?;
        Ok(easy)
    }
}

fn encode_segment(part: &str, dst: &mut String) {
    use std::fmt::Write;
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            dst.push(byte as char);
        } else {
            let _ = write!(dst, "%{byte:02X}");
        }
    }
}

fn set_long(easy: &Easy, option: curl_sys::CURLoption, value: c_long) -> Result<()> {
    // SAFETY: callers select only exported CURL long options, for this
    // still-live easy handle. No borrowed storage is passed to libcurl.
    let code = unsafe { curl_sys::curl_easy_setopt(easy.raw(), option, value) };
    if code == curl_sys::CURLE_OK {
        Ok(())
    } else {
        Err(error(curl::Error::new(code)))
    }
}

pub(crate) fn error(err: curl::Error) -> Error {
    match err.code() {
        curl_sys::CURLE_PEER_FAILED_VERIFICATION | curl_sys::CURLE_SSL_CACERT_BADFILE => {
            Error::Certificate
        }
        curl_sys::CURLE_USE_SSL_FAILED | curl_sys::CURLE_SSL_CONNECT_ERROR => Error::TlsRequired,
        curl_sys::CURLE_LOGIN_DENIED | curl_sys::CURLE_REMOTE_ACCESS_DENIED => Error::Denied,
        curl_sys::CURLE_REMOTE_FILE_NOT_FOUND => Error::Missing,
        curl_sys::CURLE_OPERATION_TIMEDOUT => Error::Timeout,
        curl_sys::CURLE_FILESIZE_EXCEEDED => Error::Limit,
        curl_sys::CURLE_UNSUPPORTED_PROTOCOL => Error::Unavailable,
        _ => Error::Offline,
    }
}

pub(crate) fn failed(phase: ReadPhase, error: Error) -> ReadFailure {
    ReadFailure::Operation { phase, error }
}

#[test]
fn encodes_transfer_options_as_filename_bytes() {
    let mut result = String::new();
    encode_segment("遊 戯#;type=i%", &mut result);
    assert_eq!(result, "%E9%81%8A%20%E6%88%AF%23%3Btype%3Di%25");
}
