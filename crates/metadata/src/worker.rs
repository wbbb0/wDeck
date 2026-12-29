use crate::{
    cache_local_image, cache_pe_icon, cache_vndb_image, inspect_pe, ApprovedQuery, CachedImage,
    ImageCandidate, MetadataError, PeEvidence, ReleasePage, VndbClient, WorkCandidate,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerRequest {
    Lookup {
        query: String,
    },
    Releases {
        work_id: String,
        page: u16,
    },
    Download {
        candidate: ImageCandidate,
        reveal: bool,
        cache_dir: PathBuf,
    },
    LocalImage {
        path: PathBuf,
        cache_dir: PathBuf,
    },
    InspectPe {
        path: PathBuf,
    },
    PeIcon {
        path: PathBuf,
        group_id: String,
        language: u16,
        frame_id: u16,
        cache_dir: PathBuf,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerResponse {
    Lookup {
        works: Vec<WorkCandidate>,
    },
    Releases {
        page: ReleasePage,
    },
    Image {
        image: CachedImage,
    },
    Pe {
        evidence: PeEvidence,
    },
    PeRejected {
        error: MetadataError,
        binding: crate::PeBinding,
    },
    Nup {
        evidence: crate::NupEvidence,
    },
    Error {
        error: MetadataError,
    },
}

pub fn handle_request(client: &VndbClient, request: WorkerRequest) -> WorkerResponse {
    let result = match request {
        WorkerRequest::Lookup { query } => ApprovedQuery::new(&query)
            .and_then(|query| client.lookup(&query))
            .map(|works| WorkerResponse::Lookup { works }),
        WorkerRequest::Releases { work_id, page } => client
            .releases(&work_id, page)
            .map(|page| WorkerResponse::Releases { page }),
        WorkerRequest::Download {
            candidate,
            reveal,
            cache_dir,
        } => cache_vndb_image(client, &candidate, reveal, &cache_dir)
            .map(|image| WorkerResponse::Image { image }),
        WorkerRequest::LocalImage { path, cache_dir } => {
            cache_local_image(&path, &cache_dir).map(|image| WorkerResponse::Image { image })
        }
        WorkerRequest::InspectPe { path } => {
            inspect_pe(&path).map(|evidence| WorkerResponse::Pe { evidence })
        }
        WorkerRequest::PeIcon {
            path,
            group_id,
            language,
            frame_id,
            cache_dir,
        } => cache_pe_icon(&path, &group_id, language, frame_id, &cache_dir)
            .map(|image| WorkerResponse::Image { image }),
    };
    result.unwrap_or_else(|error| WorkerResponse::Error { error })
}
