//! The `steps` table: one row per action, with the episode it belongs to,
//! as a Parquet file a training pipeline loads in one call. Specified in
//! `docs/dataset.md`.
//!
//! The file is written with the `parquet` crate's low-level column
//! writers (no Arrow), uncompressed, in row groups of bounded size, with
//! a fixed `created_by`, so the same rows give the same bytes.

use anyhow::Context;
use parquet::data_type::{ByteArray, ByteArrayType, Int32Type, Int64Type};
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::parser::parse_message_type;
use std::io::Write;
use std::sync::Arc;

/// The table's schema, in Parquet's own notation. Also in the manifest.
pub const STEPS_SCHEMA: &str = "message steps {
  REQUIRED INT64 episode;
  REQUIRED INT64 action;
  REQUIRED BYTE_ARRAY type (UTF8);
  REQUIRED BYTE_ARRAY params (UTF8);
  REQUIRED INT64 t_hns;
  REQUIRED INT64 t_end_hns;
  OPTIONAL INT32 clip;
  OPTIONAL INT64 frame_before;
  OPTIONAL INT64 frame_after;
  OPTIONAL BYTE_ARRAY app (UTF8);
  REQUIRED BYTE_ARRAY injected (UTF8);
}";

/// Written into the file's footer in place of the library's version, so
/// that the bytes do not change with it.
const CREATED_BY: &str = "segcap-dataset steps";
/// A row group is closed at this many rows or this many buffered bytes
/// of text, whichever comes first.
const ROW_GROUP_ROWS: usize = 50_000;
const ROW_GROUP_BYTES: usize = 32 * 1024 * 1024;

/// One row of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Line of `episodes.jsonl` the action starts in.
    pub episode: i64,
    /// Line of `actions.jsonl`.
    pub action: i64,
    pub kind: String,
    /// The action's own fields as one JSON object, keys sorted.
    pub params: String,
    pub t_hns: i64,
    pub t_end_hns: i64,
    pub clip: Option<i32>,
    pub frame_before: Option<i64>,
    pub frame_after: Option<i64>,
    pub app: Option<String>,
    /// `none`, `some` or `all`: how much of the action's input the
    /// recorder flagged as synthesised by software.
    pub injected: String,
}

pub struct StepsWriter<W: Write + Send> {
    writer: SerializedFileWriter<W>,
    rows: Vec<Step>,
    bytes: usize,
    written: u64,
}

impl<W: Write + Send> StepsWriter<W> {
    pub fn new(out: W) -> anyhow::Result<Self> {
        let schema = Arc::new(parse_message_type(STEPS_SCHEMA).context("steps schema")?);
        let props = WriterProperties::builder()
            .set_created_by(CREATED_BY.to_string())
            .build();
        Ok(Self {
            writer: SerializedFileWriter::new(out, schema, Arc::new(props))?,
            rows: Vec::new(),
            bytes: 0,
            written: 0,
        })
    }

