mod artwork;
mod pe;
mod query;
mod vndb;
mod worker;

use serde::{Deserialize, Serialize};
use std::{fmt, fs::File, path::Path};

pub use artwork::{
    cache_local_image, cache_vndb_image, ArtworkList, CachedImage, ImageCandidate, ImageKind,
    ImageSource, Visibility,
};
pub use pe::{
    cache_pe_icon, cache_pe_icon_file, inspect_pe, inspect_pe_file, IconFrame, IconGroup,
    PeEvidence, VersionEvidence,
};
pub use query::{
    local_search_terms, local_search_terms_with_entry, ApprovedQuery, SearchSource, SearchTerm,
};
pub use vndb::{
    Developer, LanguageTitle, MatchBasis, Release, ReleaseHints, ReleasePage, ReleaseTitle,
    ReleaseWork, VndbClient, WorkCandidate, WorkPage,
};
pub use worker::{handle_request, WorkerRequest, WorkerResponse};

pub type Result<T> = std::result::Result<T, MetadataError>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataError {
    InvalidQuery,
    InvalidId,
    InvalidPage,
    AccessDenied,
    NetworkUnavailable,
    TimedOut,
    RateLimited,
    ProviderUnavailable,
    ProviderResponseInvalid,
    ImageHidden,
    InvalidImageReference,
    InvalidImage,
    InvalidPe,
    IconUnavailable,
    TooLarge,
    LocalFileUnavailable,
    CacheUnavailable,
    InvalidRequest,
}

impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidQuery => "Enter a title, VNDB ID, or VNDB work or release link",
            Self::InvalidId => "Invalid VNDB identifier",
            Self::InvalidPage => "This release page is outside the supported range",
            Self::AccessDenied => "VNDB declined the request",
            Self::NetworkUnavailable => "Could not connect to VNDB",
            Self::TimedOut => "The VNDB request timed out",
            Self::RateLimited => "VNDB is rate limiting requests. Please retry later",
            Self::ProviderUnavailable => "VNDB is temporarily unavailable",
            Self::ProviderResponseInvalid => "VNDB returned an unexpected response",
            Self::ImageHidden => "Confirm revealing this image before downloading it",
            Self::InvalidImageReference => "The image reference is invalid",
            Self::InvalidImage => "The selected image is invalid or unsupported",
            Self::InvalidPe => "The selected file has no readable Windows executable headers",
            Self::IconUnavailable => "The selected executable icon is unavailable",
            Self::TooLarge => "The selected data exceeds the processing limit",
            Self::LocalFileUnavailable => "Could not open or read the selected file",
            Self::CacheUnavailable => "Could not read or write the image cache",
            Self::InvalidRequest => "The metadata worker received an invalid request",
        };
        f.write_str(message)
    }
}

impl std::error::Error for MetadataError {}

fn open_local(path: &Path) -> Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| MetadataError::LocalFileUnavailable)?;
    if !file
        .metadata()
        .map_err(|_| MetadataError::LocalFileUnavailable)?
        .is_file()
    {
        return Err(MetadataError::LocalFileUnavailable);
    }
    Ok(file)
}

fn display_text(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !hidden_character(*c))
        .take(limit)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn hidden_character(ch: char) -> bool {
    ch.is_control()
        || matches!(ch,
            '\u{00ad}' | '\u{061c}' | '\u{200b}' | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

fn optional_text(text: Option<String>, limit: usize) -> Option<String> {
    text.map(|value| display_text(&value, limit))
        .filter(|s| !s.is_empty())
}
