use crate::query::valid_id;
use crate::vndb::{clean_codes, Release, VndbClient, WorkCandidate};
use crate::{open_local, MetadataError, Result};
use image::{DynamicImage, GenericImageView, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const MAX_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const THUMBNAIL_SIDE: u32 = 384;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageKind {
    WorkCover,
    PackageFront,
    DigitalCover,
    Logo,
    /// Retained only for decoding historical tasks. Never fetched or listed.
    Screenshot,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Visible,
    Sensitive,
    Unknown,
    Spoiler,
}

impl Visibility {
    pub fn requires_consent(self) -> bool {
        matches!(self, Self::Sensitive | Self::Spoiler)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ImageCandidate {
    pub id: String,
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub kind: ImageKind,
    pub work_id: Option<String>,
    pub release_id: Option<String>,
    pub languages: Option<Vec<String>>,
    pub photo: bool,
    pub sexual: Option<f32>,
    pub violence: Option<f32>,
    pub votes: Option<u32>,
}

impl ImageCandidate {
    pub fn visibility(&self) -> Visibility {
        // Missing votes or a missing second score cannot cancel risk evidence.
        if [self.sexual, self.violence]
            .into_iter()
            .flatten()
            .any(|score| score != 0.0)
        {
            return Visibility::Sensitive;
        }
        if self.kind == ImageKind::Screenshot {
            return Visibility::Spoiler;
        }
        if crate::providers::image_provider(self).is_some() {
            return Visibility::Unknown;
        }
        match (self.votes, self.sexual, self.violence) {
            (Some(votes), Some(_), Some(_)) if votes > 0 => Visibility::Visible,
            _ => Visibility::Unknown,
        }
    }

    pub fn source(&self) -> ImageSource {
        if let Some(provider) = crate::providers::image_provider(self) {
            return ImageSource::Provider {
                provider,
                id: self.id.clone(),
                url: self.url.clone(),
                work_id: self.work_id.clone().unwrap_or_default(),
                visibility: self.visibility(),
            };
        }
        ImageSource::Vndb {
            id: self.id.clone(),
            url: self.url.clone(),
            work_id: self.work_id.clone(),
            release_id: self.release_id.clone(),
            visibility: self.visibility(),
        }
    }

    fn valid_reference(&self) -> bool {
        if crate::providers::image_provider(self).is_some() {
            return crate::providers::valid_image(self);
        }
        valid_dimensions(self.width, self.height)
            && self.work_id.as_deref().is_none_or(|id| valid_id(id, 'v'))
            && self
                .release_id
                .as_deref()
                .is_none_or(|id| valid_id(id, 'r'))
            && canonical_cdn_url(&self.id, &self.url, self.kind)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ArtworkList {
    pub landscape: Vec<ImageCandidate>,
    pub portrait: Vec<ImageCandidate>,
    #[serde(default)]
    pub logos: Vec<ImageCandidate>,
    pub screenshots: Vec<ImageCandidate>,
}

impl ArtworkList {
    pub(crate) fn for_work(work: &WorkCandidate, release: Option<&Release>) -> Self {
        Self::for_releases(work, release)
    }

    fn for_releases<'a>(
        work: &'a WorkCandidate,
        releases: impl IntoIterator<Item = &'a Release>,
    ) -> Self {
        let release_images = releases
            .into_iter()
            .filter(|release| release.contains_work(&work.id))
            .flat_map(|release| {
                release.images.iter().filter(|image| {
                    image
                        .work_id
                        .as_ref()
                        .map_or(release.vns.len() == 1, |id| id == &work.id)
                })
            });
        let mut candidates: Vec<ImageCandidate> = Vec::new();
        let mut by_id = HashMap::new();
        for image in release_images.chain(&work.images) {
            if !image.valid_reference() || image.work_id.as_ref().is_some_and(|id| id != &work.id) {
                continue;
            }
            let index = *by_id.entry(&image.id).or_insert(candidates.len());
            if let Some(first) = candidates.get_mut(index) {
                if rating_strictness(image) > rating_strictness(first) {
                    first.votes = image.votes;
                    first.sexual = image.sexual;
                    first.violence = image.violence;
                }
            } else {
                candidates.push(image.clone());
            }
        }
        let mut images = Self::default();
        for image in candidates {
            if image.kind == ImageKind::Logo {
                images.logos.push(image);
            } else if image.width > image.height {
                images.landscape.push(image);
            } else {
                images.portrait.push(image);
            }
        }
        images.landscape.sort_by_key(|image| {
            (
                visibility_rank(image),
                match image.kind {
                    ImageKind::DigitalCover => 0,
                    ImageKind::PackageFront => 1,
                    _ => 2,
                },
                std::cmp::Reverse(image.width),
            )
        });
        images.portrait.sort_by_key(|image| {
            (
                visibility_rank(image),
                match image.kind {
                    ImageKind::PackageFront => 0,
                    ImageKind::WorkCover => 1,
                    _ => 2,
                },
                std::cmp::Reverse(image.height),
            )
        });
        images
    }
}

impl WorkCandidate {
    /// Combine the work and the fetched editions, keeping selected edition
    /// provenance for duplicates and preserving the strictest known rating.
    pub fn artwork_with_releases(&self, releases: &[Release]) -> ArtworkList {
        ArtworkList::for_releases(self, self.selected_release.iter().chain(releases))
    }
}

fn rating_strictness(image: &ImageCandidate) -> u8 {
    match image.visibility() {
        Visibility::Visible => 0,
        Visibility::Spoiler => 1,
        Visibility::Unknown => 2,
        Visibility::Sensitive => 3,
    }
}

fn visibility_rank(image: &ImageCandidate) -> u8 {
    u8::from(image.visibility().requires_consent())
}

#[derive(Deserialize)]
pub(crate) struct RawImage {
    id: String,
    url: String,
    dims: [u32; 2],
    sexual: Option<f32>,
    violence: Option<f32>,
    votecount: Option<u32>,
    #[serde(rename = "type")]
    pub(crate) image_type: Option<String>,
    pub(crate) vn: Option<String>,
    languages: Option<Vec<String>>,
    #[serde(default)]
    photo: bool,
}

impl RawImage {
    pub(crate) fn candidate(
        self,
        kind: ImageKind,
        release_id: Option<&str>,
        work_id: Option<&str>,
    ) -> Option<ImageCandidate> {
        let candidate = ImageCandidate {
            id: self.id,
            url: self.url,
            width: self.dims[0],
            height: self.dims[1],
            kind,
            work_id: work_id.map(str::to_owned),
            release_id: release_id.map(str::to_owned),
            languages: self.languages.map(clean_codes),
            photo: self.photo,
            sexual: self.sexual,
            violence: self.violence,
            votes: self.votecount,
        };
        candidate.valid_reference().then_some(candidate)
    }
}

fn canonical_cdn_url(id: &str, url: &str, kind: ImageKind) -> bool {
    if !matches!(
        kind,
        ImageKind::WorkCover | ImageKind::PackageFront | ImageKind::DigitalCover
    ) {
        return false;
    }
    let expected_prefix = "cv";
    let Some(digits) = id.strip_prefix(expected_prefix) else {
        return false;
    };
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|ch| ch.is_ascii_digit())
    {
        return false;
    }
    let Ok(number) = digits.parse::<u32>() else {
        return false;
    };
    let path = format!(
        "https://t.vndb.org/{expected_prefix}/{:02}/{digits}.",
        number % 100
    );
    matches!(
        url.strip_prefix(&path),
        Some("jpg" | "jpeg" | "png" | "webp")
    )
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "origin", rename_all = "snake_case")]
pub enum ImageSource {
    Provider {
        provider: crate::Provider,
        id: String,
        url: String,
        work_id: String,
        visibility: Visibility,
    },
    Vndb {
        id: String,
        url: String,
        work_id: Option<String>,
        release_id: Option<String>,
        visibility: Visibility,
    },
    Local,
    PeIcon {
        group_id: String,
        language: u16,
        frame_id: u16,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CachedImage {
    pub digest: String,
    pub source: ImageSource,
    pub width: u32,
    pub height: u32,
    pub original: PathBuf,
    pub thumbnail: PathBuf,
}

/// Fetch only a selected provider candidate. Hidden candidates require an explicit reveal.
pub fn cache_vndb_image(
    client: &VndbClient,
    candidate: &ImageCandidate,
    reveal: bool,
    cache_dir: &Path,
) -> Result<CachedImage> {
    if !candidate.valid_reference() {
        return Err(MetadataError::InvalidImageReference);
    }
    if !reveal && candidate.visibility().requires_consent() {
        return Err(MetadataError::ImageHidden);
    }
    let source = candidate.source();
    // Storefront dimensions are layout hints. CDNs may select a different
    // resolution, so enforce image bounds on the decoded bytes instead.
    if matches!(source, ImageSource::Provider { .. }) {
        let bytes = client.download_image(&candidate.url, MAX_IMAGE_BYTES)?;
        let (image, format) = decode_image(&bytes)?;
        return cache_image(bytes, image, format, source, cache_dir);
    }
    // Persist the cache key only once the original and thumbnail both exist.
    let key = cache_dir.join(format!("vndb-{}", candidate.id));
    let max_record_bytes = 1024;
    if let Ok(bytes) = read_cache_item(&key, max_record_bytes) {
        if let Ok(record) = serde_json::from_slice::<CacheRecord>(&bytes) {
            if record.url == candidate.url
                && record.width == candidate.width
                && record.height == candidate.height
            {
                if let Some(hit) = record.cached(source.clone(), cache_dir) {
                    return Ok(hit);
                }
            }
        }
    }
    let bytes = client.download_image(&candidate.url, MAX_IMAGE_BYTES)?;
    let (image, format) = decode_image(&bytes)?;
    if image.dimensions() != (candidate.width, candidate.height) {
        return Err(MetadataError::InvalidImage);
    }
    let result = cache_image(bytes, image, format, source, cache_dir)?;
    let extension = extension(format)?;
    let record = CacheRecord {
        url: candidate.url.clone(),
        digest: result.digest.clone(),
        extension: extension.to_owned(),
        width: result.width,
        height: result.height,
    };
    let bytes = serde_json::to_vec(&record).map_err(|_| MetadataError::CacheUnavailable)?;
    let mut temp = NamedTempFile::new_in(cache_dir).map_err(|_| MetadataError::CacheUnavailable)?;
    temp.write_all(&bytes)
        .map_err(|_| MetadataError::CacheUnavailable)?;
    temp.as_file()
        .sync_all()
        .map_err(|_| MetadataError::CacheUnavailable)?;
    temp.persist(key)
        .map_err(|_| MetadataError::CacheUnavailable)?;
    Ok(result)
}

pub fn cache_local_image(path: &Path, cache_dir: &Path) -> Result<CachedImage> {
    let mut bytes = Vec::new();
    let file = open_local(path)?;
    if file
        .metadata()
        .map_err(|_| MetadataError::LocalFileUnavailable)?
        .len()
        > MAX_IMAGE_BYTES as u64
    {
        return Err(MetadataError::TooLarge);
    }
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| MetadataError::LocalFileUnavailable)?;
    let (image, format) = decode_image(&bytes)?;
    cache_image(bytes, image, format, ImageSource::Local, cache_dir)
}

#[derive(Deserialize, Serialize)]
struct CacheRecord {
    url: String,
    digest: String,
    extension: String,
    width: u32,
    height: u32,
}

impl CacheRecord {
    fn cached(self, source: ImageSource, cache_dir: &Path) -> Option<CachedImage> {
        if self.digest.len() != 64
            || !self.digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !matches!(
                self.extension.as_str(),
                "png" | "jpg" | "webp" | "ico" | "bmp"
            )
        {
            return None;
        }
        let original = cache_dir.join(format!("{}.{}", self.digest, self.extension));
        let thumbnail = thumbnail_path(cache_dir, &self.digest);
        let bytes = read_cache_item(&original, MAX_IMAGE_BYTES).ok()?;
        if format!("{:x}", Sha256::digest(bytes)) != self.digest {
            return None;
        }
        let thumb = read_cache_item(&thumbnail, 2 * 1024 * 1024).ok()?;
        let (image, format) = decode_image(&thumb).ok()?;
        if format != ImageFormat::Png || image.width().max(image.height()) > THUMBNAIL_SIDE {
            return None;
        }
        Some(CachedImage {
            digest: self.digest,
            source,
            width: self.width,
            height: self.height,
            original,
            thumbnail,
        })
    }
}

pub(crate) fn decode_image(bytes: &[u8]) -> Result<(DynamicImage, ImageFormat)> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(MetadataError::TooLarge);
    }
    let format = image::guess_format(bytes).map_err(|_| MetadataError::InvalidImage)?;
    extension(format)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(112 * 1024 * 1024);
    let reader = || {
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        reader.limits(limits.clone());
        reader
    };
    let (width, height) = reader().into_dimensions().map_err(image_error)?;
    if !valid_dimensions(width, height) {
        return Err(MetadataError::TooLarge);
    }
    let image = reader().decode().map_err(image_error)?;
    Ok((image, format))
}

fn image_error(error: image::ImageError) -> MetadataError {
    match error {
        image::ImageError::Limits(_) => MetadataError::TooLarge,
        _ => MetadataError::InvalidImage,
    }
}

fn valid_dimensions(width: u32, height: u32) -> bool {
    (1..=MAX_SIDE).contains(&width)
        && (1..=MAX_SIDE).contains(&height)
        && u64::from(width) * u64::from(height) <= MAX_PIXELS
}

fn extension(format: ImageFormat) -> Result<&'static str> {
    match format {
        ImageFormat::Png => Ok("png"),
        ImageFormat::Jpeg => Ok("jpg"),
        ImageFormat::WebP => Ok("webp"),
        ImageFormat::Ico => Ok("ico"),
        ImageFormat::Bmp => Ok("bmp"),
        _ => Err(MetadataError::InvalidImage),
    }
}

