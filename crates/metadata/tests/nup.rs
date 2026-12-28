#[path = "../../../tests/fixtures/nup.rs"]
mod nup;

use nup::{fixture, tlv};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Cursor, Seek, Write};
use wdeck_metadata::{inspect_nup_file, nup_title_id, ImageSource, MetadataError};

const ID: u64 = 0x1234_5678_9abc_def0;

fn input(bytes: &[u8]) -> File {
    let mut f = tempfile::tempfile().unwrap();
    f.write_all(bytes).unwrap();
    f
}

fn local(tag: &str, bytes: &[u8]) -> Vec<u8> {
    let mut data = vec![tag.len() as u8];
    data.extend(tag.as_bytes());
    data.extend((bytes.len() as u32).to_le_bytes());
    data.extend(bytes);
    data
}

#[test]
fn default_title_wins_over_translations_and_icons_keep_their_own_locale() {
    let cache = tempfile::tempdir().unwrap();
    let mut image = Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(7, 7)
        .write_to(&mut image, image::ImageFormat::Png)
        .unwrap();
    let mut translated_icon = Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(8, 8)
        .write_to(&mut translated_icon, image::ImageFormat::Png)
        .unwrap();
    let data = fixture(
        ID,
        &[1, 0, 2],
        &[
            tlv(3, image.get_ref()),
            tlv(6, b"Publisher \nExtra"),
            tlv(0x8001, b"ignore"),
            tlv(
                9,
                &[
                    local("en-us", b"English"),
                    local("zh-Hans", "本地标题".as_bytes()),
                ]
                .concat(),
            ),
            tlv(5, "原作の名前".as_bytes()),
            tlv(10, &local("zh", translated_icon.get_ref())),
        ]
        .concat(),
    );
    let mut file = input(&data);
    let offset = file.stream_position().unwrap();
    assert_eq!(nup_title_id(&file), Ok(ID));
    assert_eq!(offset, file.stream_position().unwrap());
    let evidence = inspect_nup_file(file, Some(cache.path())).unwrap();
    assert_eq!(evidence.native_id, ID);
    assert_eq!(evidence.title.as_deref(), Some("原作の名前"));
    assert_eq!(evidence.aliases, ["English", "本地标题"]);
    assert_eq!(evidence.publisher.as_deref(), Some("Publisher Extra"));
    let icon = evidence.icon.unwrap();
    assert_eq!(icon.source, ImageSource::Local);
    assert_eq!((icon.width, icon.height), (8, 8));
    assert!(icon.original.is_file() && icon.thumbnail.is_file());
}

#[test]
fn missing_or_unusable_defaults_preserve_localized_order_and_unique_aliases() {
    let names = tlv(
        9,
        &[
            local("fr", b"   "),
            local("ja", "星の船".as_bytes()),
            local("zh-CN", "星之船".as_bytes()),
            local("ja", "星の船".as_bytes()),
            local("en", b"Starship"),
            local("zh-Hans", "星之船".as_bytes()),
        ]
        .concat(),
    );
    for default in [vec![], tlv(5, b"  "), tlv(5, &[0xff])] {
        let data = fixture(ID, &[0], &[default, names.clone()].concat());
        let evidence = inspect_nup_file(input(&data), None).unwrap();
        assert_eq!(evidence.title.as_deref(), Some("星の船"));
        assert_eq!(evidence.aliases, ["星之船", "Starship"]);
    }
}

#[test]
fn missing_or_unreadable_optional_images_do_not_hide_the_base() {
    for meta in [vec![], tlv(3, b"unsupported"), tlv(9, b"\x0a\x01")] {
        let evidence = inspect_nup_file(input(&fixture(ID, &[0], &meta)), None).unwrap();
        assert_eq!(evidence.native_id, ID);
        assert_eq!(evidence.title, None);
        assert_eq!(evidence.icon, None);
    }
}

#[test]
fn invalid_package_sets_are_never_promoted_to_games() {
    for kinds in [&[1][..], &[2], &[1, 2]] {
        assert_eq!(
            nup_title_id(&input(&fixture(ID, kinds, &[]))),
            Err(MetadataError::MissingNupBase)
        );
    }
    for kinds in [&[0, 0][..], &[5], &[0, 3], &[4], &[]] {
        assert_eq!(
            nup_title_id(&input(&fixture(ID, kinds, &[]))),
            Err(MetadataError::InvalidNup)
        );
    }
    assert!(nup_title_id(&input(&fixture(0, &[0], &[]))).is_err());
}

fn refresh(bytes: &mut [u8]) {
    let len = field(bytes, 16) as usize;
    let hash = Sha256::digest(&bytes[128..128 + len]);
    bytes[24..56].copy_from_slice(&hash);
}

#[test]
fn bounded_tables_reject_invalid_offsets_cycles_and_corrupt_digests() {
    let example = fixture(ID, &[0], &tlv(5, b"Demo"));
    for cut in [0, 4, 32, 127, 129, example.len() - 1] {
        assert!(nup_title_id(&input(&example[..cut])).is_err());
    }
    for pos in [
        0, 8, 16, 24, 56, 64, 72, 76, 128, 132, 136, 144, 152, 160, 184, 208, 216, 248, 252, 268,
        280, 288, 328, 329, 344,
    ] {
        let mut broken = example.clone();
        broken[pos] ^= 255;
        if pos >= 128 {
            refresh(&mut broken);
        }
        assert!(nup_title_id(&input(&broken)).is_err(), "offset {pos}");
    }
    let mut cycle = example;
    cycle[344..348].fill(0);
    refresh(&mut cycle);
    assert_eq!(nup_title_id(&input(&cycle)), Err(MetadataError::InvalidNup));
}

