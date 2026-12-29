use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use std::{collections::BTreeMap, fs, io::Cursor};
use wdeck_metadata::{cache_pe_icon, inspect_pe, inspect_pe_file, ImageSource, MetadataError};

fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn append_zeros(bytes: &mut Vec<u8>, amount: usize) -> usize {
    let offset = bytes.len();
    bytes.resize(offset + amount, 0);
    offset
}

fn align(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

fn png(size: u32) -> Vec<u8> {
    let mut image = RgbaImage::from_pixel(size, size, Rgba([41, 126, 39, 255]));
    image.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image)
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

fn dib24() -> Vec<u8> {
    let width = 24;
    let height = 24;
    let mut bytes = vec![0; 40 + width * height * 3 + height * 4];
    put32(&mut bytes, 0, 40);
    put32(&mut bytes, 4, width as u32);
    put32(&mut bytes, 8, height as u32 * 2);
    put16(&mut bytes, 12, 1);
    put16(&mut bytes, 14, 24);
    bytes[40..40 + width * height * 3].fill(170);
    bytes[40 + width * height * 3] = 0x80;
    bytes
}

fn group(entries: &[(u16, u16, u16, usize)]) -> Vec<u8> {
    let mut bytes = vec![0; 6 + 14 * entries.len()];
    put16(&mut bytes, 2, 1);
    put16(&mut bytes, 4, entries.len() as u16);
    for (index, &(id, size, depth, length)) in entries.iter().enumerate() {
        let base = 6 + 14 * index;
        bytes[base] = size as u8;
        bytes[base + 1] = size as u8;
        put16(&mut bytes, base + 4, 1);
        put16(&mut bytes, base + 6, depth);
        put32(&mut bytes, base + 8, length as u32);
        put16(&mut bytes, base + 12, id);
    }
    bytes
}

fn version_block(key: &str, value: &[u8], is_string: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = vec![0; 6];
    for char in key.encode_utf16().chain([0]) {
        bytes.extend_from_slice(&char.to_le_bytes());
    }
    align(&mut bytes);
    bytes.extend_from_slice(value);
    for child in children {
        align(&mut bytes);
        bytes.extend_from_slice(child);
    }
    let byte_count = bytes.len() as u16;
    put16(&mut bytes, 0, byte_count);
    put16(
        &mut bytes,
        2,
        if is_string {
            value.len() / 2
        } else {
            value.len()
        } as u16,
    );
    put16(&mut bytes, 4, u16::from(is_string));
    bytes
}

fn version_leaf(key: &str, value: &str) -> Vec<u8> {
    let bytes = value
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    version_block(key, &bytes, true, &[])
}

fn version_resource() -> Vec<u8> {
    let jp = version_block(
        "041104b0",
        &[],
        true,
        &[
            version_leaf("ProductName", "海底の物語"),
            version_leaf("CompanyName", "自作テスト"),
            version_leaf("FileDescription", "   物語   エンジン   "),
        ],
    );
    let en = version_block(
        "040904b0",
        &[],
        true,
        &[
            version_leaf("ProductName", "Story under the sea"),
            version_leaf("InternalName", "wdeckSynthetic"),
        ],
    );
    let info = version_block("StringFileInfo", &[], true, &[jp, en]);
    version_block("VS_VERSION_INFO", &[0; 52], false, &[info])
}

type ResourceTree = BTreeMap<u16, BTreeMap<u16, BTreeMap<u16, Vec<u8>>>>;

fn build_pe(tree: ResourceTree, plus: bool) -> Vec<u8> {
    const BASE_RVA: u32 = 4096;
    const RAW_OFFSET: usize = 512;
    const DIRECTORY: u32 = 0x8000_0000;
    let mut rsrc = vec![0; 16 + 8 * tree.len()];
    put16(&mut rsrc, 14, tree.len() as u16);
    for (type_index, (type_id, names)) in tree.into_iter().enumerate() {
        let names_offset = append_zeros(&mut rsrc, 16 + 8 * names.len());
        put32(&mut rsrc, 16 + 8 * type_index, u32::from(type_id));
        put32(
            &mut rsrc,
            20 + 8 * type_index,
            DIRECTORY | names_offset as u32,
        );
        put16(&mut rsrc, names_offset + 14, names.len() as u16);
        for (name_index, (name_id, languages)) in names.into_iter().enumerate() {
            let languages_offset = append_zeros(&mut rsrc, 16 + 8 * languages.len());
            put32(
                &mut rsrc,
                names_offset + 16 + 8 * name_index,
                u32::from(name_id),
            );
            put32(
                &mut rsrc,
                names_offset + 20 + 8 * name_index,
                DIRECTORY | languages_offset as u32,
            );
            put16(&mut rsrc, languages_offset + 14, languages.len() as u16);
            for (lang_index, (language, data)) in languages.into_iter().enumerate() {
                let leaf = append_zeros(&mut rsrc, 16);
                let payload = rsrc.len();
                rsrc.extend_from_slice(&data);
                align(&mut rsrc);
                put32(
                    &mut rsrc,
                    languages_offset + 16 + 8 * lang_index,
                    u32::from(language),
                );
                put32(
                    &mut rsrc,
                    languages_offset + 20 + 8 * lang_index,
                    leaf as u32,
                );
                put32(&mut rsrc, leaf, BASE_RVA + payload as u32);
                put32(&mut rsrc, leaf + 4, data.len() as u32);
            }
        }
    }
    let mut file = vec![0; RAW_OFFSET];
    file[..2].copy_from_slice(b"MZ");
    put32(&mut file, 60, 64);
    file[64..68].copy_from_slice(b"PE\0\0");
    put16(&mut file, 68, if plus { 0x8664 } else { 0x14c });
    put16(&mut file, 70, 1);
    let optional_size = if plus { 240 } else { 224 };
    put16(&mut file, 84, optional_size as u16);
    put16(&mut file, 88, if plus { 0x20b } else { 0x10b });
    let data_directory = 88 + if plus { 112 } else { 96 };
    put32(&mut file, data_directory - 4, 16);
    put32(&mut file, data_directory + 16, BASE_RVA);
    put32(&mut file, data_directory + 20, rsrc.len() as u32);
    let section = 88 + optional_size;
    file[section..section + 5].copy_from_slice(b".rsrc");
    put32(&mut file, section + 8, rsrc.len() as u32);
    put32(&mut file, section + 12, BASE_RVA);
    put32(&mut file, section + 16, rsrc.len() as u32);
    put32(&mut file, section + 20, RAW_OFFSET as u32);
    file.extend_from_slice(&rsrc);
    file
}

fn fixture(plus: bool) -> Vec<u8> {
    let small = png(16);
    let bitmap = dib24();
    let large = png(256);
    let groups = [
        (
            101,
            [(
                0x0411,
                group(&[(1, 16, 32, small.len()), (2, 24, 24, bitmap.len())]),
            )]
            .into(),
        ),
        (
            202,
            [(
                0x0409,
                group(&[(3, 256, 32, large.len()), (1, 17, 32, small.len())]),
            )]
            .into(),
        ),
    ]
    .into();
    let icons = [
        (1, [(0x0411, small)].into()),
        (2, [(0, bitmap)].into()),
        (3, [(0x0409, large)].into()),
    ]
    .into();
    build_pe(
        [
            (3, icons),
            (14, groups),
            (16, [(1, [(0x0411, version_resource())].into())].into()),
        ]
        .into(),
        plus,
    )
}

#[test]
fn windows_pe32_and_pe32_plus_widgets_with_multiple_icon_groups() {
    for plus in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let exe = directory.path().join("synthetic.exe");
        fs::write(&exe, fixture(plus)).unwrap();
        let info = inspect_pe_file(fs::File::open(&exe).unwrap()).unwrap();
        assert_eq!(info.product_name.as_deref(), Some("海底の物語"));
        assert_eq!(info.company_name.as_deref(), Some("自作テスト"));
        assert_eq!(info.file_description.as_deref(), Some("物語 エンジン"));
        assert_eq!(info.versions[1].language, 0x0409);
        assert_eq!(info.icon_groups.len(), 2);
        assert_eq!(
            info.icon_groups[0]
                .frames
                .iter()
                .map(|frame| frame.width)
                .collect::<Vec<_>>(),
            [16, 24]
        );
        assert!(info.icon_groups[0]
            .frames
            .iter()
            .all(|frame| frame.has_transparency));
        assert_eq!(info.icon_groups[0].preferred_frame, 2);
        assert_eq!(info.icon_groups[1].frames[0].width, 256);
        assert_eq!(info.icon_groups[1].frames.len(), 1);
        assert_eq!(
            cache_pe_icon(&exe, "202", 0x0409, 1, directory.path()).unwrap_err(),
            MetadataError::IconUnavailable
        );
        let image = cache_pe_icon(&exe, "101", 0x0411, 2, directory.path()).unwrap();
        assert_eq!((image.width, image.height), (24, 24));
        assert_eq!(
            image.source,
            ImageSource::PeIcon {
                group_id: "101".into(),
                language: 0x0411,
                frame_id: 2
            }
        );
        assert!(image.original.is_file() && image.thumbnail.is_file());
    }
}

