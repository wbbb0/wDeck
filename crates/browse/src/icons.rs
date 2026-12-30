//! Desktop icons are resolved and decoded as one operation on an image worker.
//! An invalid candidate must not mask a later readable original.
#[cfg(test)]
mod tests;
mod theme;

use crate::{applications::data_dirs, home, local_path};
use crate::{gvfs_path, mount_points, read_mounts, remote_filesystem, MOUNTINFO_BYTES};
use image::{ImageReader, Limits, RgbaImage};
use resvg::{tiny_skia, usvg};
use std::{
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
};
use wdeck_storage::fs::Dir;

// Reject network and automount ancestors before probing. Keep only mount points,
// never the raw mount options, for this generation of the resolver.
struct Local(Vec<PathBuf>);

impl Local {
    fn from_table(table: &str) -> Self {
        if table.len() as u64 >= MOUNTINFO_BYTES
            || !mount_points(table).any(|(p, _)| p == Path::new("/"))
        {
            return Self(vec![PathBuf::from("/")]);
        }
        Self(
            mount_points(table)
                .filter_map(|(p, kind)| remote_filesystem(kind).then_some(p))
                .collect(),
        )
    }
    fn allows(&self, p: &Path) -> bool {
        local_path(p)
            && !p.starts_with("/proc")
            && !p.starts_with("/sys")
            && (!p.starts_with("/dev") || p.starts_with("/dev/shm"))
            && !gvfs_path(p)
            && !self.0.iter().any(|blocked| p.starts_with(blocked))
    }
    fn directory(&self, p: &Path) -> bool {
        self.allows(p) && Dir::open(p).is_ok()
    }
}

const EDGE: u32 = 192;
const FORMATS: [&str; 7] = ["png", "svg", "xpm", "ico", "jpeg", "jpg", "webp"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd)]
pub enum Failure {
    MissingSource,
    NotFound,
    Unreadable,
    Invalid,
}

