//! Moving data frames in and out of Parquet, the format batches are staged in.

use std::io::Cursor;

use bytes::Bytes;
use polars::prelude::*;

/// The hidden column that numbers rows as they were in the source file (from
/// 1), so a rejected row can be found in the original.
pub const ROW_COLUMN: &str = "__cdq_row";

/// Writes a frame as Parquet (zstd).
pub fn to_parquet(frame: &mut DataFrame) -> PolarsResult<Bytes> {
    let mut buffer = Vec::new();
    ParquetWriter::new(&mut buffer)
        .with_compression(ParquetCompression::Zstd(None))
        .finish(frame)?;
    Ok(Bytes::from(buffer))
}

/// Reads a Parquet file into a frame.
pub fn from_parquet(bytes: Bytes) -> PolarsResult<DataFrame> {
    ParquetReader::new(Cursor::new(bytes)).finish()
}

/// Adds the row-number column, counting from 1.
pub fn with_row_numbers(frame: DataFrame) -> PolarsResult<DataFrame> {
    frame.with_row_index(ROW_COLUMN.into(), Some(1))
}

/// Builds a frame of text columns from rows of optional strings, so every
/// connector hands the quality service the same shape: text in, typed by the
/// pipeline's contract.
pub fn text_frame(columns: &[String], rows: &[Vec<Option<String>>]) -> PolarsResult<DataFrame> {
    let mut series = Vec::with_capacity(columns.len());
    for (i, name) in columns.iter().enumerate() {
        let values: Vec<Option<&str>> = rows
            .iter()
            .map(|row| row.get(i).and_then(|v| v.as_deref()))
            .collect();
        series.push(Column::new(name.as_str().into(), values));
    }
    DataFrame::new_infer_height(series)
}

/// SHA-256 over rows of optional strings, with lengths and null markers so
/// that no two different tables hash the same. Returns the hex digest and
/// the number of value bytes.
pub fn fingerprint_rows(columns: &[String], rows: &[Vec<Option<String>>]) -> (String, u64) {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    for name in columns {
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
    }
    for row in rows {
        hasher.update(b"R");
        for value in row {
            match value {
                Some(v) => {
                    hasher.update(b"S");
                    hasher.update((v.len() as u64).to_le_bytes());
                    hasher.update(v.as_bytes());
                    bytes += v.len() as u64;
                }
                None => hasher.update(b"N"),
            }
        }
    }
    (hex::encode(hasher.finalize()), bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parquet_round_trip_keeps_rows_and_order() {
        let frame = df!("id" => ["1", "2", "3"], "name" => ["a", "b", "c"]).unwrap();
        let mut numbered = with_row_numbers(frame).unwrap();
        let bytes = to_parquet(&mut numbered).unwrap();
        let back = from_parquet(bytes).unwrap();
        assert_eq!(back.height(), 3);
        assert_eq!(back.get_column_names()[0].as_str(), ROW_COLUMN);
        assert!(back.equals(&numbered));
    }
}
