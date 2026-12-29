mod artwork;
mod nup;
mod pe;
mod providers;
mod query;
mod vndb;
mod worker;

use serde::{Deserialize, Serialize};
use std::{fmt, fs::File, path::Path};

pub use artwork::{
    cache_local_image, cache_vndb_image, ArtworkList, CachedImage, ImageCandidate, ImageKind,
    ImageSource, Visibility,
};
pub use nup::{inspect_nup_file, nup_title_id, NupEvidence};
pub use pe::{
    cache_pe_icon, cache_pe_icon_file, inspect_pe, inspect_pe_bound, inspect_pe_file, IconFrame,
    IconGroup, PeBinding, PeEvidence, PeLimit, VersionEvidence, PE_INPUT_MAX,
};
pub use providers::Provider;
pub use query::{
    local_search_terms, local_search_terms_with_entry, nup_title_stem, ApprovedQuery, SearchSource,
    SearchTerm,
};
pub use vndb::{
    Developer, LanguageTitle, MatchBasis, Release, ReleaseHints, ReleasePage, ReleaseTitle,
    ReleaseWork, VndbClient, WorkCandidate, WorkPage, IMAGE_DOWNLOAD_BUDGET,
};
pub use worker::{handle_request, WorkerRequest, WorkerResponse};

pub type Result<T> = std::result::Result<T, MetadataError>;

/// All catalogue and image requests use the wDeck assignment. No automatic
/// environment fallback, including in the standalone metadata worker.
pub fn network_route() -> Result<wdeck_proxy::Route> {
    wdeck_proxy::Settings::load()
        .and_then(|settings| settings.route(wdeck_proxy::Scope::Wdeck))
        .map_err(|_| MetadataError::ProxyInvalid)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataError {
    InvalidQuery,
    InvalidId,
    InvalidPage,
    AccessDenied,
    ProxyInvalid,
    ProxyUnavailable,
    NetworkUnavailable,
    TimedOut,
    RateLimited,
    ProviderUnavailable,
    ProviderResponseInvalid,
    ImageHidden,
    InvalidImageReference,
    InvalidImage,
    InvalidPe,
    InvalidNup,
    MissingNupBase,
    IconUnavailable,
    TooLarge,
    PeLimit(PeLimit),
    LocalFileUnavailable,
    CacheUnavailable,
    InvalidRequest,
}

impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidQuery => "Enter a title or an identifier from the selected provider",
            Self::InvalidId => "Invalid provider identifier",
            Self::InvalidPage => "This release page is outside the supported range",
            Self::AccessDenied => "The provider declined the request",
            Self::ProxyInvalid => "Cannot read the wDeck proxy configuration",
            Self::ProxyUnavailable => "Cannot connect to the configured proxy",
            Self::NetworkUnavailable => "Could not connect to the provider",
            Self::TimedOut => "The provider request timed out",
            Self::RateLimited => "The provider is rate limiting requests. Please retry later",
            Self::ProviderUnavailable => "The provider is temporarily unavailable",
            Self::ProviderResponseInvalid => "The provider returned an unexpected response",
            Self::ImageHidden => "Confirm revealing this image before downloading it",
            Self::InvalidImageReference => "The image reference is invalid",
            Self::InvalidImage => "The selected image is invalid or unsupported",
            Self::InvalidPe => "The selected file has no readable Windows executable headers",
            Self::InvalidNup => "Invalid or unsupported NUP file",
            Self::MissingNupBase => "A game base package is required for this NUP",
            Self::IconUnavailable => "The selected executable icon is unavailable",
            Self::PeLimit(_) | Self::TooLarge => "The selected data exceeds the processing limit",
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
