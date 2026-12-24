//! Reading GTFS archives. Tables stay as raw CSV in memory; callers keep byte ranges
//! of the rows they need, so large tables are never expanded into per-field strings.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use csv::StringRecord;

use crate::text::clean;

const BOM: &[u8] = b"\xEF\xBB\xBF";

pub struct Table {
    pub name: String,
    pub columns: Vec<String>,
    data: Vec<u8>,
    /// Where the first row after the header starts.
    body: usize,
}

fn reader(data: &[u8]) -> csv::Reader<&[u8]> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        // Field counts are checked against the header in `for_each_in`.
        .flexible(true)
        .from_reader(data)
}

impl Table {
    pub fn parse(name: &str, mut data: Vec<u8>) -> Result<Self> {
        if data.starts_with(BOM) {
            data.drain(..BOM.len());
        }
        let mut header = StringRecord::new();
        let mut csv = reader(&data);
        ensure!(
            csv.read_record(&mut header)
                .with_context(|| format!("{name}: unreadable header"))?,
            "{name}: missing CSV header"
        );
        let body = usize::try_from(csv.position().byte())?;
        let columns: Vec<String> = header.iter().map(|c| clean(c).into_owned()).collect();
        for (i, column) in columns.iter().enumerate() {
            ensure!(
                !columns[..i].contains(column),
                "{name}: repeated column {column:?}"
            );
        }
        Ok(Self {
            name: name.to_owned(),
            columns,
            data,
            body,
        })
    }

    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }

    pub fn require(&self, name: &str) -> Result<usize> {
        self.column(name)
            .with_context(|| format!("{}: missing column {name}", self.name))
    }

    /// Visit every row with its byte range.
    pub fn for_each(
        &self,
        visit: impl FnMut(Range<usize>, &StringRecord) -> Result<()>,
    ) -> Result<()> {
        self.for_each_in(self.body..self.data.len(), visit)
    }

    /// Visit the rows inside a byte range that starts and ends on row boundaries.
    pub fn for_each_in(
        &self,
        range: Range<usize>,
        mut visit: impl FnMut(Range<usize>, &StringRecord) -> Result<()>,
    ) -> Result<()> {
        let mut csv = reader(&self.data[range.clone()]);
        let mut row = StringRecord::new();
        let mut start = range.start;
        while csv
            .read_record(&mut row)
            .with_context(|| format!("{}: unreadable row", self.name))?
        {
            let end = range.start + usize::try_from(csv.position().byte())?;
            if row.len() != self.columns.len() {
                bail!(
                    "{}: malformed row with {} fields instead of {}: {:?}",
                    self.name,
                    row.len(),
                    self.columns.len(),
                    row
                );
            }
            visit(start..end, &row)?;
            start = end;
        }
        Ok(())
    }

    /// Byte ranges of the rows sharing each value of a column.
    pub fn groups(&self, column: usize) -> Result<HashMap<String, Vec<Range<usize>>>> {
        let mut groups: HashMap<String, Vec<Range<usize>>> = HashMap::new();
        let mut current: Option<(String, Range<usize>)> = None;
        self.for_each(|range, row| {
            let key = clean(&row[column]);
            match &mut current {
                Some((id, open)) if *id == key => open.end = range.end,
                _ => {
                    if let Some((id, done)) = current.replace((key.into_owned(), range)) {
                        groups.entry(id).or_default().push(done);
                    }
                }
            }
            Ok(())
        })?;
        if let Some((id, done)) = current {
            groups.entry(id).or_default().push(done);
        }
        Ok(groups)
    }
}

/// Read the tables of an archive whose names `wanted` accepts.
pub fn read_tables(path: &Path, wanted: impl Fn(&str) -> bool) -> Result<BTreeMap<String, Table>> {
    let context = || format!("cannot read {}", path.display());
    let file = File::open(path).with_context(context)?;
    let mut zip = zip::ZipArchive::new(file).with_context(context)?;
    let mut tables = BTreeMap::new();
    for index in 0..zip.len() {
        let mut member = zip.by_index(index).with_context(context)?;
        let name = member.name().with_context(context)?.into_owned();
        if name.contains('/') || !name.ends_with(".txt") || !wanted(&name) {
            continue;
        }
        let mut data = Vec::new();
        // Reading to the end also verifies the member's checksum.
        member.read_to_end(&mut data).with_context(context)?;
        if data.is_empty() {
            continue;
        }
        let table = Table::parse(&name, data).with_context(context)?;
        tables.insert(name, table);
    }
    Ok(tables)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Table {
        Table::parse("test.txt", text.as_bytes().to_vec()).unwrap()
    }

    #[test]
    fn strips_bom_and_reads_quoted_fields() {
        let t = table("\u{FEFF}id,name\r\n1,\"a, b\"\r\n2,c\r\n");
        assert_eq!(t.columns, ["id", "name"]);
        let mut names = Vec::new();
        t.for_each(|_, row| {
            names.push(row[1].to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, ["a, b", "c"]);
    }

    #[test]
    fn groups_give_back_exactly_their_rows_even_when_interleaved() {
        let t = table("id,n\nA,1\nA,2\nB,3\nA,4\n");
        let groups = t.groups(0).unwrap();
        let mut seen = Vec::new();
        for range in &groups["A"] {
            t.for_each_in(range.clone(), |_, row| {
                seen.push(row[1].to_owned());
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(seen, ["1", "2", "4"]);
        assert_eq!(groups["B"].len(), 1);
    }

    #[test]
    fn rejects_rows_with_the_wrong_number_of_fields() {
        for body in ["1\n", "1,2,3\n"] {
            let error = table(&format!("id,name\n{body}")).groups(0).unwrap_err();
            assert!(error.to_string().contains("malformed row"), "{error}");
        }
    }
}
