//! Data files in the compression the dump uses, and the index file mysqlsh
//! writes beside each.

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use anyhow::{Result, bail};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;

const BUF: usize = 256 * 1024;

/// An index entry is written after the row that takes the data past every
/// further MiB; the last entry is the whole size. As mysqlsh's dump_writer.
const IDX_EVERY: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
}

impl Compression {
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "" | "none" => Compression::None,
            "gzip" => Compression::Gzip,
            "zstd" => Compression::Zstd,
            other => bail!("unknown compression: {other}"),
        })
    }
}

pub type Reader = Box<dyn BufRead + Send>;

pub fn reader(path: &Path, compression: Compression) -> io::Result<Reader> {
    let file = File::open(path)?;
    Ok(match compression {
        Compression::None => Box::new(BufReader::with_capacity(BUF, file)),
        Compression::Gzip => Box::new(BufReader::with_capacity(
            BUF,
            MultiGzDecoder::new(BufReader::new(file)),
        )),
        Compression::Zstd => Box::new(BufReader::with_capacity(BUF, zstd::Decoder::new(file)?)),
    })
}

enum Sink {
    Plain(BufWriter<File>),
    Gzip(GzEncoder<BufWriter<File>>),
    Zstd(zstd::Encoder<'static, BufWriter<File>>),
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Sink::Plain(w) => w.write(buf),
            Sink::Gzip(w) => w.write(buf),
            Sink::Zstd(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Sink::Plain(w) => w.flush(),
            Sink::Gzip(w) => w.flush(),
            Sink::Zstd(w) => w.flush(),
        }
    }
}

impl Sink {
    fn finish(self) -> io::Result<()> {
        let mut file = match self {
            Sink::Plain(w) => w,
            Sink::Gzip(w) => w.finish()?,
            Sink::Zstd(w) => w.finish()?,
        };
        file.flush()
    }
}

/// A data file and its index, written a row at a time.
pub struct DataWriter {
    out: BufWriter<Sink>,
    idx: BufWriter<File>,
    rows: u64,
    bytes: u64,
    since_idx: u64,
}

/// What a finished data file holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub rows: u64,
    pub bytes: u64,
}

impl DataWriter {
    pub fn create(path: &Path, compression: Compression, zstd_level: i32) -> io::Result<Self> {
        let file = BufWriter::with_capacity(BUF, File::create(path)?);
        let sink = match compression {
            Compression::None => Sink::Plain(file),
            Compression::Gzip => Sink::Gzip(GzEncoder::new(file, flate2::Compression::default())),
            Compression::Zstd => Sink::Zstd(zstd::Encoder::new(file, zstd_level)?),
        };
        let mut idx_path = path.as_os_str().to_owned();
        idx_path.push(".idx");
        Ok(DataWriter {
            out: BufWriter::with_capacity(BUF, sink),
            idx: BufWriter::new(File::create(idx_path)?),
            rows: 0,
            bytes: 0,
            since_idx: 0,
        })
    }

    /// Writes one row; `line` is without its newline.
    pub fn row(&mut self, line: &[u8]) -> io::Result<()> {
        self.out.write_all(line)?;
        self.out.write_all(b"\n")?;
        let n = line.len() as u64 + 1;
        self.rows += 1;
        self.bytes += n;
        self.since_idx += n;
        if self.since_idx >= IDX_EVERY {
            self.idx.write_all(&self.bytes.to_be_bytes())?;
            self.since_idx %= IDX_EVERY;
        }
        Ok(())
    }

    pub fn finish(self) -> io::Result<Written> {
        let DataWriter {
            out,
            mut idx,
            rows,
            bytes,
            ..
        } = self;
        out.into_inner().map_err(|e| e.into_error())?.finish()?;
        idx.write_all(&bytes.to_be_bytes())?;
        idx.flush()?;
        Ok(Written { rows, bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tsv;

    fn round_trip(compression: Compression) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t@@0.tsv");
        let mut w = DataWriter::create(&path, compression, 3).unwrap();
        // 3 rows past 1 MiB: an index entry after the row that crosses it.
        let row = vec![b'x'; 600 * 1024 - 1];
        for _ in 0..3 {
            w.row(&row).unwrap();
        }
        let written = w.finish().unwrap();
        assert_eq!(
            written,
            Written {
                rows: 3,
                bytes: 3 * 600 * 1024
            }
        );

        let idx = std::fs::read(dir.path().join("t@@0.tsv.idx")).unwrap();
        let entries: Vec<u64> = idx
            .chunks(8)
            .map(|c| u64::from_be_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(entries, vec![2 * 600 * 1024, 3 * 600 * 1024]);

        let mut r = reader(&path, compression).unwrap();
        assert_eq!(tsv::count_lines(&mut r).unwrap(), (3, 3 * 600 * 1024));
    }

    #[test]
    fn every_compression_round_trips() {
        round_trip(Compression::None);
        round_trip(Compression::Gzip);
        round_trip(Compression::Zstd);
    }

    #[test]
    fn compression_names() {
        assert_eq!(Compression::parse("zstd").unwrap(), Compression::Zstd);
        assert_eq!(Compression::parse("gzip").unwrap(), Compression::Gzip);
        assert_eq!(Compression::parse("none").unwrap(), Compression::None);
        assert_eq!(Compression::parse("").unwrap(), Compression::None);
        assert!(Compression::parse("lz4").is_err());
    }
}