    pub fn push(&mut self, step: Step) -> anyhow::Result<()> {
        self.bytes += step.kind.len()
            + step.params.len()
            + step.app.as_ref().map_or(0, String::len)
            + step.injected.len();
        self.rows.push(step);
        if self.rows.len() >= ROW_GROUP_ROWS || self.bytes >= ROW_GROUP_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// Write the buffered rows as one row group.
    fn flush(&mut self) -> anyhow::Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.rows);
        self.bytes = 0;
        self.written += rows.len() as u64;
        fn levels<T>(rows: &[Step], get: impl Fn(&Step) -> Option<T>) -> (Vec<T>, Vec<i16>) {
            let values = rows.iter().filter_map(&get).collect();
            let defined = rows.iter().map(|r| i16::from(get(r).is_some())).collect();
            (values, defined)
        }
        let text = |s: &str| ByteArray::from(s.as_bytes().to_vec());
        let mut group = self.writer.next_row_group()?;
        let mut index = 0usize;
        while let Some(mut column) = group.next_column()? {
            match index {
                0 | 1 | 4 | 5 => {
                    let values: Vec<i64> = rows
                        .iter()
                        .map(|r| match index {
                            0 => r.episode,
                            1 => r.action,
                            4 => r.t_hns,
                            _ => r.t_end_hns,
                        })
                        .collect();
                    column
                        .typed::<Int64Type>()
                        .write_batch(&values, None, None)?;
                }
                2 | 3 | 10 => {
                    let values: Vec<ByteArray> = rows
                        .iter()
                        .map(|r| {
                            text(match index {
                                2 => &r.kind,
                                3 => &r.params,
                                _ => &r.injected,
                            })
                        })
                        .collect();
                    column
                        .typed::<ByteArrayType>()
                        .write_batch(&values, None, None)?;
                }
                6 => {
                    let (values, defined) = levels(&rows, |r| r.clip);
                    column
                        .typed::<Int32Type>()
                        .write_batch(&values, Some(&defined), None)?;
                }
                7 | 8 => {
                    let (values, defined) = levels(&rows, |r| {
                        if index == 7 {
                            r.frame_before
                        } else {
                            r.frame_after
                        }
                    });
                    column
                        .typed::<Int64Type>()
                        .write_batch(&values, Some(&defined), None)?;
                }
                9 => {
                    let (values, defined) = levels(&rows, |r| r.app.as_deref().map(text));
                    column
                        .typed::<ByteArrayType>()
                        .write_batch(&values, Some(&defined), None)?;
                }
                _ => anyhow::bail!("internal error: the steps schema has an unexpected column"),
            }
            column.close()?;
            index += 1;
        }
        anyhow::ensure!(
            index == 11,
            "internal error: the steps schema lost a column"
        );
        group.close()?;
        Ok(())
    }

    /// Finish the file. Returns the writer and the number of rows.
    pub fn finish(mut self) -> anyhow::Result<(W, u64)> {
        self.flush()?;
        // `into_inner` writes the footer.
        Ok((self.writer.into_inner()?, self.written))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parquet::file::reader::{FileReader, SerializedFileReader};
    use parquet::record::Field;

    fn step(n: i64) -> Step {
        Step {
            episode: n / 3,
            action: n,
            kind: if n % 2 == 0 { "click" } else { "drag" }.into(),
            params: format!("{{\"x\":{n}}}"),
            t_hns: n * 1000,
            t_end_hns: n * 1000 + 5,
            clip: (n % 4 != 0).then_some((n % 3) as i32),
            frame_before: (n % 5 != 0).then_some(n * 7),
            frame_after: (n % 6 != 0).then_some(n * 7 + 2),
            app: (n % 7 != 0).then(|| format!("app{}.exe", n % 2)),
            injected: ["none", "some", "all"][(n % 3) as usize].into(),
        }
    }

    fn write(rows: i64) -> Vec<u8> {
        let mut w = StepsWriter::new(Vec::new()).unwrap();
        for n in 0..rows {
            w.push(step(n)).unwrap();
        }
        let (bytes, written) = w.finish().unwrap();
        assert_eq!(written, rows as u64);
        bytes
    }

    #[test]
    fn rows_round_trip_with_nulls() {
        let bytes = write(100);
        // Same rows, same bytes.
        assert_eq!(bytes, write(100));
        let reader = SerializedFileReader::new(bytes::Bytes::from(bytes)).unwrap();
        let meta = reader.metadata().file_metadata();
        assert_eq!(meta.num_rows(), 100);
        assert_eq!(meta.created_by(), Some(CREATED_BY));
        let names: Vec<_> = meta
            .schema_descr()
            .columns()
            .iter()
            .map(|c| c.name().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "episode",
                "action",
                "type",
                "params",
                "t_hns",
                "t_end_hns",
                "clip",
                "frame_before",
                "frame_after",
                "app",
                "injected"
            ]
        );
        for (n, row) in reader.get_row_iter(None).unwrap().enumerate() {
            let row = row.unwrap();
            let want = step(n as i64);
            let fields: Vec<Field> = row.get_column_iter().map(|(_, f)| f.clone()).collect();
            let long = |v: Option<i64>| v.map_or(Field::Null, Field::Long);
            let text = |v: Option<String>| v.map_or(Field::Null, Field::Str);
            assert_eq!(
                fields,
                [
                    Field::Long(want.episode),
                    Field::Long(want.action),
                    Field::Str(want.kind),
                    Field::Str(want.params),
                    Field::Long(want.t_hns),
                    Field::Long(want.t_end_hns),
                    want.clip.map_or(Field::Null, Field::Int),
                    long(want.frame_before),
                    long(want.frame_after),
                    text(want.app),
                    Field::Str(want.injected),
                ]
            );
        }
        // No rows is still a readable table.
        let empty = SerializedFileReader::new(bytes::Bytes::from(write(0))).unwrap();
        assert_eq!(empty.metadata().file_metadata().num_rows(), 0);
    }
}
