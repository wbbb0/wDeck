//! A snapshot occupies one FIFO slot and one content step. Only its transport
//! knows about fragments. The private socket lifetime scopes the sequence.
use crate::{receive, send, Event, EVENT_LIMIT, VERSION};
use anyhow::{ensure, Result};
use std::io::{self, Read, Write};

#[cfg(test)]
mod tests;

const FRAGMENT: u16 = VERSION | 0x8000;
const HEADER: usize = 17;
const BLOCK: usize = 256 * 1024 - HEADER;
const PARTS: u8 = 192;
const MAX_ROWS: usize = 65_536;
const MORE: u8 = 0;
const END: u8 = 1;
const ABORT: u8 = 2;

// A tiny JSON object can expand to a full default Game. Limit each array
// during decoding as well as the total count at the two transport endpoints.
pub(crate) fn rows<'de, D, T>(input: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct Rows<T>(std::marker::PhantomData<T>);
    impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for Rows<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded snapshot array")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut rows = Vec::new();
            while let Some(row) = seq.next_element()? {
                if rows.len() >= MAX_ROWS {
                    return Err(serde::de::Error::custom("snapshot count exceeded"));
                }
                rows.push(row);
            }
            Ok(rows)
        }
    }
    input.deserialize_seq(Rows(std::marker::PhantomData))
}

fn snapshot(event: &Event) -> Option<(bool, usize)> {
    match event {
        Event::Library {
            games,
            apps,
            blurred_apps,
            ..
        } => Some((true, games.len() + apps.len() + blurred_apps.len())),
        Event::Applications {
            apps, blurred_apps, ..
        } => Some((false, apps.len() + blurred_apps.len())),
        _ => None,
    }
}

pub struct EventWriter<W> {
    out: W,
    serial: u64,
    data: Vec<u8>,
    library: bool,
    part: u8,
    overflow: bool,
}

impl<W: Write> EventWriter<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            serial: 0,
            data: Vec::new(),
            library: false,
            part: 0,
            overflow: false,
        }
    }

    pub fn send(&mut self, event: &Event) -> Result<()> {
        let Some((library, count)) = snapshot(event) else {
            return send(&mut self.out, event, EVENT_LIMIT);
        };
        if count > MAX_ROWS {
            return send(
                &mut self.out,
                &Event::SnapshotFailed { library },
                EVENT_LIMIT,
            );
        }
        self.library = library;
        self.part = 0;
        self.data.clear();
        self.data.reserve_exact(BLOCK);
        self.overflow = false;
        if let Err(error) = serde_json::to_writer(&mut *self, event) {
            if !self.overflow {
                return Err(error.into());
            }
            // A syntactically incomplete stream must end with an explicit abort.
            self.data.clear();
            self.fragment(ABORT)?;
        } else if self.part == 0 {
            self.out.write_all(&VERSION.to_le_bytes())?;
            self.out
                .write_all(&(self.data.len() as u32).to_le_bytes())?;
            self.out.write_all(&self.data)?;
            return Ok(());
        } else {
            self.fragment(END)?;
        }
        self.serial += 1;
        Ok(())
    }

    fn fragment(&mut self, flag: u8) -> io::Result<()> {
        let mut header = [0; HEADER];
        header[..2].copy_from_slice(&FRAGMENT.to_le_bytes());
        header[2..6].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        header[6..14].copy_from_slice(&self.serial.to_le_bytes());
        header[14..].copy_from_slice(&[self.library as u8, self.part, flag]);
        self.out.write_all(&header)?;
        self.out.write_all(&self.data)?;
        self.data.clear();
        self.part += 1;
        Ok(())
    }
}

impl<W: Write> Write for EventWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.data.len() == BLOCK && !bytes.is_empty() {
            if self.part + 1 == PARTS {
                self.overflow = true;
                return Err(io::Error::other("snapshot over limit"));
            }
            self.fragment(MORE)?;
        }
        let n = (BLOCK - self.data.len()).min(bytes.len());
        self.data.extend_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub struct EventReader<R> {
    input: R,
    serial: u64,
}

impl<R: Read> EventReader<R> {
    pub fn new(input: R) -> Self {
        Self { input, serial: 0 }
    }

    pub fn receive(&mut self) -> Result<Event> {
        let mut tag = [0; 2];
        self.input.read_exact(&mut tag)?;
        if tag != FRAGMENT.to_le_bytes() {
            let event = receive(tag.chain(&mut self.input), EVENT_LIMIT)?;
            return Ok(checked(event));
        }
        let mut stream = Fragments {
            input: tag.chain(&mut self.input),
            serial: self.serial,
            part: 0,
            library: false,
            remaining: 0,
            flag: MORE,
        };
        // serde consumes the byte stream once, including tokens split across
        // fragments. Never retain a second, contiguous JSON copy.
        let result = serde_json::from_reader(io::BufReader::new(&mut stream));
        ensure!(
            stream.remaining == 0 && stream.flag != MORE,
            "incomplete snapshot"
        );
        self.serial += 1;
        if stream.flag == ABORT {
            return Ok(Event::SnapshotFailed {
                library: stream.library,
            });
        }
        let event = result.map_err(|_| anyhow::anyhow!("malformed snapshot"))?;
        ensure!(
            snapshot(&event).is_some_and(|(library, _)| library == stream.library),
            "wrong snapshot type"
        );
        Ok(checked(event))
    }
}

fn checked(event: Event) -> Event {
    if let Some((library, count)) = snapshot(&event) {
        if count > MAX_ROWS {
            return Event::SnapshotFailed { library };
        }
    }
    event
}

struct Fragments<R> {
    input: R,
    serial: u64,
    part: u8,
    library: bool,
    remaining: usize,
    flag: u8,
}

impl<R: Read> Read for Fragments<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            if self.flag != MORE || buf.is_empty() {
                return Ok(0);
            }
            let mut h = [0; HEADER];
            self.input.read_exact(&mut h)?;
            let len = u32::from_le_bytes(h[2..6].try_into().unwrap()) as usize;
            let valid = match h[16] {
                MORE => len == BLOCK && self.part + 1 < PARTS,
                END => self.part > 0 && (1..=BLOCK).contains(&len),
                ABORT => self.part > 0 && len == 0,
                _ => false,
            };
            if !valid
                || h[..2] != FRAGMENT.to_le_bytes()
                || h[6..14] != self.serial.to_le_bytes()
                || h[14] > 1
                || (self.part > 0 && h[14] != self.library as u8)
                || h[15] != self.part
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid fragment",
                ));
            }
            self.library = h[14] != 0;
            self.part += 1;
            self.flag = h[16];
            self.remaining = len;
        }
        let n = buf.len().min(self.remaining);
        self.input.read_exact(&mut buf[..n])?;
        self.remaining -= n;
        Ok(n)
    }
}
