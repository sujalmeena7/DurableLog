# DurableLog

DurableLog is a local, disk-backed event log written in Rust, with a Go verifier that kills the log process mid-write and checks recovery. The verifier checks that every acknowledged event comes back at the same offset with the same payload. Both programs use only their standard libraries.

## Quick start

From the project root, with Rust stable (1.70 or later) and Go 1.21 or later:

```sh
cargo test
cargo build --release
go run ./cmd/crashcheck -seed 42 -runs 5 -events 1000
```

On Windows, run the verifier with the executable path:

```powershell
go run ./cmd/crashcheck -broker ./target/release/durablelog.exe -seed 42 -runs 5 -events 1000
```

Each run starts with an empty temporary log, sends numbered events, and kills the broker at a seeded ACK cutoff. It restarts the broker against the same log, checks each recovered offset, and prints the number of acknowledged and recovered records plus the time from process launch to `READY`. The seed fixes the ACK cutoff. Process scheduling can change how many unacknowledged writes survive. Failed runs keep their log and print its location.

## Talk to the log

Start with a fresh file to follow the examples:

```sh
cargo run --release -- events.log
```

For segmented storage, create a directory and pass it to the broker:

```sh
mkdir segments
cargo run --release -- --segments segments 65552
```

Both modes use the same line-based stdin/stdout protocol. The broker prints `READY <count>` after recovery. Offsets are zero-based record numbers.

| Command | Example reply |
| --- | --- |
| `PUT hello` | `ACK 0` |
| `GET 0` | `DATA hello` |
| `GET 99` | `END` |
| `BATCH 6f6e65 -` | `BATCHED 1 2` |
| `RANGE 1 2` | `ROWS 2`, followed by `ROW 1 6f6e65` and `ROW 2 -` |
| `TRUNCATE 2` | `TRUNCATED 2` |

`PUT` and `GET` are for single-line text. Use `BATCH` and `RANGE` for binary payloads. They encode bytes as hex and use `-` for an empty payload. Each record can hold up to 64 KiB. `BATCH` appends up to 256 records and returns the first offset and count. `RANGE` reads up to 256 records. `TRUNCATE` removes every record from the given offset onward and makes that offset available for the next append.

## Disk format and recovery

Each record consists of a 16-byte header followed by the payload. The header contains the `DL01` magic bytes, the payload length, the IEEE CRC32 of the payload, and the IEEE CRC32 of the first 12 header bytes. The numeric fields are little-endian.

- The broker syncs writes to disk before replying with `ACK` or `BATCHED`. A write can survive even if the client never receives the reply. Retrying an append after a lost reply can create a duplicate.
- Startup scans the file or segments, checks record integrity, and rebuilds the in-memory offset index. Recovery truncates an incomplete record at the end of the single file or active segment. Invalid checksums and incomplete records in sealed segments stop startup.
- Segment names encode their starting offset. A new segment starts when the next record would exceed the size limit. The default is 8 MiB and the minimum is 65,552 bytes. A batch syncs each file it touches, and a process kill mid-batch can leave a recoverable prefix. On Unix, segment creation and deletion also sync the directory.

Run one broker process per file or directory and use the protocol with a trusted local client. The tests exercise process crashes while the OS and disk keep running. Power loss, replication, and request deduplication are outside the current scope.

## Development checks

After building the release broker, run the Go integration tests with its absolute path:

```sh
DURABLELOG_TEST_BIN="$PWD/target/release/durablelog" go test -v ./...
go vet ./...
```

```powershell
$env:DURABLELOG_TEST_BIN = (Resolve-Path ./target/release/durablelog.exe).Path
go test -v ./...
go vet ./...
```

The Rust tests cover torn tails, checksum failures, and segment recovery. The Go tests exercise binary records across rotations and process restarts, suffix truncation and overwrite, and duplicates after a lost reply. GitHub Actions also runs the Go race detector and checks that the crash verifier catches a deliberately lost ACK.

### Reproduce a lost ACK

Build the fault-injection variant and run a two-event scenario with a one-ACK cutoff:

```sh
cargo build --release --features fault-injection
DURABLELOG_DEMO_LOSS=1 go run ./cmd/crashcheck -events 2 -runs 1
```

```powershell
cargo build --release --features fault-injection
$env:DURABLELOG_DEMO_LOSS = '1'
go run ./cmd/crashcheck -broker ./target/release/durablelog.exe -events 2 -runs 1
Remove-Item Env:DURABLELOG_DEMO_LOSS
```

Expect a nonzero exit and `lost ACK at offset 0`. Run `cargo build --release` afterward to restore the standard broker.