#[test]
fn shared_extents_must_describe_identical_content() {
    let mut sample = fixture(ID, &[0, 2], &[]);
    assert_eq!(nup_title_id(&input(&sample)), Ok(ID));
    sample[128 + 48 + 2 * 88 + 32] ^= 1;
    refresh(&mut sample);
    assert_eq!(
        nup_title_id(&input(&sample)),
        Err(MetadataError::InvalidNup)
    );
}

const FIRST_META: usize = 128 + 48 + 32;
const SECOND_META: usize = FIRST_META + 64;
const FIRST_FILE: usize = 128 + 48 + 2 * 88;

fn field(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn put(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

// Keep both files shared, with a gap after the blob boundary so a crossing
// metadata block can be rejected independently of any file overlap.
fn split_metadata() -> Vec<u8> {
    let mut data = fixture(ID, &[0, 2], &[]);
    let start = field(&data, 56);
    let blob = start + 32;
    let mut gap = [0; 48];
    for (i, title) in [b"Base", b"Pack"].into_iter().enumerate() {
        let meta = tlv(5, title);
        gap[i * 16..i * 16 + meta.len()].copy_from_slice(&meta);
        let offset = FIRST_META + i * 64;
        put(&mut data, offset, start + i as u64 * 16);
        data[offset + 8..offset + 12].copy_from_slice(&(meta.len() as u32).to_le_bytes());
        put(&mut data, FIRST_FILE + i * 80 + 16, blob + 16);
    }
    data.splice(start as usize..start as usize, gap);
    let len = data.len() as u64;
    put(&mut data, 56, blob);
    put(&mut data, 64, len);
    refresh(&mut data);
    data
}

fn assert_invalid(bytes: &[u8]) {
    assert_eq!(nup_title_id(&input(bytes)), Err(MetadataError::InvalidNup));
    assert_eq!(
        inspect_nup_file(input(bytes), None),
        Err(MetadataError::InvalidNup)
    );
}

#[test]
fn both_metadata_regions_work_with_and_without_toc_padding() {
    for mut data in [fixture(ID, &[0], &tlv(5, b"Base")), split_metadata()] {
        let len = field(&data, 16);
        for size in [len, len.next_multiple_of(16)] {
            put(&mut data, 16, size);
            refresh(&mut data);
            assert_eq!(nup_title_id(&input(&data)), Ok(ID));
            let evidence = inspect_nup_file(input(&data), None).unwrap();
            assert_eq!(evidence.native_id, ID);
            assert_eq!(evidence.title.as_deref(), Some("Base"));
        }
    }
}

#[test]
fn toc_padding_must_be_exact_zero_and_included_in_the_digest() {
    let mut data = split_metadata();
    let len = field(&data, 16);
    let aligned = len.next_multiple_of(16);
    put(&mut data, 16, aligned);
    assert_invalid(&data); // digest covers only the unpadded TOC
    data[128 + len as usize] = 1;
    refresh(&mut data);
    assert_invalid(&data);
    data[128 + len as usize] = 0;
    for pool in [u64::MAX - field(&data, 160), u64::MAX] {
        let mut overflow = data.clone();
        put(&mut overflow, 152, pool);
        refresh(&mut overflow);
        assert_invalid(&overflow);
    }
    let mut bad_name = data.clone();
    bad_name[FIRST_FILE + 4] += 1; // file name extends one byte into padding
    refresh(&mut bad_name);
    assert_invalid(&bad_name);
    // Free the first metadata slot so even a full extra alignment unit fits.
    data[FIRST_META..FIRST_META + 12].fill(0);
    let start = 128 + aligned as usize;
    data[start..start + 16].fill(0);
    for size in [len + 1, aligned + 16] {
        put(&mut data, 16, size);
        refresh(&mut data);
        assert_invalid(&data);
    }
}

#[test]
fn metadata_extents_respect_toc_blob_and_file_boundaries() {
    let mut data = split_metadata();
    let toc_end = 128 + field(&data, 16).next_multiple_of(16);
    let blob = field(&data, 56);
    let eof = data.len() as u64;
    put(&mut data, 16, toc_end - 128);
    for offset in [blob - 12, blob, blob + 4] {
        put(&mut data, SECOND_META, offset);
        refresh(&mut data);
        assert_eq!(nup_title_id(&input(&data)), Ok(ID));
    }
    for offset in [
        0,
        toc_end - 12, // ends at first metadata, without touching it
        toc_end,
        toc_end + 11,
        blob - 11,
        blob + 5,
        eof, // past the file without overlapping the final extent
        u64::MAX,
    ] {
        put(&mut data, SECOND_META, offset);
        refresh(&mut data);
        assert_invalid(&data);
    }
    data[SECOND_META + 8..SECOND_META + 12].fill(0);
    for offset in [0, toc_end, blob, eof] {
        put(&mut data, SECOND_META, offset);
        refresh(&mut data);
        assert_eq!(nup_title_id(&input(&data)), Ok(ID));
    }
    for offset in [toc_end - 1, eof + 1] {
        put(&mut data, SECOND_META, offset);
        refresh(&mut data);
        assert_invalid(&data);
    }
}
