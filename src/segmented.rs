use crate::log::{invalid, Log, HEADER_SIZE, MAX};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

struct Segment {
    base: usize,
    path: PathBuf,
    log: Log,
}

impl Segment {
    fn end(&self) -> usize {
        self.base + self.log.len()
    }
}

pub struct SegmentedLog {
    dir: PathBuf,
    segments: Vec<Segment>,
    limit: u64,
}

impl SegmentedLog {
    pub fn open(dir: &Path, limit: u64) -> io::Result<Self> {
        if limit < HEADER_SIZE + MAX as u64 {
            return Err(invalid("segment must fit one maximum-size record"));
        }
        // Requiring an existing directory keeps its creation outside our durability contract.
        let mut paths = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".seg")) else {
                continue;
            };
            let base: usize = name.parse().map_err(|_| invalid("invalid segment name"))?;
            if name != format!("{base:020}") || !entry.file_type()?.is_file() {
                return Err(invalid("invalid segment file"));
            }
            paths.push((base, entry.path()));
        }
        paths.sort_unstable_by_key(|(base, _)| *base);
        let mut segments = Vec::with_capacity(paths.len());
        let mut next = 0;
        let count = paths.len();
        for (i, (base, path)) in paths.into_iter().enumerate() {
            if base != next {
                return Err(invalid("segment offsets contain a gap or overlap"));
            }
            let active = i + 1 == count;
            let log = Log::open_with_recovery(&path, active)?;
            if !active && log.len() == 0 {
                return Err(invalid("sealed segment is empty"));
            }
            next += log.len();
            segments.push(Segment { base, path, log });
        }
        Ok(Self {
            dir: dir.to_owned(),
            segments,
            limit,
        })
    }

    pub fn len(&self) -> usize {
        self.segments.last().map_or(0, Segment::end)
    }

    fn rotate(&mut self) -> io::Result<()> {
        let base = self.len();
        let path = self.dir.join(format!("{base:020}.seg"));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?
            .sync_all()?;
        sync_directory(&self.dir)?;
        let log = Log::open(&path)?;
        self.segments.push(Segment { base, path, log });
        Ok(())
    }

    pub fn append_batch(&mut self, mut records: &[&[u8]]) -> io::Result<usize> {
        if records.iter().any(|record| record.len() > MAX) {
            return Err(invalid("payload exceeds 64 KiB"));
        }
        let base = self.len();
        while let Some(first) = records.first() {
            let first_len = HEADER_SIZE + first.len() as u64;
            if self
                .segments
                .last()
                .map_or(true, |s| s.log.byte_len() + first_len > self.limit)
            {
                self.rotate()?;
            }
            let log = &mut self.segments.last_mut().unwrap().log;
            let mut bytes = log.byte_len();
            let count = records
                .iter()
                .take_while(|record| {
                    bytes += HEADER_SIZE + record.len() as u64;
                    bytes <= self.limit
                })
                .count();
            log.append_batch(&records[..count])?;
            records = &records[count..];
        }
        Ok(base)
    }

    pub fn get(&mut self, offset: usize) -> io::Result<Option<Vec<u8>>> {
        let index = self
            .segments
            .partition_point(|segment| segment.base <= offset);
        match index.checked_sub(1) {
            Some(i) => {
                let segment = &mut self.segments[i];
                segment.log.get(offset - segment.base)
            }
            None => Ok(None),
        }
    }

    // Remove newest segments first so interruption can only expose a longer prefix.
    // Keep the segment containing the new end until all later names are durably removed.
    pub fn truncate_suffix(&mut self, next: usize) -> io::Result<()> {
        if next > self.len() {
            return Err(invalid("truncate offset beyond end"));
        }
        while self
            .segments
            .last()
            .is_some_and(|segment| segment.base > 0 && segment.base >= next)
        {
            let Segment { path, log, .. } = self.segments.pop().unwrap();
            drop(log);
            fs::remove_file(path)?;
            sync_directory(&self.dir)?;
        }
        if let Some(segment) = self.segments.last_mut() {
            segment.log.truncate_suffix(next - segment.base)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> io::Result<()> {
    // Process termination still has the same semantics. Metadata persistence
    // across OS or power failure is outside this platform's contract.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roll_reopen_truncate_replace_and_repair() {
        let dir = std::env::temp_dir().join(format!("durablelog-segments-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let limit = MAX as u64 + HEADER_SIZE;
        let full = vec![b'x'; MAX];
        let mut log = SegmentedLog::open(&dir, limit).unwrap();
        assert_eq!(log.append_batch(&[b"one", &full, b"three"]).unwrap(), 0);
        assert_eq!(log.segments.len(), 3);
        let last = log.segments[2].path.clone();
        let sealed = log.segments[1].path.clone();
        drop(log);
        let original = fs::read(&last).unwrap();
        for cut in 0..original.len() {
            fs::write(&last, &original[..cut]).unwrap();
            let mut log = SegmentedLog::open(&dir, limit).unwrap();
            assert_eq!(log.len(), 2);
            assert_eq!(log.get(1).unwrap().unwrap(), full);
        }
        fs::write(&last, original).unwrap();
        let sealed_bytes = fs::read(&sealed).unwrap();
        fs::write(&sealed, &sealed_bytes[..sealed_bytes.len() - 1]).unwrap();
        assert!(SegmentedLog::open(&dir, limit).is_err());
        fs::write(&sealed, sealed_bytes).unwrap();

        let mut log = SegmentedLog::open(&dir, limit).unwrap();
        assert_eq!(log.get(2).unwrap().unwrap(), b"three");
        log.truncate_suffix(1).unwrap();
        assert_eq!(log.append_batch(&[b"new", b"four"]).unwrap(), 1);
        drop(log);
        let mut log = SegmentedLog::open(&dir, limit).unwrap();
        assert_eq!(log.get(0).unwrap().unwrap(), b"one");
        assert_eq!(log.get(1).unwrap().unwrap(), b"new");
        assert_eq!(log.get(2).unwrap().unwrap(), b"four");
        log.truncate_suffix(0).unwrap();
        drop(log);
        assert_eq!(SegmentedLog::open(&dir, limit).unwrap().len(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
