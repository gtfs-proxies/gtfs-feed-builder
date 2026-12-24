//! Writing tables and the final ZIP. The same input always gives the same bytes.

use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;

use anyhow::{Context, Result};
use rayon::prelude::*;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// A finished table: UTF-8 with a byte order mark and CRLF line ends.
pub struct Output {
    pub name: String,
    pub data: Vec<u8>,
    pub rows: usize,
}

/// Rows of a table that is still being put together.
pub struct Rows {
    csv: csv::Writer<Vec<u8>>,
    pub count: usize,
}

impl Default for Rows {
    fn default() -> Self {
        Self {
            csv: csv::WriterBuilder::new()
                .terminator(csv::Terminator::CRLF)
                .from_writer(Vec::new()),
            count: 0,
        }
    }
}

impl Rows {
    pub fn push<I>(&mut self, fields: I) -> Result<()>
    where
        I: IntoIterator,
        I::Item: AsRef<[u8]>,
    {
        self.csv.write_record(fields)?;
        self.count += 1;
        Ok(())
    }

    fn into_bytes(self) -> Result<Vec<u8>> {
        self.csv
            .into_inner()
            .map_err(|e| anyhow::anyhow!("cannot finish CSV: {}", e.error()))
    }
}

impl Output {
    pub fn new<C: AsRef<[u8]>>(name: &str, columns: &[C], parts: Vec<Rows>) -> Result<Self> {
        let mut header = Rows::default();
        header.push(columns)?;
        let rows = parts.iter().map(|part| part.count).sum();
        let mut data = BOM.to_vec();
        data.extend(header.into_bytes()?);
        for part in parts {
            data.extend(part.into_bytes()?);
        }
        Ok(Self {
            name: name.to_owned(),
            data,
            rows,
        })
    }
}

/// Write the ZIP next to its destination and move it into place once it is complete.
pub fn write_zip(path: &Path, tables: &[Output]) -> Result<()> {
    // No timestamps: the default is a fixed date.
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o644);
    let members = tables
        .par_iter()
        .map(|table| {
            let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file(&table.name, options)?;
            zip.write_all(&table.data)?;
            Ok(zip.finish()?.into_inner())
        })
        .collect::<Result<Vec<_>>>()?;

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for member in members {
        zip.merge_archive(ZipArchive::new(Cursor::new(member))?)?;
    }
    let bytes = zip.finish()?.into_inner();

    let temporary = path.with_extension("zip.tmp");
    fs::write(&temporary, bytes)
        .and_then(|()| fs::rename(&temporary, path))
        .with_context(|| format!("cannot write {}", path.display()))
}
