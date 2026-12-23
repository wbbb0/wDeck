use std::collections::BTreeMap;

#[derive(Debug)]
pub(crate) enum Value {
    Text(String),
    Map(Map),
}

pub(crate) type Map = BTreeMap<String, Value>;

impl Value {
    pub(crate) fn text(&self) -> Option<&str> {
        if let Self::Text(text) = self {
            Some(text)
        } else {
            None
        }
    }

    pub(crate) fn map(&self) -> Option<&Map> {
        if let Self::Map(map) = self {
            Some(map)
        } else {
            None
        }
    }
}

pub(crate) fn parse(bytes: &[u8]) -> Option<Map> {
    let data = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let mut parser = Parser { data, entries: 0 };
    parser.dictionary(0)
}

struct Parser<'a> {
    data: &'a [u8],
    entries: usize,
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        loop {
            let offset = self
                .data
                .iter()
                .position(|byte| !byte.is_ascii_whitespace())
                .unwrap_or(self.data.len());
            self.data = &self.data[offset..];
            let Some(comment) = self.data.strip_prefix(b"//") else {
                break;
            };
            let end = comment
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap_or(comment.len());
            self.data = &comment[end..];
        }
    }

    fn dictionary(&mut self, depth: usize) -> Option<Map> {
        if depth >= 12 {
            return None;
        }
        let mut entries = Map::new();
        loop {
            self.skip_space();
            let Some(first) = self.data.first() else {
                return (depth == 0).then_some(entries);
            };
            if *first == b'}' {
                self.data = &self.data[1..];
                return (depth > 0).then_some(entries);
            }
            self.entries += 1;
            if self.entries > 100_000 {
                return None;
            }
            let key = self.token()?.to_ascii_lowercase();
            self.skip_space();
            let value = if self.data.first() == Some(&b'{') {
                self.data = &self.data[1..];
                Value::Map(self.dictionary(depth + 1)?)
            } else {
                Value::Text(self.token()?)
            };
            if entries.insert(key, value).is_some() {
                return None;
            }
        }
    }

    fn token(&mut self) -> Option<String> {
        if let Some(mut data) = self.data.strip_prefix(b"\"") {
            let mut value = Vec::new();
            while let Some((&next, remainder)) = data.split_first() {
                data = remainder;
                if next == b'"' {
                    self.data = data;
                    return String::from_utf8(value).ok();
                }
                if next == b'\\' && matches!(data.first(), Some(b'\\' | b'"')) {
                    value.push(*data.first()?);
                    data = &data[1..];
                } else {
                    value.push(next);
                }
                if value.len() > 16_384 {
                    return None;
                }
            }
            return None;
        }
        let end = self
            .data
            .iter()
            .position(|c| c.is_ascii_whitespace() || matches!(c, b'{' | b'}' | b'"'))
            .unwrap_or(self.data.len());
        if end == 0 || end > 16_384 {
            return None;
        }
        let token = std::str::from_utf8(&self.data[..end]).ok()?.to_owned();
        self.data = &self.data[end..];
        Some(token)
    }
}
