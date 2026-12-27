mod dav;
mod dav_listing;
mod ftp;
mod http;
mod transport;

use wdeck_protocol::{NetworkError, NetworkProtocol};
use wdeck_remote::Provider;

fn main() -> std::process::ExitCode {
    wdeck_remote::reader_main_with(|endpoint, password| {
        if endpoint.requires_confirmation() {
            return Err(NetworkError::ConfirmPlainFtp);
        }
        let provider: Box<dyn Provider> = match &endpoint.protocol {
            NetworkProtocol::WebDav => Box::new(dav::WebDav::new(endpoint, password)),
            NetworkProtocol::Ftps | NetworkProtocol::Ftp { .. } => {
                Box::new(ftp::Ftp::new(endpoint, password))
            }
            NetworkProtocol::Smb { .. } => return Err(NetworkError::Invalid),
        };
        Ok(provider)
    })
}
