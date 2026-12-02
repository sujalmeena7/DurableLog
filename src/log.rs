use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const MAX: usize = 65536;
pub const HEADER_SIZE: u64 = 16;
const MAGIC: &[u8; 4] = b"DL01";

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub struct Log {
    file: File,
    entries: Vec<(u64, usize)>,
}

impl Log {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_recovery(path, true)
    }

    pub fn open_with_recovery(path: &Path, repair_tail: bool) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let end = file.metadata()?.len();
        let mut entries = Vec::new();
        let mut pos = 0;
        while pos < end {
            if end - pos < 16 {
                break;
            }
            let mut header = [0; 16];
            file.read_exact(&mut header)?;
            let header_crc = u32::from_le_bytes(header[12..16].try_into().unwrap());
            if &header[..4] != MAGIC || crc32(&header[..12]) != header_crc {
                return Err(invalid("damaged record header"));
            }
            let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            if len > MAX {
                return Err(invalid("oversized record"));
            }
            if end - pos - 16 < len as u64 {
                break;
            }
            let mut data = vec![0; len];
            file.read_exact(&mut data)?;
            if crc32(&data).to_le_bytes() != header[8..12] {
                return Err(invalid("damaged record payload"));
            }
            entries.push((pos + 16, len));
            pos += 16 + len as u64;
        }
        if pos < end {
            if !repair_tail {
                return Err(invalid("incomplete record in sealed segment"));
            }
            file.set_len(pos)?;
            file.sync_data()?;
        }
        Ok(Self { file, entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn byte_len(&self) -> u64 {
        self.entries
            .last()
            .map_or(0, |&(pos, len)| pos + len as u64)
    }

    pub fn append(&mut self, data: &[u8]) -> io::Result<usize> {
        self.append_batch(&[data])
    }

    pub fn append_batch(&mut self, records: &[&[u8]]) -> io::Result<usize> {
        if records.iter().any(|data| data.len() > MAX) {
            return Err(invalid("payload exceeds 64 KiB"));
        }
        let offset = self.len();
        if records.is_empty() {
            return Ok(offset);
        }
        let mut pos = self.file.seek(SeekFrom::End(0))?;
        let mut pending = Vec::with_capacity(records.len());
        for &data in records {
            let mut header = [0; HEADER_SIZE as usize];
            header[..4].copy_from_slice(MAGIC);
            header[4..8].copy_from_slice(&(data.len() as u32).to_le_bytes());
            header[8..12].copy_from_slice(&crc32(data).to_le_bytes());
            let checksum = crc32(&header[..12]);
            header[12..].copy_from_slice(&checksum.to_le_bytes());
            self.file.write_all(&header)?;
            self.file.write_all(data)?;
            pending.push((pos + HEADER_SIZE, data.len()));
            pos += HEADER_SIZE + data.len() as u64;
        }
        self.file.sync_data()?;
        self.entries.extend(pending);
        Ok(offset)
    }

    pub fn truncate_suffix(&mut self, next: usize) -> io::Result<()> {
        if next > self.len() {
            return Err(invalid("truncate offset beyond end"));
        }
        if let Some(&(pos, _)) = self.entries.get(next) {
            self.file.set_len(pos - HEADER_SIZE)?;
            self.file.sync_data()?;
            self.entries.truncate(next);
        }
        Ok(())
    }

    pub fn get(&mut self, offset: usize) -> io::Result<Option<Vec<u8>>> {
        let Some(&(pos, len)) = self.entries.get(offset) else {
            return Ok(None);
        };
        self.file.seek(SeekFrom::Start(pos))?;
        let mut data = vec![0; len];
        self.file.read_exact(&mut data)?;
        Ok(Some(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crc_reference() {
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
    }

    #[test]
    fn recover_every_torn_tail_and_reject_corruption() {
        let dir = std::env::temp_dir().join(format!("durablelog-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log");
        std::fs::write(&path, []).unwrap();
        let mut log = Log::open(&path).unwrap();
        log.append(b"one").unwrap();
        let first = path.metadata().unwrap().len() as usize;
        log.append(b"two").unwrap();
        drop(log);
        let bytes = std::fs::read(&path).unwrap();
        for cut in first..bytes.len() {
            std::fs::write(&path, &bytes[..cut]).unwrap();
            let mut log = Log::open(&path).unwrap();
            assert_eq!(log.get(0).unwrap().unwrap(), b"one");
            assert_eq!(log.append(b"replacement").unwrap(), 1);
            drop(log);
            assert_eq!(
                Log::open(&path).unwrap().get(1).unwrap().unwrap(),
                b"replacement"
            );
        }
        for index in [0, 4, 8, 12, first - 1] {
            let mut damaged = bytes.clone();
            damaged[index] ^= 1;
            std::fs::write(&path, &damaged).unwrap();
            assert!(Log::open(&path).is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