fn thumbnail_path(root: &Path, digest: &str) -> PathBuf {
    root.join(format!("{digest}.thumb-v1-{THUMBNAIL_SIDE}.png"))
}

fn cache_image(
    bytes: Vec<u8>,
    image: DynamicImage,
    format: ImageFormat,
    source: ImageSource,
    root: &Path,
) -> Result<CachedImage> {
    let mut directory = fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory
        .create(root)
        .map_err(|_| MetadataError::CacheUnavailable)?;
    if !fs::symlink_metadata(root)
        .map_err(|_| MetadataError::CacheUnavailable)?
        .is_dir()
    {
        return Err(MetadataError::CacheUnavailable);
    }
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let (width, height) = image.dimensions();
    let original = root.join(format!("{digest}.{}", extension(format)?));
    let thumbnail = thumbnail_path(root, &digest);
    let thumb = if width.max(height) > THUMBNAIL_SIDE {
        image.thumbnail(THUMBNAIL_SIDE, THUMBNAIL_SIDE)
    } else {
        image
    };
    let mut thumb_bytes = Cursor::new(Vec::new());
    thumb
        .write_to(&mut thumb_bytes, ImageFormat::Png)
        .map_err(image_error)?;
    put_atomic(&original, &bytes, root)?;
    put_atomic(&thumbnail, &thumb_bytes.into_inner(), root)?;
    Ok(CachedImage {
        digest,
        source,
        width,
        height,
        original,
        thumbnail,
    })
}

