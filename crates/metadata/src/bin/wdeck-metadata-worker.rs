use std::io::{self, Read, Write};
use wdeck_metadata::{handle_request, MetadataError, VndbClient, WorkerRequest, WorkerResponse};

fn main() -> io::Result<()> {
    const MAX_REQUEST_BYTES: usize = 16 * 1024;
    restrict_process();
    let mut bytes = Vec::new();
    let response = if io::stdin()
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes.len() <= MAX_REQUEST_BYTES
    {
        match serde_json::from_slice::<WorkerRequest>(&bytes) {
            Ok(
                request @ (WorkerRequest::Lookup { .. }
                | WorkerRequest::Releases { .. }
                | WorkerRequest::Download { .. }),
            ) => match wdeck_metadata::network_route() {
                Ok(route) => handle_request(&VndbClient::with_route(route), request),
                Err(error) => WorkerResponse::Error { error },
            },
            Ok(request) => handle_request(&VndbClient::default(), request),
            Err(_) => WorkerResponse::Error {
                error: MetadataError::InvalidRequest,
            },
        }
    } else {
        WorkerResponse::Error {
            error: MetadataError::InvalidRequest,
        }
    };
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &response)?;
    stdout.write_all(b"\n")
}

#[cfg(unix)]
fn restrict_process() {
    for (resource, ceiling) in [
        (libc::RLIMIT_AS, 384 * 1024 * 1024),
        (libc::RLIMIT_CPU, 20),
        (libc::RLIMIT_CORE, 0),
    ] {
        let mut rlimit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // The worker runs one operation. Preserve any lower limits set by its parent.
        unsafe {
            if libc::getrlimit(resource, &mut rlimit) == 0 {
                rlimit.rlim_cur = rlimit.rlim_cur.min(ceiling);
                libc::setrlimit(resource, &rlimit);
            }
        }
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    }
}

#[cfg(not(unix))]
fn restrict_process() {}
