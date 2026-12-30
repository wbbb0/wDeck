//! Stored ZIP64 entries with streaming data descriptors. The central directory
//! is emitted only after every version-bound source has reached its exact size.
use super::*;
use std::{
    collections::BTreeSet,
    io::{self, SeekFrom},
    path::Path,
};

struct Batch(Vec<Download>);

pub(crate) fn archive(files: Vec<Download>) -> Result<Box<dyn Archive>> {
    if files.is_empty() || files.len() > 150_000 {
        return Err(Failure::Invalid);
    }
    let mut names = BTreeSet::new();
    let mut total = 0usize;
    for file in &files {
        total = total.saturating_add(file.name.len());
        if total > 16 * 1024 * 1024 {
            return Err(Failure::Invalid);
        }
        let key = wdeck_storage::portable_path_key(Path::new(&file.name), 64)
            .map_err(|_| Failure::Invalid)?;
        if !names.insert(key) {
            return Err(Failure::Conflict("压缩包中有重名文件"));
        }
    }
    for path in &names {
        for (i, _) in path.match_indices('/') {
            if names.contains(&path[..i]) {
                return Err(Failure::Conflict("文件名与目录冲突"));
            }
        }
    }
    Ok(Box::new(Batch(files)))
}

// UTF-8 names, descriptor, store, DOS date 1980-01-01.
fn entry(
    out: &mut dyn Write,
    name: &str,
    size: u64,
    central: Option<(u32, u64)>,
) -> io::Result<()> {
    let u16s = |v: u16| v.to_le_bytes();
    let u32s = |v: u32| v.to_le_bytes();
    if central.is_some() {
        out.write_all(&u32s(0x02014b50))?;
        out.write_all(&u16s(45))?;
    } else {
        out.write_all(&u32s(0x04034b50))?;
    }
    for n in [45, 0x0808, 0, 0, 33] {
        out.write_all(&u16s(n))?
    }
    out.write_all(&u32s(central.map_or(0, |c| c.0)))?;
    out.write_all(&[0xff; 8])?;
    out.write_all(&u16s(name.len() as u16))?;
    let extra = if central.is_some() { 24 } else { 16 };
    out.write_all(&u16s(extra + 4))?;
    if central.is_some() {
        out.write_all(&[0; 10])?;
        out.write_all(&[0xff; 4])?;
    }
    out.write_all(name.as_bytes())?;
    out.write_all(&u16s(1))?;
    out.write_all(&u16s(extra))?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(&size.to_le_bytes())?;
    if let Some((_, offset)) = central {
        out.write_all(&offset.to_le_bytes())?
    }
    Ok(())
}

impl Archive for Batch {
    fn write(self: Box<Self>, out: &mut dyn Write) -> io::Result<()> {
        let mut buf = vec![0; 128 * 1024];
        let mut directory = Vec::new();
        let count = self.0.len() as u64;
        let mut offset = 0u64;
        for mut file in self.0 {
            file.reader.seek(SeekFrom::Start(0))?;
            entry(out, &file.name, file.len, None)?;
            let mut crc = crc32fast::Hasher::new();
            let mut remaining = file.len;
            while remaining > 0 {
                let len = remaining.min(buf.len() as u64) as usize;
                file.reader.read_exact(&mut buf[..len])?;
                crc.update(&buf[..len]);
                out.write_all(&buf[..len])?;
                remaining -= len as u64;
            }
            if file.reader.read(&mut buf[..1])? != 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let crc = crc.finalize();
            out.write_all(&0x08074b50u32.to_le_bytes())?;
            out.write_all(&crc.to_le_bytes())?;
            out.write_all(&file.len.to_le_bytes())?;
            out.write_all(&file.len.to_le_bytes())?;
            entry(&mut directory, &file.name, file.len, Some((crc, offset)))?;
            offset = offset
                .checked_add(30 + 20 + file.name.len() as u64 + 24)
                .and_then(|o| o.checked_add(file.len))
                .ok_or(io::ErrorKind::InvalidData)?;
        }
        let size = directory.len() as u64;
        let locator = offset.checked_add(size).ok_or(io::ErrorKind::InvalidData)?;
        out.write_all(&directory)?;
        out.write_all(&0x06064b50u32.to_le_bytes())?;
        out.write_all(&44u64.to_le_bytes())?;
        out.write_all(&[45, 0, 45, 0])?;
        out.write_all(&[0; 8])?;
        for value in [count, count, size, offset] {
            out.write_all(&value.to_le_bytes())?
        }
        out.write_all(&0x07064b50u32.to_le_bytes())?;
        out.write_all(&[0; 4])?;
        out.write_all(&locator.to_le_bytes())?;
        out.write_all(&1u32.to_le_bytes())?;
        out.write_all(&0x06054b50u32.to_le_bytes())?;
        out.write_all(&[0; 4])?;
        out.write_all(&[0xff; 12])?;
        out.write_all(&[0; 2])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn data(name: &str, len: u64) -> Download {
        Download {
            name: name.into(),
            content: None,
            len,
            reader: Box::new(io::Cursor::new(vec![7; 4])),
        }
    }
    #[test]
    fn descriptors_and_offsets_are_readable_by_an_independent_decoder() {
        let mut output = tempfile::NamedTempFile::new().unwrap();
        archive(vec![data("一/a", 4), data("b", 4)])
            .unwrap()
            .write(&mut output)
            .unwrap();
        output.flush().unwrap();
        assert!(std::process::Command::new("python3").args(["-IB","-c",
            "import zipfile,sys;z=zipfile.ZipFile(sys.argv[1]);assert z.namelist()==['一/a','b'] and z.testzip() is None and z.read('b')==bytes([7]*4)"])
            .arg(output.path()).status().unwrap().success());
    }

    #[test]
    fn ambiguous_and_changed_sources_cannot_complete() {
        for other in ["A", "a/sub", "../b"] {
            assert!(archive(vec![data("a", 4), data(other, 4)]).is_err());
        }
        for len in [0, 3, 5, 4294967297] {
            assert!(archive(vec![data("a", len)])
                .unwrap()
                .write(&mut Vec::new())
                .is_err());
        }
    }
}