pub(crate) fn cache_icon_image(
    image: DynamicImage,
    source: ImageSource,
    root: &Path,
) -> Result<CachedImage> {
    let mut bytes = Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, ImageFormat::Png)
        .map_err(image_error)?;
    cache_image(bytes.into_inner(), image, ImageFormat::Png, source, root)
}

fn read_cache_item(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).map_err(|_| MetadataError::CacheUnavailable)?;
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return Err(MetadataError::CacheUnavailable);
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|_| MetadataError::CacheUnavailable)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| MetadataError::CacheUnavailable)?;
    if bytes.len() > limit {
        return Err(MetadataError::CacheUnavailable);
    }
    Ok(bytes)
}

fn put_atomic(path: &Path, bytes: &[u8], root: &Path) -> Result<()> {
    if read_cache_item(path, bytes.len()).is_ok_and(|existing| existing == bytes) {
        return Ok(());
    }
    let mut temp = NamedTempFile::new_in(root).map_err(|_| MetadataError::CacheUnavailable)?;
    temp.write_all(bytes)
        .map_err(|_| MetadataError::CacheUnavailable)?;
    temp.as_file()
        .sync_all()
        .map_err(|_| MetadataError::CacheUnavailable)?;
    temp.persist(path)
        .map_err(|_| MetadataError::CacheUnavailable)?;
    Ok(())
}
