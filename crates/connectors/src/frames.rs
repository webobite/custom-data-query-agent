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
