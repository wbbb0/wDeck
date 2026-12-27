//! Read one row from a generated immutable dictionary. The data consists of
//! "WDI1", a row count, count+1 relative u32 offsets and tab-separated UTF-8.
//! Only the matched row is split; searching never materializes a word list.
use std::cmp::Ordering;

pub(super) const PINYIN: Table = Table(include_bytes!("../../../dictionaries/pinyin.wdict"));
pub(super) const JAPANESE: Table = Table(include_bytes!("../../../dictionaries/japanese.wdict"));

#[derive(Clone, Copy)]
pub(super) struct Table(&'static [u8]);

impl Table {
    fn u32(self, offset: usize) -> Option<usize> {
        Some(u32::from_le_bytes(
            self.0
                .get(offset..offset.checked_add(4)?)?
                .try_into()
                .ok()?,
        ) as usize)
    }
    fn rows(self) -> Option<usize> {
        if !self.0.starts_with(b"WDI1") {
            return None;
        }
        self.u32(4).filter(|&n| n < 1_000_000)
    }
    fn row(self, count: usize, index: usize) -> Option<(&'static str, &'static str)> {
        let data = self.0.get(12 + count * 4..)?;
        let lo = self.u32(8 + index * 4)?;
        let hi = self.u32(12 + index * 4)?;
        let bytes = data.get(lo..hi).filter(|row| row.len() <= 12800)?;
        std::str::from_utf8(bytes).ok()?.split_once('\t')
    }
    pub(super) fn lookup(self, key: &str) -> Option<&'static str> {
        let n = self.rows()?;
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (found, words) = self.row(n, mid)?;
            match found.cmp(key) {
                Ordering::Equal => return Some(words),
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_key_is_sorted_and_each_candidate_is_bounded() {
        for table in [PINYIN, JAPANESE] {
            let n = table.rows().unwrap();
            assert!(n > 20_000);
            let mut last = "";
            let mut total = 0;
            for i in 0..n {
                let (key, row) = table.row(n, i).unwrap();
                assert!(key > last);
                let mut count = 0;
                for value in row.split('\t') {
                    assert!(!value.is_empty() && value.chars().count() <= 12);
                    assert!(!value.chars().any(char::is_control));
                    count += 1;
                }
                assert!(count <= 256);
                last = key;
                total += count;
            }
            assert!(total >= 65_000);
        }
        for n in 0..40 {
            assert!(Table(&PINYIN.0[..n]).lookup("ni").is_none());
        }
        assert_eq!(Table(b"WDI1\xff\xff\xff\xff").lookup("a"), None);
        assert_eq!(
            Table(b"WDI1\x01\x00\x00\x00\xff\xff\xff\xff\x02\0\0\0ab").lookup("a"),
            None
        );
    }
}
