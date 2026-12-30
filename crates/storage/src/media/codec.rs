use super::*;
use image::{codecs::jpeg::JpegEncoder, ImageFormat, ImageReader, Limits};
use std::io::{Cursor, Seek};

const MAX_SOURCE: u64 = 64 * 1024 * 1024;
const MAX_PIXELS: u64 = 16_777_216;
const XMP_KEY: &[u8] = b"XML:com.adobe.xmp\0";
const APP1: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

pub(super) fn encode(
    png: &Path,
    shot: Shot,
    format: Format,
    cancel: &Cancellation,
    output: &mut File,
) -> Result<Metadata> {
    cancel.check()?;
    let (parent, leaf) = Dir::follow_parent(png)?;
    parent.check_private()?;
    let source = regular(&parent, leaf.to_str().context("invalid capture name")?)?;
    let meta = source.metadata()?;
    ensure!(
        (1..=MAX_SOURCE).contains(&meta.len()),
        "invalid capture size"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&source).take(MAX_SOURCE + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == meta.len() && Stamp::of(&meta) == Stamp::of(&source.metadata()?),
        "capture changed"
    );
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    let reader = || {
        let mut reader = ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Png);
        reader.limits(limits.clone());
        reader
    };
    let (width, height) = reader().into_dimensions()?;
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "too many capture pixels"
    );
    let record = Metadata {
        version: 1,
        uuid: Uuid::new_v4(),
        kind: Kind::Image,
        width,
        height,
        shot,
    };
    let xml = xmp(&record.shot)?;
    cancel.check()?;
    let decoded = reader().decode()?;
    cancel.check()?;
    match format {
        Format::Png => {
            drop(decoded);
            png_with_xmp(&bytes, xml.as_bytes(), output)?;
        }
        Format::Jpeg(quality) => {
            ensure!((1..=100).contains(&quality), "invalid JPEG quality");
            let mut jpeg = Vec::new();
            let rgb = decoded.into_rgb8();
            JpegEncoder::new_with_quality(&mut jpeg, quality).encode(
                rgb.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgb8,
            )?;
            // Keep the JFIF APP0 segment first.
            let split = if jpeg.get(2..4) == Some(&[0xff, 0xe0]) {
                4 + usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]))
            } else {
                2
            };
            let size = u16::try_from(2 + APP1.len() + xml.len())?;
            output.write_all(&jpeg[..split])?;
            output.write_all(&[0xff, 0xe1])?;
            output.write_all(&size.to_be_bytes())?;
            output.write_all(APP1)?;
            output.write_all(xml.as_bytes())?;
            output.write_all(&jpeg[split..])?;
        }
    }
    output.sync_all()?;
    output.rewind()?;
    cancel.check()?;
    Ok(record)
}

// Insert an uncompressed international text chunk without converting the
// source's sample depth, colour profile, gamma, alpha or orientation.
fn png_with_xmp(bytes: &[u8], xml: &[u8], out: &mut File) -> Result<()> {
    let mut data = Vec::from(b"iTXt".as_slice());
    data.extend_from_slice(XMP_KEY);
    data.extend_from_slice(&[0; 4]);
    data.extend_from_slice(xml);
    let mut crc = !0u32;
    for &byte in &data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    let mut offset = 8;
    let mut inserted = false;
    let mut chunks = 0;
    while let Some(header) = bytes.get(offset..offset + 8) {
        let len = u32::from_be_bytes(header[..4].try_into()?) as usize;
        let end = offset + 12 + len;
        chunks += 1;
        ensure!(end <= bytes.len() && chunks <= 65_536, "invalid PNG chunk");
        let kind = &header[4..];
        ensure!(
            kind != b"acTL"
                && !(matches!(kind, b"iTXt" | b"tEXt" | b"zTXt")
                    && bytes[offset + 8..end - 4].starts_with(XMP_KEY)),
            "ambiguous PNG metadata"
        );
        if !inserted && kind == b"IDAT" {
            out.write_all(&bytes[..offset])?;
            out.write_all(&u32::try_from(data.len() - 4)?.to_be_bytes())?;
            out.write_all(&data)?;
            out.write_all(&(!crc).to_be_bytes())?;
            out.write_all(&bytes[offset..])?;
            inserted = true;
        }
        if kind == b"IEND" {
            ensure!(
                inserted
                    && end == bytes.len()
                    && len == 0
                    && bytes[end - 4..] == [0xae, 0x42, 0x60, 0x82],
                "invalid PNG end"
            );
            return Ok(());
        }
        offset = end;
    }
    anyhow::bail!("missing PNG end")
}

fn xml(value: &str) -> Result<String> {
    ensure!(
        !value.is_empty()
            && value.len() <= 1024
            && !value
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}')),
        "invalid capture metadata"
    );
    Ok(value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;"))
}

fn xmp(shot: &Shot) -> Result<String> {
    ensure!(
        (0..=253402300799999).contains(&shot.captured_ms),
        "invalid capture time"
    );
    let seconds = shot.captured_ms / 1000;
    let mut date = std::mem::MaybeUninit::<libc::tm>::uninit();
    // gmtime_r fills the caller-owned structure on success.
    ensure!(
        !unsafe { libc::gmtime_r(&seconds, date.as_mut_ptr()) }.is_null(),
        "invalid capture date"
    );
    let date = unsafe { date.assume_init() };
    let utc = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        date.tm_year + 1900,
        date.tm_mon + 1,
        date.tm_mday,
        date.tm_hour,
        date.tm_min,
        date.tm_sec,
        shot.captured_ms % 1000
    );
    let mut attributes = match &shot.game {
        Some(game) => format!("wd:source=\"game\" wd:title=\"{}\"", xml(&game.title)?),
        None => "wd:source=\"system\"".to_owned(),
    };
    if let Some(game) = &shot.game {
        for (key, value) in [("platform", &game.platform), ("gameId", &game.game_id)] {
            if let Some(value) = value {
                attributes += &format!(" wd:{key}=\"{}\"", xml(value)?);
            }
        }
    }
    Ok(format!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:wd="urn:wdeck:capture:1" xmp:CreateDate="{utc}" wd:capturedMs="{}" {attributes}/></rdf:RDF></x:xmpmeta>"#,
        shot.captured_ms
    ))
}