fn leaf(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn format(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    FORMATS
        .into_iter()
        .find(|f| extension.eq_ignore_ascii_case(f))
}

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let file = Dir::open(parent)?.read(path.file_name().ok_or(io::ErrorKind::InvalidInput)?)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

fn svg(bytes: &[u8]) -> Option<RgbaImage> {
    let options = usvg::roxmltree::ParsingOptions {
        nodes_limit: 8192,
        ..Default::default()
    };
    let doc =
        usvg::roxmltree::Document::parse_with_options(std::str::from_utf8(bytes).ok()?, options)
            .ok()?;
    for node in doc.descendants().filter(|n| n.is_element()) {
        if node.ancestors().take(65).count() > 64
            || matches!(
                node.tag_name().name(),
                "image" | "feImage" | "foreignObject"
            )
            || node
                .attributes()
                .any(|a| a.name() == "href" && !a.value().starts_with('#'))
        {
            return None;
        }
    }
    let opts = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_xmltree(&doc, &opts).ok()?;
    let scale = EDGE as f32 / tree.size().width().max(tree.size().height());
    let size = tree.size().scale_by(scale)?.to_int_size();
    let mut pixmap = tiny_skia::Pixmap::new(size.width(), size.height())?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut pixels = pixmap.take();
    for px in pixels.as_chunks_mut::<4>().0 {
        let alpha = px[3] as u16;
        if alpha != 0 && alpha != 255 {
            for c in &mut px[..3] {
                *c = ((u16::from(*c) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    RgbaImage::from_raw(size.width(), size.height(), pixels)
}

fn raster(bytes: &[u8]) -> Option<RgbaImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    Some(
        if image.width().max(image.height()) > EDGE {
            image.thumbnail(EDGE, EDGE)
        } else {
            image
        }
        .into_rgba8(),
    )
}

pub struct Resolver {
    local: Local,
    directories: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    flatpak: Vec<PathBuf>,
}

impl Resolver {
    pub fn environment() -> Self {
        let local = Local::from_table(&read_mounts());
        let current = theme::current(&local);
        Self::new(
            local,
            data_dirs(),
            home().map(|h| h.join(".icons")),
            current.as_deref(),
        )
    }

    fn new(local: Local, data: Vec<PathBuf>, legacy: Option<PathBuf>, theme: Option<&str>) -> Self {
        let data: Vec<_> = data.into_iter().take(32).collect();
        let mut roots: Vec<_> = legacy
            .into_iter()
            .chain(data.iter().map(|d| d.join("icons")))
            .filter(|p| local.directory(p))
            .collect();
        let mut directories = theme::directories(&local, &roots, theme);
        roots.extend(
            data.iter()
                .map(|p| p.join("pixmaps"))
                .filter(|p| local.directory(p)),
        );
        directories.extend(roots.iter().cloned());
        let flatpak = data
            .iter()
            .filter_map(|p| {
                p.ends_with("flatpak/exports/share")
                    .then(|| p.parent()?.parent().map(|d| d.join("app")))
                    .flatten()
            })
            .collect();
        Self {
            local,
            directories,
            roots,
            flatpak,
        }
    }

    // Flatpak may link through current -> arch/branch and active -> deployment.
    // Resolve only these two directory aliases inside a single installation.
    fn linked_target(&self, path: &Path) -> Option<PathBuf> {
        if !self.local.allows(path) {
            return None;
        }
        if self.roots.iter().any(|p| path.starts_with(p)) {
            return Some(path.to_owned());
        }
        let (root, mut parts) = self
            .flatpak
            .iter()
            .find_map(|root| Some((root, path.strip_prefix(root).ok()?.components())))?;
        let app = root.join(parts.next()?);
        let alias = |parent: &Path, name: &str, depth: usize| {
            let link = parent.join(name);
            if !self.local.directory(parent) || !self.local.allows(&link) {
                return None;
            }
            let target = std::fs::read_link(link).ok()?;
            (target.components().count() == depth
                && target
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_))))
            .then(|| parent.join(target))
        };
        let arch = parts.next()?;
        let branch = if arch.as_os_str() == "current" {
            alias(&app, "current", 2)?
        } else {
            app.join(arch).join(parts.next()?)
        };
        let version = parts.next()?;
        let deployed = if version.as_os_str() == "active" {
            alias(&branch, "active", 1)?
        } else {
            branch.join(version)
        };
        let tail = parts.as_path();
        (tail.starts_with("export/share/icons") || tail.starts_with("files/share/icons"))
            .then(|| deployed.join(tail))
    }

    fn decode(&self, path: &Path, depth: u8) -> Result<RgbaImage, Failure> {
        let kind = format(path).ok_or(Failure::Invalid)?;
        if kind == "xpm" {
            return Err(Failure::Invalid);
        }
        if let Ok(link) = std::fs::read_link(path) {
            if depth == 0 || self.linked_target(path).is_none() {
                return Err(Failure::Unreadable);
            }
            let target = normalize_link(path, &link).ok_or(Failure::Unreadable)?;
            let target = self.linked_target(&target).ok_or(Failure::Unreadable)?;
            if !self.local.allows(&target)
                || !target.parent().is_some_and(|dir| self.local.directory(dir))
            {
                return Err(Failure::Unreadable);
            }
            return self.decode(&target, depth - 1);
        }
        let vector = kind == "svg";
        let bytes = read(path, if vector { 512 * 1024 } else { 4 * 1024 * 1024 })
            .map_err(|_| Failure::Unreadable)?;
        (if vector { svg(&bytes) } else { raster(&bytes) })
            .filter(|img| img.pixels().any(|p| p[3] != 0))
            .ok_or(Failure::Invalid)
    }

    pub fn load(&self, name: &str, steam: bool) -> Result<RgbaImage, Failure> {
        let mut failure = Failure::MissingSource;
        let mut attempts = 0;
        let mut probe = |path: &Path, absolute: bool| {
            failure = failure.max(Failure::NotFound);
            if !self.local.allows(path)
                || (absolute && !path.parent().is_some_and(|p| self.local.directory(p)))
            {
                failure = failure.max(Failure::Unreadable);
                return None;
            }
            if attempts >= 24 {
                return Some(Err(failure));
            }
            if let Err(e) = path.symlink_metadata() {
                if e.kind() != io::ErrorKind::NotFound {
                    failure = failure.max(Failure::Unreadable);
                }
                return None;
            }
            if format(path) == Some("xpm") {
                failure = Failure::Invalid;
                return None;
            }
            attempts += 1;
            match self.decode(path, 12) {
                Ok(img) => Some(Ok(img)),
                Err(e) => {
                    failure = failure.max(e);
                    None
                }
            }
        };
        let mut names = vec![name];
        if steam {
            for alias in ["steam", "com.valvesoftware.Steam"] {
                if name != alias {
                    names.push(alias);
                }
            }
        }
        let mut symbolic = Vec::new();
        for name in names {
            let path = Path::new(name);
            if local_path(path) && format(path).is_some() {
                if let Some(result) = probe(path, true) {
                    return result;
                }
            } else if leaf(name) {
                let mut files = Vec::new();
                let base = if format(path).is_some() {
                    files.push(name.to_owned());
                    path.file_stem().unwrap().to_str().unwrap()
                } else {
                    name
                };
                if !base.ends_with("-symbolic") {
                    symbolic.push(format!("{base}-symbolic.svg"));
                }
                for ext in ["png", "svg"] {
                    let file = format!("{base}.{ext}");
                    if file != name {
                        files.push(file);
                    }
                }
                for dir in &self.directories {
                    for file in &files {
                        if let Some(result) = probe(&dir.join(file), false) {
                            return result;
                        }
                    }
                }
            }
        }
        for file in symbolic {
            for dir in &self.directories {
                if let Some(result) = probe(&dir.join(&file), false) {
                    return result;
                }
            }
        }
        Err(failure)
    }
}

fn normalize_link(path: &Path, link: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut target = path.parent()?.to_owned();
    for part in link.components() {
        match part {
            Component::RootDir => target = PathBuf::from("/"),
            Component::Normal(name) => target.push(name),
            Component::ParentDir => {
                if !target.pop() {
                    return None;
                }
            }
            Component::CurDir => (),
            Component::Prefix(_) => return None,
        }
    }
    Some(target)
}
