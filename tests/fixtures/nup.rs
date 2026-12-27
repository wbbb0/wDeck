//! A tiny synthetic NUP with one raw text file per package. No game data.
use sha2::{Digest, Sha256};

pub fn tlv(kind: u16, value: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::from(kind.to_le_bytes());
    bytes.extend([0; 2]);
    bytes.extend((value.len() as u32).to_le_bytes());
    bytes.extend(value);
    bytes
}

pub fn fixture(native_id: u64, kinds: &[u8], meta: &[u8]) -> Vec<u8> {
    let count = kinds.len();
    let pool = 48 + count * (64 + 24 + 80 + 4);
    let mut toc = vec![0u8; pool];
    let label = b"fixture.txt";
    toc.extend(label);
    let blob = (128 + toc.len()).next_multiple_of(16);
    let payload = b"synthetic";
    toc[..4].copy_from_slice(b"TOC\x01");
    toc[4..8].copy_from_slice(&(count as u32).to_le_bytes());
    for (i, n) in [count, count, pool, label.len()].into_iter().enumerate() {
        toc[8 + 8 * i..16 + 8 * i].copy_from_slice(&(n as u64).to_le_bytes());
    }
    let mut uuid = Sha256::new();
    for (index, kind) in kinds.iter().copied().enumerate() {
        let id = native_id + if kind == 2 { 1 } else { 0 };
        let pkg = 48 + index * 64;
        toc[pkg..pkg + 8].copy_from_slice(&id.to_le_bytes());
        toc[pkg + 8..pkg + 12].copy_from_slice(&(index as u32).to_le_bytes());
        toc[pkg + 12..pkg + 20].fill(255);
        toc[pkg + 24] = kind;
        toc[pkg + 25] = u8::from(kind == 1 && !kinds.contains(&0));
        uuid.update(id.to_le_bytes());
        uuid.update([0; 4]);
        uuid.update([kind]);
        if kind == 0 && !meta.is_empty() {
            let start = (blob + payload.len()) as u64;
            toc[pkg + 32..pkg + 40].copy_from_slice(&start.to_le_bytes());
            toc[pkg + 40..pkg + 44].copy_from_slice(&(meta.len() as u32).to_le_bytes());
        }
        let dir = 48 + count * 64 + index * 24;
        toc[dir + 8..dir + 12].copy_from_slice(&(index as u32).to_le_bytes());
        toc[dir + 12] = 1;
        let file = 48 + count * 88 + index * 80;
        toc[file + 4] = label.len() as u8;
        toc[file + 8] = payload.len() as u8;
        toc[file + 16..file + 24].copy_from_slice(&(blob as u64).to_le_bytes());
        toc[file + 24] = payload.len() as u8;
        toc[file + 32..file + 64].copy_from_slice(&Sha256::digest(payload));
        let child = pool - 4 * (count - index);
        toc[child..child + 4].copy_from_slice(&((count + index) as u32).to_le_bytes());
    }
    let mut result = vec![0u8; blob];
    result[0..8].copy_from_slice(b"NUP\x01\x80\0\x01\0");
    result[8] = 128;
    result[16..24].copy_from_slice(&(toc.len() as u64).to_le_bytes());
    result[24..56].copy_from_slice(&Sha256::digest(&toc));
    result[56..64].copy_from_slice(&(blob as u64).to_le_bytes());
    result[72..76].copy_from_slice(&(count as u32).to_le_bytes());
    result[80..96].copy_from_slice(&uuid.finalize()[..16]);
    result[128..128 + toc.len()].copy_from_slice(&toc);
    result.extend(payload);
    result.extend(meta);
    let len = result.len();
    result[64..72].copy_from_slice(&(len as u64).to_le_bytes());
    result
}