#[test]
fn truncated_and_oversized_resource_regions_fail_with_sanitized_errors() {
    let directory = tempfile::tempdir().unwrap();
    let exe = directory.path().join("private.exe");
    let mut bytes = fixture(false);
    fs::write(&exe, &bytes[..64]).unwrap();
    assert_eq!(inspect_pe(&exe).unwrap_err(), MetadataError::InvalidPe);
    put32(&mut bytes, 88 + 96 + 20, 30 * 1024 * 1024);
    fs::write(&exe, bytes).unwrap();
    let error = inspect_pe(&exe).unwrap_err();
    assert_eq!(
        error,
        MetadataError::PeLimit(wdeck_metadata::PeLimit::Resources(30 * 1024 * 1024))
    );
    assert!(!error.to_string().contains("private.exe"));
}

#[test]
fn an_oversized_frame_does_not_hide_other_sizes_and_evidence_survives_a_copy() {
    use wdeck_metadata::PeLimit;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("run.exe");
    let copy = dir.path().join("copy.exe");
    let small = png(16);
    let big = vec![0u8; 2 * 1024 * 1024 + 1];
    let mut frames = vec![(1, 16, 32, small.len()), (2, 24, 32, big.len())];
    frames.resize(65, frames[0]);
    let bytes = build_pe(
        [
            (3, [(1, [(0, small)].into()), (2, [(0, big)].into())].into()),
            (14, [(1, [(0, group(&frames))].into())].into()),
        ]
        .into(),
        false,
    );
    fs::write(&source, &bytes).unwrap();
    let pe = inspect_pe(&source).unwrap();
    assert!(pe.icon_limits.contains(&PeLimit::GroupFrames(65)));
    assert!(pe
        .icon_limits
        .contains(&PeLimit::Frame(2 * 1024 * 1024 + 1)));
    assert_eq!(pe.icon_groups[0].frames.len(), 1);
    cache_pe_icon(&source, "1", 0, 1, dir.path()).unwrap();
    fs::copy(&source, &copy).unwrap();
    assert!(pe.matches_file(&fs::File::open(&copy).unwrap()));
    let mut changed = bytes;
    changed[512] ^= 1;
    fs::write(&copy, changed).unwrap();
    assert!(!pe.matches_file(&fs::File::open(&copy).unwrap()));
}

#[test]
fn file_limit_includes_four_gibibytes() {
    let mut file = tempfile::tempfile().unwrap();
    use std::io::Write;
    file.write_all(&fixture(false)).unwrap();
    file.set_len(wdeck_metadata::PE_INPUT_MAX).unwrap();
    inspect_pe_file(file.try_clone().unwrap()).unwrap();
    file.set_len(wdeck_metadata::PE_INPUT_MAX + 1).unwrap();
    assert_eq!(
        inspect_pe_file(file).unwrap_err(),
        MetadataError::PeLimit(wdeck_metadata::PeLimit::File(
            wdeck_metadata::PE_INPUT_MAX + 1
        ))
    );
}
