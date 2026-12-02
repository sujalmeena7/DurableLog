mod log;
mod segmented;

use log::{invalid, Log};
use segmented::SegmentedLog;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

enum Store {
    File(Log),
    Directory(SegmentedLog),
}

impl Store {
    fn len(&self) -> usize {
        match self {
            Self::File(log) => log.len(),
            Self::Directory(log) => log.len(),
        }
    }

    fn append_batch(&mut self, records: &[&[u8]]) -> io::Result<usize> {
        match self {
            Self::File(log) if records.len() == 1 => log.append(records[0]),
            Self::File(log) => log.append_batch(records),
            Self::Directory(log) => log.append_batch(records),
        }
    }

    fn get(&mut self, index: usize) -> io::Result<Option<Vec<u8>>> {
        match self {
            Self::File(log) => log.get(index),
            Self::Directory(log) => log.get(index),
        }
    }

    fn truncate_suffix(&mut self, next: usize) -> io::Result<()> {
        match self {
            Self::File(log) => log.truncate_suffix(next),
            Self::Directory(log) => log.truncate_suffix(next),
        }
    }
}

fn decode(field: &str) -> Option<Vec<u8>> {
    if field == "-" {
        return Some(Vec::new());
    }
    if field.len() > 2 * log::MAX
        || field.len() % 2 != 0
        || !field.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    field
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| Some(u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?))
        .collect()
}

fn serve(store: &mut Store, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    writeln!(output, "READY {}", store.len())?;
    output.flush()?;
    for line in input.lines() {
        let line = line?;
        if let Some(payload) = line.strip_prefix("PUT ") {
            #[cfg(feature = "fault-injection")]
            if std::env::var("DURABLELOG_DEMO_LOSS").as_deref() == Ok("1") {
                writeln!(output, "ACK {}", store.len())?;
                output.flush()?;
                continue;
            }
            if payload.len() > log::MAX {
                writeln!(output, "ERR payload too large")?;
            } else {
                let offset = store.append_batch(&[payload.as_bytes()])?;
                writeln!(output, "ACK {offset}")?;
            }
        } else if let Some(offset) = line.strip_prefix("GET ").and_then(|s| s.parse().ok()) {
            match store.get(offset)? {
                Some(bytes) => writeln!(output, "DATA {}", String::from_utf8_lossy(&bytes))?,
                None => writeln!(output, "END")?,
            }
        } else {
            storage_command(store, &line, &mut output)?;
        }
        output.flush()?;
    }
    Ok(())
}

fn storage_command(store: &mut Store, line: &str, output: &mut impl Write) -> io::Result<()> {
    const MAX_BATCH: usize = 256;
    let mut fields = line.split_ascii_whitespace();
    match fields.next() {
        Some("BATCH") => {
            let records: Option<Vec<_>> = fields.by_ref().take(MAX_BATCH).map(decode).collect();
            if let Some(records) = records.filter(|r| !r.is_empty() && fields.next().is_none()) {
                let refs: Vec<_> = records.iter().map(Vec::as_slice).collect();
                let offset = store.append_batch(&refs)?;
                return writeln!(output, "BATCHED {offset} {}", refs.len());
            }
        }
        Some("RANGE") => {
            let start = fields.next().and_then(|s| s.parse::<usize>().ok());
            let count = fields.next().and_then(|s| s.parse::<usize>().ok());
            if let (Some(start), Some(count)) = (start, count) {
                if count <= MAX_BATCH && fields.next().is_none() {
                    let end = start.saturating_add(count).min(store.len());
                    writeln!(output, "ROWS {}", end.saturating_sub(start))?;
                    for offset in start..end {
                        let bytes = store
                            .get(offset)?
                            .ok_or_else(|| invalid("missing indexed record"))?;
                        write!(output, "ROW {offset} ")?;
                        if bytes.is_empty() {
                            write!(output, "-")?;
                        }
                        for byte in bytes {
                            write!(output, "{byte:02x}")?;
                        }
                        writeln!(output)?;
                    }
                    return Ok(());
                }
            }
        }
        Some("TRUNCATE") => {
            if let Some(next) = fields.next().and_then(|s| s.parse().ok()) {
                if next <= store.len() && fields.next().is_none() {
                    store.truncate_suffix(next)?;
                    return writeln!(output, "TRUNCATED {next}");
                }
            }
        }
        _ => {}
    }
    writeln!(output, "ERR invalid command or arguments")
}

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args
        .next()
        .ok_or_else(|| invalid("usage: durablelog LOGFILE or --segments DIRECTORY [BYTES]"))?;
    let mut store = if first == "--segments" {
        let dir = args
            .next()
            .map(PathBuf::from)
            .ok_or_else(|| invalid("missing segment directory"))?;
        let limit = match args.next() {
            Some(size) => size
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| invalid("invalid segment size"))?,
            None => 8 * 1024 * 1024,
        };
        Store::Directory(SegmentedLog::open(&dir, limit)?)
    } else {
        Store::File(Log::open(&PathBuf::from(first))?)
    };
    if args.next().is_some() {
        return Err(invalid("unexpected argument"));
    }
    serve(
        &mut store,
        io::stdin().lock(),
        io::BufWriter::new(io::stdout().lock()),
    )
}
